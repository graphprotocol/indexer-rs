// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Escrow check for a payer that proposes an agreement without the agreement-manager role:
//! the payer must sign it and hold escrow for this indexer under the RecurringCollector. The
//! check shows the payer can plausibly pay, not that it will, as escrow can be withdrawn.

use thegraph_core::alloy::{
    primitives::{Address, U256},
    sol_types::SolValue,
};
use uuid::Uuid;

use crate::{
    decode_terms, price::PriceCalculator, DipsError, IndexingAgreementTermsV1,
    SignedRecurringCollectionAgreement,
};

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// Payers' escrow for this indexer under the RecurringCollector.
pub trait EscrowSource: std::fmt::Debug + Send + Sync {
    /// The payer's balance in wei, less any amount it is withdrawing, or `None` when it holds
    /// no escrow for this indexer.
    fn balance(&self, payer: Address) -> Option<U256>;
}

#[cfg(feature = "db")]
impl EscrowSource for indexer_monitor::EscrowAccountsWatcher {
    fn balance(&self, payer: Address) -> Option<U256> {
        self.borrow().get_balance_for_sender(&payer).ok()
    }
}

/// How much escrow a payer must hold to propose without the agreement-manager role.
#[derive(Debug, Clone, Copy)]
pub struct EscrowFloor {
    /// Days of payment the escrow must cover.
    pub days: u32,
    /// Entity count the per-entity rate is counted for, as a subgraph's real count is unknown.
    pub assumed_entities: u64,
}

impl EscrowFloor {
    /// The escrow, in wei, a proposal needs: `days` at its offered rates. A rate below this
    /// indexer's minimum counts at that minimum, taking the cheapest network's base rate, as the
    /// proposal's network is unknown until its manifest is fetched.
    pub fn required(&self, terms: &IndexingAgreementTermsV1, prices: &PriceCalculator) -> U256 {
        let flat = terms.tokensPerSecond.max(prices.lowest_minimum_price());
        let entity = terms.tokensPerEntityPerSecond.max(prices.entity_price());
        entity
            .saturating_mul(U256::from(self.assumed_entities))
            .saturating_add(flat)
            .saturating_mul(U256::from(u64::from(self.days) * SECONDS_PER_DAY))
    }
}

/// Admits a proposal signed by its own payer when the payer's escrow covers the floor of this
/// proposal and of each of `others`. A payer with no escrow at all is refused even when the
/// floor is 0.
pub(crate) fn verify_payer_escrow(
    source: &dyn EscrowSource,
    floor: EscrowFloor,
    prices: &PriceCalculator,
    payer: Address,
    terms: &IndexingAgreementTermsV1,
    others: &[IndexingAgreementTermsV1],
) -> Result<(), DipsError> {
    let required = others.iter().chain([terms]).fold(U256::ZERO, |sum, terms| {
        sum.saturating_add(floor.required(terms, prices))
    });
    match source.balance(payer) {
        Some(balance) if balance >= required => Ok(()),
        balance => Err(DipsError::InsufficientEscrow {
            payer,
            balance: balance.unwrap_or_default(),
            required,
        }),
    }
}

/// The terms of `payer`'s proposals among the stored `rows`, leaving out `exclude`. A row that
/// does not decode is skipped with a warning.
pub(crate) fn terms_of_payer(
    payer: Address,
    rows: &[(Uuid, Vec<u8>)],
    exclude: Uuid,
) -> Vec<IndexingAgreementTermsV1> {
    rows.iter()
        .filter(|(id, _)| *id != exclude)
        .filter_map(|(id, payload)| {
            let decoded = SignedRecurringCollectionAgreement::abi_decode(payload)
                .map_err(|e| DipsError::AbiDecoding(e.to_string()))
                .and_then(|signed| match signed.agreement.payer == payer {
                    true => decode_terms(&signed.agreement).map(|(_, terms)| Some(terms)),
                    false => Ok(None),
                });
            decoded.unwrap_or_else(|error| {
                tracing::warn!(%id, %error, "skipping a stored proposal that does not decode");
                None
            })
        })
        .collect()
}

/// A fixed set of balances, for tests.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct StaticEscrow(pub std::collections::HashMap<Address, U256>);

#[cfg(test)]
impl EscrowSource for StaticEscrow {
    fn balance(&self, payer: Address) -> Option<U256> {
        self.0.get(&payer).copied()
    }
}

#[cfg(test)]
impl EscrowFloor {
    /// No floor, for tests about something else.
    pub(crate) const NONE: Self = Self {
        days: 0,
        assumed_entities: 0,
    };
}

#[cfg(test)]
mod test {
    use std::collections::{BTreeMap, HashSet};

    use super::*;

    const PAYER: Address = Address::repeat_byte(0x42);
    const TWO_DAYS: u64 = 2 * SECONDS_PER_DAY;
    const FLOOR: EscrowFloor = EscrowFloor {
        days: 2,
        assumed_entities: 10,
    };

    fn terms(per_second: u64, per_entity_per_second: u64) -> IndexingAgreementTermsV1 {
        IndexingAgreementTermsV1 {
            tokensPerSecond: U256::from(per_second),
            tokensPerEntityPerSecond: U256::from(per_entity_per_second),
        }
    }

    /// Minimums of `per_second` on 1 accepted network and `per_entity_per_second`.
    fn prices(per_second: u64, per_entity_per_second: u64) -> PriceCalculator {
        PriceCalculator::new(
            HashSet::from(["mainnet".to_string()]),
            BTreeMap::from([("mainnet".to_string(), U256::from(per_second))]),
            U256::from(per_entity_per_second),
        )
    }

    #[test]
    fn floor_covers_the_days_at_the_offered_rates() {
        let required = FLOOR.required(&terms(3, 2), &prices(0, 0));
        assert_eq!(required, U256::from((3 + 2 * 10) * TWO_DAYS));
    }

    #[test]
    fn floor_counts_rates_offered_below_the_minimum_at_the_minimum() {
        let required = FLOOR.required(&terms(0, 0), &prices(7, 3));
        assert_eq!(required, U256::from((7 + 3 * 10) * TWO_DAYS));
    }

    #[test]
    fn floor_saturates_rather_than_overflowing() {
        let huge = IndexingAgreementTermsV1 {
            tokensPerSecond: U256::MAX,
            tokensPerEntityPerSecond: U256::MAX,
        };
        assert_eq!(FLOOR.required(&huge, &prices(0, 0)), U256::MAX);
    }

    #[test]
    fn payer_covering_the_floor_passes() {
        let needed = FLOOR.required(&terms(3, 2), &prices(0, 0));
        let escrow = StaticEscrow([(PAYER, needed)].into_iter().collect());
        assert!(
            verify_payer_escrow(&escrow, FLOOR, &prices(0, 0), PAYER, &terms(3, 2), &[]).is_ok()
        );
    }

    #[test]
    fn payer_short_of_the_floor_is_refused() {
        let needed = FLOOR.required(&terms(3, 2), &prices(0, 0));
        let escrow = StaticEscrow([(PAYER, needed - U256::from(1))].into_iter().collect());
        assert!(matches!(
            verify_payer_escrow(&escrow, FLOOR, &prices(0, 0), PAYER, &terms(3, 2), &[]),
            Err(DipsError::InsufficientEscrow { required, .. }) if required == needed
        ));
    }

    #[test]
    fn payer_without_escrow_is_refused_even_for_a_zero_floor() {
        let empty = StaticEscrow::default();
        assert!(matches!(
            verify_payer_escrow(
                &empty,
                EscrowFloor::NONE,
                &prices(0, 0),
                PAYER,
                &terms(0, 0),
                &[]
            ),
            Err(DipsError::InsufficientEscrow { .. })
        ));
    }

    #[test]
    fn payer_must_also_cover_its_other_agreements() {
        let one = FLOOR.required(&terms(3, 2), &prices(0, 0));
        let others = [terms(3, 2)];
        let short = StaticEscrow(
            [(PAYER, one * U256::from(2) - U256::from(1))]
                .into_iter()
                .collect(),
        );
        let enough = StaticEscrow([(PAYER, one * U256::from(2))].into_iter().collect());

        assert!(matches!(
            verify_payer_escrow(&short, FLOOR, &prices(0, 0), PAYER, &terms(3, 2), &others),
            Err(DipsError::InsufficientEscrow { required, .. }) if required == one * U256::from(2)
        ));
        assert!(
            verify_payer_escrow(&enough, FLOOR, &prices(0, 0), PAYER, &terms(3, 2), &others)
                .is_ok()
        );
    }

    #[test]
    fn only_the_payers_other_proposals_are_counted() {
        let provider = Address::repeat_byte(0x11);
        let row = |id: u128, payer: Address, per_second: u64| {
            let rca =
                crate::test::create_test_rca(payer, provider, U256::from(per_second), U256::ZERO);
            (Uuid::from_u128(id), crate::test::rca_to_wire_bytes(rca))
        };
        let rows = vec![
            row(1, PAYER, 7),
            row(2, Address::repeat_byte(0x99), 8),
            row(3, PAYER, 9),
            (Uuid::from_u128(4), vec![0xde, 0xad]),
        ];

        let counted = terms_of_payer(PAYER, &rows, Uuid::from_u128(3));

        assert_eq!(counted, vec![terms(7, 0)]);
    }
}
