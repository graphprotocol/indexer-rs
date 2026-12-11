// Copyright 2023-, GraphOps and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use ::cost_model::{Context as AgoraContext, CostModel};
use anyhow::{anyhow, bail};
use bigdecimal::ToPrimitive;
use graph_tally_core::receipt::{
    checks::{Check, CheckError, CheckResult},
    Context, WithValueAndTimestamp,
};
use graphql::graphql_parser::query as q;
use sqlx::Row;
use sqlx::{
    postgres::{PgListener, PgNotification},
    PgPool,
};
use thegraph_core::DeploymentId;
#[cfg(test)]
use tokio::sync::mpsc;

use crate::{
    constants::MAX_QUERY_FRAGMENT_SPREADS,
    database::cost_model,
    tap::{CheckingReceipt, TapReceipt},
};

// we only accept receipts with minimal 1 wei grt
const MINIMAL_VALUE: u128 = 1;

/// Represents a query that can be checked against an agora model
///
/// It contains the deployment_id to check which agora model evaluate
/// and also the query and variables to perform the evaluation
pub struct AgoraQuery {
    pub deployment_id: DeploymentId,
    pub query: String,
    pub variables: String,
}

type CostModelMap = Arc<RwLock<HashMap<DeploymentId, CostModel>>>;
type GlobalModel = Arc<RwLock<Option<CostModel>>>;
type GracePeriod = Arc<RwLock<Instant>>;

/// Represents the check for minimum for a receipt
///
/// It contains all information needed in memory to
/// make it as fast as possible
pub struct MinimumValue {
    cost_model_map: CostModelMap,
    global_model: GlobalModel,
    watcher_cancel_token: tokio_util::sync::CancellationToken,
    updated_at: GracePeriod,
    grace_period: Duration,

    #[cfg(test)]
    msg_receiver: mpsc::Receiver<()>,
}

struct CostModelWatcher {
    pgpool: PgPool,

    cost_models: CostModelMap,
    global_model: GlobalModel,
    updated_at: GracePeriod,

    #[cfg(test)]
    sender: mpsc::Sender<()>,
}

impl CostModelWatcher {
    async fn cost_models_watcher(
        pgpool: PgPool,
        mut pglistener: PgListener,
        cost_models: CostModelMap,
        global_model: GlobalModel,
        cancel_token: tokio_util::sync::CancellationToken,
        grace_period: GracePeriod,
        #[cfg(test)] sender: mpsc::Sender<()>,
    ) {
        let cost_model_watcher = CostModelWatcher {
            pgpool,
            global_model,
            cost_models,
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
            Ok(CostModelNotification::Insert {
                deployment,
                model,
                variables,
            }) => self.handle_insert(deployment, model, variables),
            Ok(CostModelNotification::Delete { deployment }) => self.handle_delete(deployment),
            // UPDATE and TRUNCATE are not expected to happen. Reload the entire cost
            // model cache.
            Err(_) => self.handle_unexpected_notification(payload).await,
        }
        #[cfg(test)]
        self.sender.send(()).await.expect("Channel failed");
    }

    fn handle_insert(&self, deployment: String, model: String, variables: String) {
        let model = compile_cost_model(model, variables).unwrap();

        match deployment.as_str() {
            "global" => {
                *self.global_model.write().unwrap() = Some(model);
            }
            deployment_id => match DeploymentId::from_str(deployment_id) {
                Ok(deployment_id) => {
                    let mut cost_model_write = self.cost_models.write().unwrap();
                    cost_model_write.insert(deployment_id, model);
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
                *self.global_model.write().unwrap() = None;
            }
            deployment_id => match DeploymentId::from_str(deployment_id) {
                Ok(deployment_id) => {
                    self.cost_models.write().unwrap().remove(&deployment_id);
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

        MinimumValue::value_check_reload(
            &self.pgpool,
            self.cost_models.clone(),
            self.global_model.clone(),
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
        let cost_model_map: CostModelMap = Default::default();
        let global_model: GlobalModel = Default::default();
        let updated_at: GracePeriod = Arc::new(RwLock::new(Instant::now()));
        Self::value_check_reload(&pgpool, cost_model_map.clone(), global_model.clone())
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
            cost_model_map.clone(),
            global_model.clone(),
            watcher_cancel_token.clone(),
            updated_at.clone(),
            #[cfg(test)]
            sender,
        ));
        Self {
            global_model,
            cost_model_map,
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

    fn expected_value(&self, agora_query: &AgoraQuery) -> anyhow::Result<u128> {
        // get agora model for the deployment_id
        let model = self.cost_model_map.read().unwrap();
        let subgraph_model = model.get(&agora_query.deployment_id);
        let global_model = self.global_model.read().unwrap();

        let expected_value = match (subgraph_model, global_model.as_ref()) {
            (Some(model), _) | (_, Some(model)) => {
                match AgoraContext::new(&agora_query.query, &agora_query.variables) {
                    Ok(context) => {
                        ensure_fragment_spreads_are_bounded(&context)?;
                        model
                            .cost_with_context(&context)
                            .map(|fee| fee.to_u128())
                            .ok()
                            .flatten()
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };

        Ok(expected_value.unwrap_or(MINIMAL_VALUE))
    }

    async fn value_check_reload(
        pgpool: &PgPool,
        cost_model_map: CostModelMap,
        global_model: GlobalModel,
    ) -> anyhow::Result<()> {
        let models = sqlx::query(
            r#"
            SELECT deployment, model, variables
            FROM "CostModels"
            WHERE deployment != 'global'
            ORDER BY deployment ASC
            "#,
        )
        .fetch_all(pgpool)
        .await?;
        let models = models
            .into_iter()
            .flat_map(|record| {
                let deployment: String = record.try_get("deployment").ok()?;
                let model: Option<String> = record.try_get("model").ok()?;
                let variables: Option<String> = record.try_get("variables").ok()?;
                let deployment_id = DeploymentId::from_str(&deployment).ok()?;
                let model = compile_cost_model(model?, variables.unwrap_or_default()).ok()?;
                Some((deployment_id, model))
            })
            .collect::<HashMap<_, _>>();

        *cost_model_map.write().unwrap() = models;

        *global_model.write().unwrap() =
            cost_model::global_cost_model(pgpool)
                .await?
                .and_then(|model| {
                    compile_cost_model(
                        model.model.unwrap_or_default(),
                        model.variables.map(|v| v.to_string()).unwrap_or_default(),
                    )
                    .ok()
                });

        Ok(())
    }
}

#[async_trait::async_trait]
impl Check<TapReceipt> for MinimumValue {
    async fn check(&self, ctx: &Context, receipt: &CheckingReceipt) -> CheckResult {
        let agora_query = ctx
            .get()
            .ok_or(CheckError::Failed(anyhow!("Could not find agora query")))?;
        // get value
        let value = receipt.signed_receipt().value();

        if self.inside_grace_period() && value >= MINIMAL_VALUE {
            return Ok(());
        }

        let expected_value = self
            .expected_value(agora_query)
            .map_err(CheckError::Failed)?;

        let should_accept = value >= expected_value;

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

/// Refuses a query whose fragments spread each other in a loop, or that expands to more than
/// [`MAX_QUERY_FRAGMENT_SPREADS`] spreads in all.
///
/// The cost model follows every fragment spread with no limit, on the request's own thread. A
/// loop overflows the stack and aborts the whole service, and fragments that spread each other
/// repeatedly keep it busy for minutes.
fn ensure_fragment_spreads_are_bounded(context: &AgoraContext) -> anyhow::Result<()> {
    let fragments = &context.fragments;
    // The cost model uses the first fragment with a given name, so this does too.
    let mut by_name = HashMap::new();
    for (index, fragment) in fragments.iter().enumerate() {
        by_name.entry(fragment.name).or_insert(index);
    }
    let spreads: Vec<Vec<usize>> = fragments
        .iter()
        .map(|fragment| {
            let mut found = Vec::new();
            collect_spreads(&fragment.selection_set, &by_name, &mut found);
            found
        })
        .collect();

    // Count a fragment once every fragment it spreads is counted, starting from those that
    // spread none, so a long chain never recurses. A fragment left uncounted spreads itself,
    // directly or through others.
    let mut spread_by = vec![Vec::new(); fragments.len()];
    for (fragment, targets) in spreads.iter().enumerate() {
        for &target in targets {
            spread_by[target].push(fragment);
        }
    }
    let mut uncounted_targets: Vec<usize> = spreads.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..fragments.len())
        .filter(|&fragment| uncounted_targets[fragment] == 0)
        .collect();
    let mut expansion = vec![0; fragments.len()];
    let mut counted = 0;
    while let Some(fragment) = ready.pop() {
        expansion[fragment] = expanded_spreads(&spreads[fragment], &expansion);
        counted += 1;
        for &parent in &spread_by[fragment] {
            uncounted_targets[parent] -= 1;
            if uncounted_targets[parent] == 0 {
                ready.push(parent);
            }
        }
    }
    if counted < fragments.len() {
        bail!("The query's fragments spread each other in a loop");
    }

    let mut operation_spreads = Vec::new();
    for operation in &context.operations {
        let selection_set = match operation {
            q::OperationDefinition::SelectionSet(selection_set) => selection_set,
            q::OperationDefinition::Query(query) => &query.selection_set,
            q::OperationDefinition::Mutation(mutation) => &mutation.selection_set,
            q::OperationDefinition::Subscription(subscription) => &subscription.selection_set,
        };
        collect_spreads(selection_set, &by_name, &mut operation_spreads);
    }
    if expanded_spreads(&operation_spreads, &expansion) > MAX_QUERY_FRAGMENT_SPREADS {
        bail!("The query expands to more than {MAX_QUERY_FRAGMENT_SPREADS} fragment spreads");
    }
    Ok(())
}

/// Counts these spreads and every spread inside the fragments they name.
fn expanded_spreads(spreads: &[usize], expansion: &[usize]) -> usize {
    spreads.iter().fold(0, |total, &fragment| {
        total.saturating_add(1).saturating_add(expansion[fragment])
    })
}

/// Adds the fragments a selection set spreads, at any depth, once per spread. The query parser
/// refuses nesting deeper than 50 levels, so this recursion stays shallow.
fn collect_spreads<'q>(
    selection_set: &q::SelectionSet<'q, &'q str>,
    by_name: &HashMap<&'q str, usize>,
    found: &mut Vec<usize>,
) {
    for selection in &selection_set.items {
        match selection {
            q::Selection::Field(field) => collect_spreads(&field.selection_set, by_name, found),
            q::Selection::InlineFragment(inline) => {
                collect_spreads(&inline.selection_set, by_name, found)
            }
            // A spread of a fragment the query never defines leads nowhere, so it is left out.
            q::Selection::FragmentSpread(spread) => found.extend(by_name.get(spread.fragment_name)),
        }
    }
}

fn compile_cost_model(model: String, variables: String) -> anyhow::Result<CostModel> {
    if model.len() > (1 << 16) {
        return Err(anyhow!("CostModelTooLarge"));
    }
    let model = CostModel::compile(&model, &variables)?;
    Ok(model)
}

#[derive(serde::Deserialize)]
#[serde(tag = "tg_op")]
enum CostModelNotification {
    #[serde(rename = "INSERT")]
    Insert {
        deployment: String,
        model: String,
        variables: String,
    },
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

    use super::{compile_cost_model, AgoraQuery, MinimumValue};
    use crate::{
        database::cost_model::test::{self, add_cost_models, global_cost_model, to_db_models},
        tap::{CheckingReceipt, TapReceipt},
    };

    #[tokio::test]
    async fn initialize_check() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let check = MinimumValue::new(pgpool, Duration::from_secs(0)).await;
        assert_eq!(check.cost_model_map.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn should_initialize_check_with_models() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();

        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let check = MinimumValue::new(pgpool, Duration::from_secs(0)).await;
        assert_eq!(check.cost_model_map.read().unwrap().len(), 2);

        // no global model
        assert!(check.global_model.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn should_watch_model_insert() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert_eq!(check.cost_model_map.read().unwrap().len(), 0);

        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();
        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        flush_messages(&mut check.msg_receiver).await;

        assert_eq!(
            check.cost_model_map.read().unwrap().len(),
            test_models.len()
        );
    }

    #[tokio::test]
    async fn should_watch_model_remove() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        // insert 2 cost models for different deployment_id
        let test_models = test::test_data();
        add_cost_models(&pgpool, to_db_models(test_models.clone())).await;

        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert_eq!(check.cost_model_map.read().unwrap().len(), 2);

        // remove
        sqlx::query(r#"DELETE FROM "CostModels""#)
            .execute(&pgpool)
            .await
            .unwrap();

        check.msg_receiver.recv().await.expect("Channel failed");

        assert_eq!(check.cost_model_map.read().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn should_start_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        let check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert!(check.global_model.read().unwrap().is_some());
    }

    #[tokio::test]
    async fn should_watch_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;

        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        check.msg_receiver.recv().await.expect("Channel failed");

        assert!(check.global_model.read().unwrap().is_some());
    }

    #[tokio::test]
    async fn should_remove_global_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let global_model = global_cost_model();
        add_cost_models(&pgpool, vec![global_model.clone()]).await;

        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert!(check.global_model.read().unwrap().is_some());

        sqlx::query(r#"DELETE FROM "CostModels""#)
            .execute(&pgpool)
            .await
            .unwrap();

        check.msg_receiver.recv().await.expect("Channel failed");

        assert_eq!(check.cost_model_map.read().unwrap().len(), 0);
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
        ctx.insert(AgoraQuery {
            deployment_id,
            query: "query { a(skip: 10), b(bob: 5) }".into(),
            variables: "".into(),
        });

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
        ctx.insert(AgoraQuery {
            deployment_id,
            query: "query { a(skip: 10), b(bob: 5) }".into(),
            variables: "".into(),
        });
        let minimal_value = 500000000000000;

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
        ctx.insert(AgoraQuery {
            deployment_id,
            query: "query { a(skip: 10), b(bob: 5) }".into(),
            variables: "".into(),
        });

        let minimal_global_value = 20000000000000;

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

    /// Prices `a { b }` with its own rule, so the cost model follows fragments inside fields too.
    const NESTED_MODEL: &str = "query { a { b } } => 0.001; default => 0.0001;";

    /// A check that prices every query with a global model, built without a database.
    fn check_with_global_model(model: &str) -> MinimumValue {
        let (_, msg_receiver) = mpsc::channel(1);
        MinimumValue {
            cost_model_map: Default::default(),
            global_model: Arc::new(RwLock::new(Some(
                compile_cost_model(model.to_string(), String::new()).unwrap(),
            ))),
            watcher_cancel_token: CancellationToken::new(),
            updated_at: Arc::new(RwLock::new(Instant::now())),
            grace_period: Duration::ZERO,
            msg_receiver,
        }
    }

    fn expected_value_of(check: &MinimumValue, query: &str) -> anyhow::Result<u128> {
        check.expected_value(&AgoraQuery {
            deployment_id: test::test_data()[1].deployment,
            query: query.to_string(),
            variables: String::new(),
        })
    }

    /// A query that spreads fragment F0, where each fragment spreads the next one `copies` times
    /// and the last one selects a field.
    fn fragment_tree(length: usize, copies: usize) -> String {
        let mut query = String::from("query { ...F0 }");
        for i in 0..length {
            let spreads = format!(" ...F{}", i + 1).repeat(copies);
            query.push_str(&format!(" fragment F{i} on Query {{{spreads} }}"));
        }
        query + &format!(" fragment F{length} on Query {{ a }}")
    }

    #[test]
    fn a_fragment_that_spreads_itself_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        let query = "query { ...F } fragment F on Query { ...F }";
        let error = expected_value_of(&check, query).unwrap_err();
        assert!(error.to_string().contains("loop"), "{error}");
    }

    #[test]
    fn a_fragment_loop_inside_a_field_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        let query = "query { a { ...F } } fragment F on A { ...G } fragment G on A { ...F }";
        let error = expected_value_of(&check, query).unwrap_err();
        assert!(error.to_string().contains("loop"), "{error}");
    }

    #[test]
    fn a_fragment_chain_longer_than_the_limit_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // The query's spread of F0 counts as 1, then each fragment in the chain adds 1 more.
        expected_value_of(&check, &fragment_tree(999, 1)).expect("1,000 spreads are allowed");
        let error = expected_value_of(&check, &fragment_tree(1000, 1)).unwrap_err();
        assert!(error.to_string().contains("more than"), "{error}");
    }

    #[test]
    fn fragments_that_multiply_past_the_limit_are_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // Each fragment spreads the next one twice, so 10 levels expand to 2,047 spreads.
        let error = expected_value_of(&check, &fragment_tree(10, 2)).unwrap_err();
        assert!(error.to_string().contains("more than"), "{error}");
    }

    #[test]
    fn a_query_with_fragments_is_priced_like_the_same_query_without_them() {
        let check = check_with_global_model(NESTED_MODEL);
        let with_fragments =
            "query { ...F } fragment F on Query { a { ...G } } fragment G on A { b }";
        let nested_rule_price = 1_000_000_000_000_000;
        assert_eq!(
            expected_value_of(&check, with_fragments).unwrap(),
            nested_rule_price
        );
        assert_eq!(
            expected_value_of(&check, "query { a { b } }").unwrap(),
            nested_rule_price
        );
    }

    #[test]
    fn a_query_the_cost_model_cannot_price_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // The cost model refuses directives it does not know.
        let error = expected_value_of(&check, "query { a @unknown { b } }").unwrap_err();
        assert!(error.to_string().contains("could not price"), "{error}");
    }

    #[test]
    fn a_query_the_cost_model_has_no_price_for_is_refused() {
        let check = check_with_global_model("query { a } => 0.001;");
        let error = expected_value_of(&check, "query { b }").unwrap_err();
        assert!(error.to_string().contains("could not price"), "{error}");
    }

    #[test]
    fn a_query_that_cannot_be_read_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        let error = expected_value_of(&check, "query { a").unwrap_err();
        assert!(error.to_string().contains("could not read"), "{error}");
    }

    #[test]
    fn a_price_too_large_for_a_receipt_is_never_met() {
        // 10^22 GRT is 10^40 wei, more than the largest value a receipt can carry.
        let check = check_with_global_model("default => 10000000000000000000000;");
        assert_eq!(expected_value_of(&check, "query { a }").unwrap(), u128::MAX);
    }

    #[test]
    fn a_query_without_a_cost_model_still_needs_1_wei() {
        let check = check_with_global_model(NESTED_MODEL);
        *check.global_model.write().unwrap() = None;
        assert_eq!(
            expected_value_of(&check, "query { a @unknown }").unwrap(),
            1
        );
    }
}
