// Copyright 2023-, GraphOps and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use anyhow::anyhow;
use graph_tally_core::receipt::{
    checks::{Check, CheckError, CheckResult},
    Context, WithValueAndTimestamp,
};

use crate::{
    min_query_fee::MinQueryFee,
    tap::{CheckingReceipt, TapReceipt},
};

/// Checks that a receipt pays at least the minimum query fee.
pub struct MinimumValue {
    min_query_fee: MinQueryFee,
}

impl MinimumValue {
    pub fn new(min_query_fee: MinQueryFee) -> Self {
        Self { min_query_fee }
    }
}

#[async_trait::async_trait]
impl Check<TapReceipt> for MinimumValue {
    async fn check(&self, _: &Context, receipt: &CheckingReceipt) -> CheckResult {
        let value = receipt.signed_receipt().value();
        let expected_value = self.min_query_fee.lowest_accepted();
        if value >= expected_value {
            Ok(())
        } else {
            Err(CheckError::Failed(anyhow!(
                "Query receipt does not have the minimum value. Expected value: {}. Received value: {}.",
                expected_value, value,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use graph_tally_core::receipt::{checks::Check, Context};
    use test_assets::create_signed_receipt_v2;

    use super::MinimumValue;
    use crate::{
        min_query_fee::MinQueryFee,
        tap::{CheckingReceipt, TapReceipt},
    };

    async fn receipt(value: u128) -> CheckingReceipt {
        CheckingReceipt::new(TapReceipt(
            create_signed_receipt_v2().value(value).call().await,
        ))
    }

    #[tokio::test]
    async fn refuses_a_receipt_below_the_minimum_query_fee() {
        let check = MinimumValue::new(MinQueryFee::fixed_for_test(1_000_000_000));
        let ctx = Context::new();
        assert!(check
            .check(&ctx, &receipt(1_000_000_000).await)
            .await
            .is_ok());
        assert!(check
            .check(&ctx, &receipt(500_000_000).await)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn accepts_any_fee_but_zero_without_a_minimum() {
        let unused_database = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let check = MinimumValue::new(MinQueryFee::start(None, u128::MAX, unused_database));
        let ctx = Context::new();
        assert!(check.check(&ctx, &receipt(1).await).await.is_ok());
        assert!(check.check(&ctx, &receipt(0).await).await.is_err());
    }
}
