// Copyright 2023-, GraphOps and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use bigdecimal::{BigDecimal, ToPrimitive};
use graph_tally_core::receipt::{
    checks::{Check, CheckError, CheckResult},
    Context, WithValueAndTimestamp,
};
use sqlx::Row;
use sqlx::{
    postgres::{PgListener, PgNotification},
    PgPool,
};
use thegraph_core::DeploymentId;
#[cfg(test)]
use tokio::sync::mpsc;

use crate::{
    database::cost_model,
    tap::{CheckingReceipt, QueriedDeployment, TapReceipt},
};

// we only accept receipts with minimal 1 wei grt
const MINIMAL_VALUE: u128 = 1;

/// Gateways turn a price into wei with floating-point maths, which can land a few wei short of
/// the exact price. A receipt may therefore fall short of it by up to 1 part in this many.
const PRICE_TOLERANCE: u128 = 1_000_000;

/// The most decimal places, or trailing zeros, a price may be written with. Prices need 18 at
/// most, and the total GRT supply is under 10^11.
const MAX_PRICE_EXPONENT: i64 = 40;

/// The price of a query on each deployment with a cost model of its own, in GRT wei.
/// `None` means its model is not of the form `default => x;`, so it sets no price.
/// A deployment without a model of its own takes the global price.
type DeploymentPrices = Arc<RwLock<HashMap<DeploymentId, Option<u128>>>>;
type GlobalPrice = Arc<RwLock<Option<u128>>>;
type GracePeriod = Arc<RwLock<Instant>>;

/// Checks that a receipt pays at least the query price. It keeps every price in memory so
/// the check stays fast.
pub struct MinimumValue {
    deployment_prices: DeploymentPrices,
    global_price: GlobalPrice,
    watcher_cancel_token: tokio_util::sync::CancellationToken,
    updated_at: GracePeriod,
    grace_period: Duration,

    #[cfg(test)]
    msg_receiver: mpsc::Receiver<()>,
}

struct CostModelWatcher {
    pgpool: PgPool,

    deployment_prices: DeploymentPrices,
    global_price: GlobalPrice,
    updated_at: GracePeriod,

    #[cfg(test)]
    sender: mpsc::Sender<()>,
}

impl CostModelWatcher {
    async fn cost_models_watcher(
        pgpool: PgPool,
        mut pglistener: PgListener,
        deployment_prices: DeploymentPrices,
        global_price: GlobalPrice,
        cancel_token: tokio_util::sync::CancellationToken,
        grace_period: GracePeriod,
        #[cfg(test)] sender: mpsc::Sender<()>,
    ) {
        let cost_model_watcher = CostModelWatcher {
            pgpool,
            global_price,
            deployment_prices,
            updated_at: grace_period,
            #[cfg(test)]
            sender,
        };

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    break;
                }
                Ok(pg_notification) = pglistener.recv() => {
                    cost_model_watcher.new_notification(
                        pg_notification,
                    ).await;
                }
            }
        }
    }

    async fn new_notification(&self, pg_notification: PgNotification) {
        let payload = pg_notification.payload();
        let cost_model_notification: Result<CostModelNotification, _> =
            serde_json::from_str(payload);

        match cost_model_notification {
            // The notification writes a null model and an empty one alike, but /cost serves a
            // null model as the global one and an empty one as no price, so read the row itself.
            Ok(CostModelNotification::Insert { model, .. }) if model.trim().is_empty() => {
                self.reload().await
            }
            Ok(CostModelNotification::Insert { deployment, model }) => {
                self.handle_insert(deployment, model)
            }
            Ok(CostModelNotification::Delete { deployment }) => self.handle_delete(deployment),
            // UPDATE and TRUNCATE are not expected to happen. Reload the entire cost
            // model cache.
            Err(_) => self.handle_unexpected_notification(payload).await,
        }
        #[cfg(test)]
        self.sender.send(()).await.expect("Channel failed");
    }

    fn handle_insert(&self, deployment: String, model: String) {
        match deployment.as_str() {
            "global" => {
                *self.global_price.write().unwrap() = price_of(&deployment, &model);
            }
            deployment_id => match DeploymentId::from_str(deployment_id) {
                Ok(deployment_id) => {
                    self.deployment_prices
                        .write()
                        .unwrap()
                        .insert(deployment_id, price_of(&deployment, &model));
                }
                Err(_) => {
                    tracing::error!(
                        deployment_id = %deployment_id,
                        "Invalid deployment_id in insert notification"
                    )
                }
            },
        };

        *self.updated_at.write().unwrap() = Instant::now();
    }

    fn handle_delete(&self, deployment: String) {
        match deployment.as_str() {
            "global" => {
                *self.global_price.write().unwrap() = None;
            }
            deployment_id => match DeploymentId::from_str(deployment_id) {
                Ok(deployment_id) => {
                    self.deployment_prices
                        .write()
                        .unwrap()
                        .remove(&deployment_id);
                }
                Err(_) => {
                    tracing::error!(
                        deployment_id = %deployment_id,
                        "Invalid deployment_id in delete notification"
                    )
                }
            },
        };
        *self.updated_at.write().unwrap() = Instant::now();
    }

    async fn handle_unexpected_notification(&self, payload: &str) {
        tracing::error!(
            payload = %payload,
            "Unexpected cost model notification; reloading cache"
        );
        self.reload().await;
    }

    async fn reload(&self) {
        MinimumValue::value_check_reload(
            &self.pgpool,
            self.deployment_prices.clone(),
            self.global_price.clone(),
        )
        .await
        .expect("should be able to reload cost models");

        *self.updated_at.write().unwrap() = Instant::now();
    }
}

impl Drop for MinimumValue {
    fn drop(&mut self) {
        // Clean shutdown for the minimum value check
        // Though since it's not a critical task, we don't wait for it to finish (join).
        self.watcher_cancel_token.cancel();
    }
}

impl MinimumValue {
    pub async fn new(pgpool: PgPool, grace_period: Duration) -> Self {
        let deployment_prices: DeploymentPrices = Default::default();
        let global_price: GlobalPrice = Default::default();
        let updated_at: GracePeriod = Arc::new(RwLock::new(Instant::now()));
        Self::value_check_reload(&pgpool, deployment_prices.clone(), global_price.clone())
            .await
            .expect("should be able to reload cost models");

        let mut pglistener = PgListener::connect_with(&pgpool.clone()).await.unwrap();
        pglistener
            .listen("cost_models_update_notification")
            .await
            .expect(
                "should be able to subscribe to Postgres Notify events on the channel \
                'cost_models_update_notification'",
            );

        #[cfg(test)]
        let (sender, receiver) = mpsc::channel(10);

        let watcher_cancel_token = tokio_util::sync::CancellationToken::new();
        tokio::spawn(CostModelWatcher::cost_models_watcher(
            pgpool.clone(),
            pglistener,
            deployment_prices.clone(),
            global_price.clone(),
            watcher_cancel_token.clone(),
            updated_at.clone(),
            #[cfg(test)]
            sender,
        ));
        Self {
            global_price,
            deployment_prices,
            watcher_cancel_token,
            updated_at,
            grace_period,
            #[cfg(test)]
            msg_receiver: receiver,
        }
    }

    fn inside_grace_period(&self) -> bool {
        let time_elapsed = Instant::now().duration_since(*self.updated_at.read().unwrap());
        time_elapsed < self.grace_period
    }

    /// The lowest value a receipt for a query on this deployment may carry, in GRT wei. Each
    /// query costs the same, whatever it asks for.
    fn expected_value(&self, deployment_id: &DeploymentId) -> u128 {
        let price = match self.deployment_prices.read().unwrap().get(deployment_id) {
            Some(price) => *price,
            None => *self.global_price.read().unwrap(),
        };
        price.unwrap_or(MINIMAL_VALUE)
    }

    async fn value_check_reload(
        pgpool: &PgPool,
        deployment_prices: DeploymentPrices,
        global_price: GlobalPrice,
    ) -> anyhow::Result<()> {
        let models = sqlx::query(
            r#"
            SELECT deployment, model
            FROM "CostModels"
            WHERE deployment != 'global'
            ORDER BY deployment ASC
            "#,
        )
        .fetch_all(pgpool)
        .await?;
        let prices = models
            .into_iter()
            .flat_map(|record| {
                let deployment: String = record.try_get("deployment").ok()?;
                let model: Option<String> = record.try_get("model").ok()?;
                let deployment_id = DeploymentId::from_str(&deployment).ok()?;
                Some((deployment_id, price_of(&deployment, &model?)))
            })
            .collect::<HashMap<_, _>>();

        *deployment_prices.write().unwrap() = prices;

        *global_price.write().unwrap() = cost_model::global_cost_model(pgpool)
            .await?
            .and_then(|global| global.model)
            .and_then(|model| price_of("global", &model));

        Ok(())
    }
}

#[async_trait::async_trait]
impl Check<TapReceipt> for MinimumValue {
    async fn check(&self, ctx: &Context, receipt: &CheckingReceipt) -> CheckResult {
        let QueriedDeployment(deployment_id) = ctx.get().ok_or(CheckError::Failed(anyhow!(
            "Could not find the queried deployment"
        )))?;
        // get value
        let value = receipt.signed_receipt().value();

        if self.inside_grace_period() && value >= MINIMAL_VALUE {
            return Ok(());
        }

        let expected_value = self.expected_value(deployment_id);

        let should_accept = value >= expected_value - expected_value / PRICE_TOLERANCE;

        tracing::trace!(
            value,
            expected_value,
            should_accept,
            "Evaluating mininum query fee."
        );

        if should_accept {
            Ok(())
        } else {
            return Err(CheckError::Failed(anyhow!(
                "Query receipt does not have the minimum value. Expected value: {}. Received value: {}.",
                expected_value, value,
            )));
        }
    }
}

/// The price a cost model sets for each query, in GRT wei, or `None` if it sets none. It reads
/// the model as gateways do: only `default => x;` counts, with `x` in GRT paid once per query.
fn flat_price(model: &str) -> Option<u128> {
    let (_, rest) = model.split_once("default")?;
    let (_, rest) = rest.split_once("=>")?;
    let (grt, _) = rest.split_once(';')?;
    let grt = BigDecimal::from_str(grt.trim()).ok()?;
    // Scaling a number written with a huge exponent, such as 1e10000000000, would take minutes.
    if grt.as_bigint_and_exponent().1.abs() > MAX_PRICE_EXPONENT {
        return None;
    }
    (grt * BigDecimal::from(1_000_000_000_000_000_000_u64))
        .with_scale(0)
        .to_u128()
}

/// [`flat_price`], with a warning when a deployment's model sets no price.
fn price_of(deployment: &str, model: &str) -> Option<u128> {
    let price = flat_price(model);
    if price.is_none() {
        tracing::warn!(
            deployment,
            "Cost model is not of the form `default => x;`, so it sets no minimum query fee"
        );
    }
    price
}

#[derive(serde::Deserialize)]
#[serde(tag = "tg_op")]
enum CostModelNotification {
    #[serde(rename = "INSERT")]
    Insert { deployment: String, model: String },
    #[serde(rename = "DELETE")]
    Delete { deployment: String },
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, RwLock},
        time::{Duration, Instant},
    };

    use graph_tally_core::receipt::{checks::Check, Context};
    use test_assets::{create_signed_receipt_v2, flush_messages};
    use tokio::{sync::mpsc, time::sleep};
    use tokio_util::sync::CancellationToken;

    use std::collections::HashMap;

    use sqlx::PgPool;
    use thegraph_core::DeploymentId;

    use super::{flat_price, CostModelWatcher, MinimumValue};
    use crate::{
        database::cost_model::test::{self, add_cost_models, global_cost_model, to_db_models},
        database::cost_model::CostModel,
        tap::{CheckingReceipt, QueriedDeployment, TapReceipt},
    };

    #[tokio::test]
    async fn initialize_check() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let check = MinimumValue::new(pgpool, Duration::from_secs(0)).await;
        assert_eq!(check.deployment_prices.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn should_initialize_check_with_models() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();

        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let check = MinimumValue::new(pgpool, Duration::from_secs(0)).await;
        assert_eq!(check.deployment_prices.read().unwrap().len(), 2);

        // no global model
        assert!(check.global_price.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn should_watch_model_insert() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert_eq!(check.deployment_prices.read().unwrap().len(), 0);

        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();
        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        flush_messages(&mut check.msg_receiver).await;

        // A row with a null model takes the global price, so it gets no entry of its own.
        let with_models = test_models.iter().filter(|m| m.model.is_some()).count();
        assert_eq!(check.deployment_prices.read().unwrap().len(), with_models);
    }

    #[tokio::test]
    async fn should_watch_model_remove() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();
        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert_eq!(check.deployment_prices.read().unwrap().len(), 2);

        // remove
        sqlx::query(r#"DELETE FROM "CostModels""#)
            .execute(&pgpool)
            .await
            .unwrap();

        check.msg_receiver.recv().await.expect("Channel failed");

        assert_eq!(check.deployment_prices.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn should_start_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        let check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert!(check.global_price.read().unwrap().is_some());
    }

    #[tokio::test]
    async fn should_watch_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;

        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        check.msg_receiver.recv().await.expect("Channel failed");

        assert!(check.global_price.read().unwrap().is_some());
    }

    #[tokio::test]
    async fn should_remove_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert!(check.global_price.read().unwrap().is_some());

        sqlx::query(r#"DELETE FROM "CostModels""#)
            .execute(&pgpool)
            .await
            .unwrap();

        check.msg_receiver.recv().await.expect("Channel failed");

        assert_eq!(check.deployment_prices.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn an_empty_model_sets_no_price_and_a_null_one_takes_the_global_price() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        add_cost_models(&pgpool, vec![global_cost_model()]).await;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        let global_price = 10_000_000_000_000;

        let empty = deployment(5);
        let null = deployment(6);
        for (deployment_id, model) in [(empty, Some(String::new())), (null, None)] {
            let row = CostModel {
                deployment: deployment_id,
                model,
                variables: None,
            };
            add_cost_models(&pgpool, to_db_models(vec![row])).await;
            check.msg_receiver.recv().await.expect("Channel failed");
        }

        // The same prices /cost serves: none for the empty model, the global one for the null one.
        assert_eq!(check.expected_value(&empty), 1);
        assert_eq!(check.expected_value(&null), global_price);

        let reloaded = MinimumValue::new(pgpool, Duration::from_secs(0)).await;
        assert_eq!(reloaded.expected_value(&empty), 1);
        assert_eq!(reloaded.expected_value(&null), global_price);
    }

    #[tokio::test]
    async fn should_check_minimal_value() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert cost models for different deployment_id
        let test_models = test::test_data();

        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let grace_period = Duration::from_secs(1);

        let check = MinimumValue::new(pgpool, grace_period).await;

        let deployment_id = test_models[0].deployment;
        let mut ctx = Context::new();
        ctx.insert(QueriedDeployment(deployment_id));

        let signed_receipt = create_signed_receipt_v2().value(0).call().await;
        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));

        assert!(
            check.check(&ctx, &receipt).await.is_err(),
            "Should deny if value is 0 for any query"
        );

        let signed_receipt = create_signed_receipt_v2().value(1).call().await;
        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));
        assert!(
            check.check(&ctx, &receipt).await.is_ok(),
            "Should accept if value is more than 0 for any query"
        );

        let deployment_id = test_models[1].deployment;
        let mut ctx = Context::new();
        ctx.insert(QueriedDeployment(deployment_id));
        // The model is `default => 0.00025;`, which every query pays once.
        let minimal_value = 250000000000000;

        let signed_receipt = create_signed_receipt_v2()
            .value(minimal_value - 1)
            .call()
            .await;

        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));

        assert!(
            check.check(&ctx, &receipt).await.is_ok(),
            "Should accept since its inside grace period "
        );

        sleep(grace_period + Duration::from_millis(10)).await;

        assert!(
            check.check(&ctx, &receipt).await.is_err(),
            "Should require minimal value"
        );

        let signed_receipt = create_signed_receipt_v2().value(minimal_value).call().await;

        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));
        check
            .check(&ctx, &receipt)
            .await
            .expect("should accept equals minimal");

        let signed_receipt = create_signed_receipt_v2()
            .value(minimal_value + 1)
            .call()
            .await;

        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));
        check
            .check(&ctx, &receipt)
            .await
            .expect("should accept more than minimal");
    }

    #[tokio::test]
    async fn should_check_using_global() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert cost models for different deployment_id
        let test_models = test::test_data();
        let global_model = global_cost_model();

        add_cost_models(&pgpool, vec![global_model.clone()]).await;
        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let check = MinimumValue::new(pgpool, Duration::from_secs(0)).await;

        let deployment_id = test_models[0].deployment;
        let mut ctx = Context::new();
        ctx.insert(QueriedDeployment(deployment_id));

        // The global model is `default => 0.00001;`.
        let minimal_global_value = 10000000000000;

        let signed_receipt = create_signed_receipt_v2()
            .value(minimal_global_value - 1)
            .call()
            .await;

        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));

        assert!(
            check.check(&ctx, &receipt).await.is_err(),
            "Should deny less than global"
        );

        let signed_receipt = create_signed_receipt_v2()
            .value(minimal_global_value)
            .call()
            .await;
        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));
        check
            .check(&ctx, &receipt)
            .await
            .expect("should accept equals global");

        let signed_receipt = create_signed_receipt_v2()
            .value(minimal_global_value + 1)
            .call()
            .await;
        let receipt = CheckingReceipt::new(TapReceipt(signed_receipt));
        check
            .check(&ctx, &receipt)
            .await
            .expect("should accept more than global");
    }

    const DEPLOYMENT_A: DeploymentId = DeploymentId::ZERO;

    fn deployment(byte: u8) -> DeploymentId {
        DeploymentId::new([byte; 32].into())
    }

    /// A check with the given prices, built without a database.
    fn check_with_prices(
        deployment_prices: HashMap<DeploymentId, Option<u128>>,
        global_price: Option<u128>,
    ) -> MinimumValue {
        let (_, msg_receiver) = mpsc::channel(1);
        MinimumValue {
            deployment_prices: Arc::new(RwLock::new(deployment_prices)),
            global_price: Arc::new(RwLock::new(global_price)),
            watcher_cancel_token: CancellationToken::new(),
            updated_at: Arc::new(RwLock::new(Instant::now())),
            grace_period: Duration::ZERO,
            msg_receiver,
        }
    }

    #[test]
    fn reads_the_price_from_a_default_model_as_gateways_do() {
        let tests = [
            ("default => 0;", Some(0)),
            ("default => 1;", Some(1_000_000_000_000_000_000)),
            ("default => 0.00001;", Some(10_000_000_000_000)),
            ("  default  =>  0.004100  ; ", Some(4_100_000_000_000_000)),
            ("default => 0.0014779;", Some(1_477_900_000_000_000)),
            ("query { a } => 1;", None),
            ("default => $DAI * 2;", None),
            ("", None),
        ];
        for (model, expected) in tests {
            assert_eq!(flat_price(model), expected, "{model}");
        }
    }

    #[test]
    fn a_price_with_a_huge_exponent_sets_no_price() {
        assert_eq!(flat_price("default => 1e10000000000;"), None);
        assert_eq!(flat_price("default => 1e-10000000000;"), None);
    }

    #[tokio::test]
    async fn a_receipt_the_gateway_rounded_down_is_accepted() {
        let deployment_id = deployment(4);
        let price = flat_price("default => 0.000035;").unwrap();
        let check = check_with_prices(HashMap::from([(deployment_id, Some(price))]), None);
        // The gateway turns the same model into wei with floating-point maths.
        let gateway_fee = (0.000035_f64 * 1e18) as u128;
        assert!(gateway_fee < price);

        let mut ctx = Context::new();
        ctx.insert(QueriedDeployment(deployment_id));
        let receipt = |value| async move {
            CheckingReceipt::new(TapReceipt(
                create_signed_receipt_v2().value(value).call().await,
            ))
        };
        assert!(check.check(&ctx, &receipt(gateway_fee).await).await.is_ok());
        assert!(check.check(&ctx, &receipt(price / 2).await).await.is_err());
    }

    #[tokio::test]
    async fn a_query_pays_its_deployment_price_or_else_the_global_price() {
        let priced = deployment(1);
        let unpriced = deployment(2);
        let check = check_with_prices(
            HashMap::from([(priced, Some(250)), (unpriced, None)]),
            Some(100),
        );

        assert_eq!(check.expected_value(&priced), 250);
        // Its own model sets no price, so the global price does not apply either, as on /cost.
        assert_eq!(check.expected_value(&unpriced), 1);
        assert_eq!(check.expected_value(&DEPLOYMENT_A), 100);

        let mut ctx = Context::new();
        ctx.insert(QueriedDeployment(priced));
        let receipt = |value| async move {
            CheckingReceipt::new(TapReceipt(
                create_signed_receipt_v2().value(value).call().await,
            ))
        };
        assert!(check.check(&ctx, &receipt(249).await).await.is_err());
        assert!(check.check(&ctx, &receipt(250).await).await.is_ok());
    }

    #[tokio::test]
    async fn a_model_of_another_form_sets_no_price() {
        let check = check_with_prices(HashMap::new(), None);
        let (sender, _receiver) = mpsc::channel(1);
        let watcher = CostModelWatcher {
            pgpool: PgPool::connect_lazy("postgres://unused").unwrap(),
            deployment_prices: check.deployment_prices.clone(),
            global_price: check.global_price.clone(),
            updated_at: check.updated_at.clone(),
            sender,
        };
        let deployment_id = deployment(3);

        watcher.handle_insert(
            format!("{deployment_id:#x}"),
            "query { a { b } } => 0.001;".to_string(),
        );
        assert_eq!(
            check.deployment_prices.read().unwrap().get(&deployment_id),
            Some(&None)
        );

        watcher.handle_insert("global".to_string(), "default => 0.00001;".to_string());
        assert_eq!(
            *check.global_price.read().unwrap(),
            Some(10_000_000_000_000)
        );
    }
}
