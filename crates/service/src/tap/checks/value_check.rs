// Copyright 2023-, GraphOps and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use anyhow::anyhow;
use graph_tally_core::receipt::{
    checks::{Check, CheckError, CheckResult},
    Context, WithValueAndTimestamp,
};

use crate::tap::{CheckingReceipt, TapReceipt};

/// The lowest value any receipt may carry, in GRT wei.
const MINIMAL_VALUE: u128 = 1;

/// Checks that a receipt pays something for the query.
pub struct MinimumValue;

#[async_trait::async_trait]
impl Check<TapReceipt> for MinimumValue {
    async fn check(&self, _: &Context, receipt: &CheckingReceipt) -> CheckResult {
        let value = receipt.signed_receipt().value();
        if value >= MINIMAL_VALUE {
            Ok(())
        } else {
            Err(CheckError::Failed(anyhow!(
                "Query receipt does not have the minimum value. Expected value: {}. Received value: {}.",
                MINIMAL_VALUE, value,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use graph_tally_core::receipt::{checks::Check, Context};
    use test_assets::create_signed_receipt_v2;

    use super::MinimumValue;
    use crate::tap::{CheckingReceipt, TapReceipt};

    async fn receipt(value: u128) -> CheckingReceipt {
        CheckingReceipt::new(TapReceipt(
            create_signed_receipt_v2().value(value).call().await,
        ))
    }

    #[tokio::test]
    async fn accepts_any_fee_but_zero() {
        let ctx = Context::new();
        assert!(MinimumValue.check(&ctx, &receipt(1).await).await.is_ok());
        assert!(MinimumValue.check(&ctx, &receipt(0).await).await.is_err());
    }
}
