// Copyright 2023-, GraphOps and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use ::cost_model::{Context as AgoraContext, CostModel, QueryVariables};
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
    constants::{MAX_PRICED_QUERY_DEPTH, MAX_PRICED_QUERY_SELECTIONS},
    database::cost_model,
    tap::{CheckingReceipt, TapReceipt},
};

// we only accept receipts with minimal 1 wei grt
const MINIMAL_VALUE: u128 = 1;

/// A query and its variables, priced with the cost model for its deployment
pub struct AgoraQuery {
    pub deployment_id: DeploymentId,
    pub query: String,
    pub variables: String,
}

type CostModelMap = Arc<RwLock<HashMap<DeploymentId, CostModel>>>;
type GlobalModel = Arc<RwLock<Option<CostModel>>>;
type GracePeriod = Arc<RwLock<Instant>>;

/// Refuses a receipt worth less than the indexer's cost model charges for its query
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
        let model = match compile_model_row(Some(model), variables) {
            Ok(model) => model,
            Err(error) => return log_model_ignored(&deployment, &error),
        };

        match deployment.as_str() {
            "global" => {
                *self.global_model.write().unwrap() = model;
            }
            deployment_id => match DeploymentId::from_str(deployment_id) {
                Ok(deployment_id) => {
                    let mut cost_model_write = self.cost_models.write().unwrap();
                    match model {
                        Some(model) => cost_model_write.insert(deployment_id, model),
                        None => cost_model_write.remove(&deployment_id),
                    };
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

        let reload = MinimumValue::value_check_reload(
            &self.pgpool,
            self.cost_models.clone(),
            self.global_model.clone(),
        )
        .await;
        if let Err(error) = reload {
            tracing::error!(%error, "Could not reload cost models; keeping the ones already loaded");
            return;
        }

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
        // A deployment's own model replaces the global one. Pricing the rest of a query with
        // the global model would let 1 unpriced field drop the deployment's rules for the others.
        let deployment_models = self.cost_model_map.read().unwrap();
        let global_model = self.global_model.read().unwrap();
        let Some(model) = deployment_models
            .get(&agora_query.deployment_id)
            .or(global_model.as_ref())
        else {
            return Ok(MINIMAL_VALUE);
        };
        let mut context = AgoraContext::new(&agora_query.query, &agora_query.variables)
            .map_err(|error| anyhow!("The cost model could not read the query: {error}"))?;
        // graph-node refuses a query that holds more or fewer than 1 operation, so none is priced.
        if context.operations.len() != 1 {
            bail!("The query must hold exactly 1 operation for graph-node to run it");
        }
        // The cost model prices the first fragment with a given name, while graph-node runs the last.
        let mut fragment_names = HashSet::new();
        if let Some(fragment) = context
            .fragments
            .iter()
            .find(|fragment| !fragment_names.insert(fragment.name))
        {
            bail!(
                "The query defines fragment {} more than once",
                fragment.name
            );
        }
        remove_undeclared_variables(&mut context);
        apply_variable_defaults(&mut context);
        widen_large_integer_variables(&mut context.variables);
        drop_arguments_with_unset_variables(&mut context);
        ensure_query_is_bounded_for_pricing(&context)?;
        let fee = model
            .cost_with_context(&context)
            .map_err(|error| anyhow!("The cost model could not price the query: {error}"))?;
        // A fee too large for a u128 is more than any receipt can carry, so no receipt meets it.
        // A receipt always needs at least 1 wei, as it does when there is no cost model.
        Ok(fee.to_u128().unwrap_or(u128::MAX).max(MINIMAL_VALUE))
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
        let global_row = cost_model::global_cost_model(pgpool).await?;

        // Compile before taking the locks, so request checks never wait on a recompile.
        let mut broken = Vec::new();
        let mut compiled: HashMap<_, _> = models
            .into_iter()
            .flat_map(|record| {
                let deployment: String = record.try_get("deployment").ok()?;
                let model: Option<String> = record.try_get("model").ok()?;
                let variables: Option<String> = record.try_get("variables").ok()?;
                let Ok(deployment_id) = DeploymentId::from_str(&deployment) else {
                    tracing::error!(
                        deployment,
                        "Leaving out a cost model with an invalid deployment"
                    );
                    return None;
                };
                match compile_model_row(model, variables.unwrap_or_default()) {
                    Ok(model) => model.map(|model| (deployment_id, model)),
                    Err(error) => {
                        log_model_ignored(&deployment, &error);
                        broken.push(deployment_id);
                        None
                    }
                }
            })
            .collect();
        let global = global_row.map(|row| {
            let variables = row.variables.map(|v| v.to_string()).unwrap_or_default();
            compile_model_row(row.model, variables)
                .inspect_err(|error| log_model_ignored("global", error))
        });

        // A model that does not compile leaves the one already loaded in place.
        let mut cost_models = cost_model_map.write().unwrap();
        for deployment_id in broken {
            if let Some(model) = cost_models.remove(&deployment_id) {
                compiled.insert(deployment_id, model);
            }
        }
        *cost_models = compiled;
        drop(cost_models);

        match global {
            Some(Ok(model)) => *global_model.write().unwrap() = model,
            Some(Err(_)) => {}
            None => *global_model.write().unwrap() = None,
        }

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

fn variable_definitions<'a, 'q>(
    operation: &'a q::OperationDefinition<'q, &'q str>,
) -> &'a [q::VariableDefinition<'q, &'q str>] {
    match operation {
        q::OperationDefinition::SelectionSet(_) => &[],
        q::OperationDefinition::Query(query) => &query.variable_definitions,
        q::OperationDefinition::Mutation(mutation) => &mutation.variable_definitions,
        q::OperationDefinition::Subscription(subscription) => &subscription.variable_definitions,
    }
}

/// Keeps only the variables the operation declares. graph-node reads any other variable as null,
/// so a value the request sends for one must not change the price.
fn remove_undeclared_variables(context: &mut AgoraContext) {
    let declared: HashSet<&str> = context
        .operations
        .iter()
        .flat_map(variable_definitions)
        .map(|definition| definition.name)
        .collect();
    context
        .variables
        .0
        .retain(|name, _| declared.contains(name.as_str()));
}

/// Gives each variable the request leaves out the default its operation declares, as
/// graph-node does when it runs the query. The cost model applies no defaults itself, so it
/// could not price a query that relies on one.
fn apply_variable_defaults(context: &mut AgoraContext) {
    for operation in &context.operations {
        for definition in variable_definitions(operation) {
            if let Some(default) = &definition.default_value {
                context
                    .variables
                    .0
                    .entry(definition.name.to_string())
                    .or_insert_with(|| default.into_static());
            }
        }
    }
}

/// Leaves out each field argument that uses a variable the request does not set and that has
/// no declared default. graph-node reads such a variable as null, while the cost model could not
/// price a query that holds one.
fn drop_arguments_with_unset_variables(context: &mut AgoraContext) {
    let variables = &context.variables;
    for operation in &mut context.operations {
        let selection_set = match operation {
            q::OperationDefinition::SelectionSet(selection_set) => selection_set,
            q::OperationDefinition::Query(query) => &mut query.selection_set,
            q::OperationDefinition::Mutation(mutation) => &mut mutation.selection_set,
            q::OperationDefinition::Subscription(subscription) => &mut subscription.selection_set,
        };
        drop_unset_arguments(selection_set, variables);
    }
    for fragment in &mut context.fragments {
        settle_skip_and_include(&mut fragment.directives, variables);
        drop_unset_arguments(&mut fragment.selection_set, variables);
    }
}

/// The query parser refuses nesting deeper than 50 levels, so this recursion stays shallow.
fn drop_unset_arguments<'q>(
    selection_set: &mut q::SelectionSet<'q, &'q str>,
    variables: &QueryVariables,
) {
    for selection in &mut selection_set.items {
        match selection {
            q::Selection::Field(field) => {
                field
                    .arguments
                    .retain_mut(|(_, value)| remove_unset_variables(value, variables));
                settle_skip_and_include(&mut field.directives, variables);
                drop_unset_arguments(&mut field.selection_set, variables);
            }
            q::Selection::InlineFragment(inline) => {
                settle_skip_and_include(&mut inline.directives, variables);
                drop_unset_arguments(&mut inline.selection_set, variables)
            }
            // graph-node ignores @skip and @include on a fragment spread, so the price must too.
            q::Selection::FragmentSpread(spread) => spread
                .directives
                .retain(|directive| !matches!(directive.name, "skip" | "include")),
        }
    }
}

/// Prepares unset variables for pricing, which graph-node reads as null: an object field set to
/// one is left out, and a list item set to one becomes null. Returns false when the value itself
/// is an unset variable.
fn remove_unset_variables<'q>(
    value: &mut q::Value<'q, &'q str>,
    variables: &QueryVariables,
) -> bool {
    match value {
        q::Value::Variable(name) => variables.contains_key(*name),
        q::Value::List(items) => {
            for item in items {
                if !remove_unset_variables(item, variables) {
                    *item = q::Value::Null;
                }
            }
            true
        }
        q::Value::Object(fields) => {
            fields.retain(|_, field| remove_unset_variables(field, variables));
            true
        }
        _ => true,
    }
}

/// graph-node reads a `@skip` or `@include` condition that is not a set Boolean, such as an unset
/// variable, as false. The cost model cannot read such a condition, so it becomes false here too.
fn settle_skip_and_include<'q>(
    directives: &mut [q::Directive<'q, &'q str>],
    variables: &QueryVariables,
) {
    for directive in directives
        .iter_mut()
        .filter(|directive| matches!(directive.name, "skip" | "include"))
    {
        for (name, value) in &mut directive.arguments {
            if *name == "if" {
                let condition = match value {
                    q::Value::Boolean(condition) => *condition,
                    q::Value::Variable(variable) => {
                        matches!(variables.get(*variable), Some(q::Value::Boolean(true)))
                    }
                    _ => false,
                };
                *value = q::Value::Boolean(condition);
            }
        }
    }
}

/// The variable reader keeps only 32-bit integers as numbers, so a bigger one, such as a
/// timestamp, arrives as a float that the cost model cannot use in a price. Such a float becomes a
/// string of digits, which the cost model reads as a number. Smaller floats stay floats.
fn widen_large_integer_variables(variables: &mut QueryVariables) {
    fn widen(value: &mut q::Value<'static, String>) {
        match value {
            q::Value::Float(float)
                if float.is_finite()
                    && float.fract() == 0.0
                    && !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(float) =>
            {
                *value = q::Value::String(format!("{float:.0}"));
            }
            q::Value::List(items) => items.iter_mut().for_each(widen),
            q::Value::Object(fields) => fields.values_mut().for_each(widen),
            _ => {}
        }
    }
    variables.0.values_mut().for_each(widen);
}

/// Refuses a query whose fragments loop, or that expands past [`MAX_PRICED_QUERY_SELECTIONS`]
/// selections or [`MAX_PRICED_QUERY_DEPTH`] levels. The cost model expands fragments without limit
/// on the request's own thread, so such a query could crash the service or stall it for seconds.
fn ensure_query_is_bounded_for_pricing(context: &AgoraContext) -> anyhow::Result<()> {
    let fragments = &context.fragments;
    // The cost model uses the first fragment with a given name, so this does too.
    let mut by_name = HashMap::new();
    for (index, fragment) in fragments.iter().enumerate() {
        by_name.entry(fragment.name).or_insert(index);
    }
    let shapes: Vec<Shape> = fragments
        .iter()
        .map(|fragment| Shape::of(&fragment.selection_set, &by_name))
        .collect();

    // Expand a fragment once every fragment it spreads is expanded, starting from those that
    // spread none, so a long chain never recurses. A fragment left unexpanded spreads itself,
    // directly or through others.
    let mut spread_by = vec![Vec::new(); fragments.len()];
    for (fragment, shape) in shapes.iter().enumerate() {
        for &(target, _) in &shape.spreads {
            spread_by[target].push(fragment);
        }
    }
    let mut unexpanded_targets: Vec<usize> =
        shapes.iter().map(|shape| shape.spreads.len()).collect();
    let mut ready: Vec<usize> = (0..fragments.len())
        .filter(|&fragment| unexpanded_targets[fragment] == 0)
        .collect();
    let mut expanded = vec![Expanded::default(); fragments.len()];
    let mut expanded_count = 0;
    while let Some(fragment) = ready.pop() {
        expanded[fragment] = shapes[fragment].expand(&expanded);
        expanded_count += 1;
        for &parent in &spread_by[fragment] {
            unexpanded_targets[parent] -= 1;
            if unexpanded_targets[parent] == 0 {
                ready.push(parent);
            }
        }
    }
    if expanded_count < fragments.len() {
        bail!("The query's fragments spread each other in a loop");
    }

    let mut query = Expanded::default();
    for operation in &context.operations {
        let selection_set = match operation {
            q::OperationDefinition::SelectionSet(selection_set) => selection_set,
            q::OperationDefinition::Query(query) => &query.selection_set,
            q::OperationDefinition::Mutation(mutation) => &mutation.selection_set,
            q::OperationDefinition::Subscription(subscription) => &subscription.selection_set,
        };
        let operation = Shape::of(selection_set, &by_name).expand(&expanded);
        query.selections = query.selections.saturating_add(operation.selections);
        query.depth = query.depth.max(operation.depth);
    }
    if query.depth > MAX_PRICED_QUERY_DEPTH {
        bail!("The query nests over {MAX_PRICED_QUERY_DEPTH} levels deep, counting its fragments");
    }
    if query.selections > MAX_PRICED_QUERY_SELECTIONS {
        bail!(
            "The query holds over {MAX_PRICED_QUERY_SELECTIONS} selections, counting its fragments"
        );
    }
    Ok(())
}

/// What a selection set holds before the fragments it spreads are expanded.
struct Shape {
    /// The fragments it spreads, once per spread, each with the level the spread sits at.
    spreads: Vec<(usize, usize)>,
    /// How many selections it holds itself, its spreads included.
    selections: usize,
    /// How many levels its own selections nest.
    depth: usize,
}

/// What a selection set amounts to once every fragment it spreads is expanded.
#[derive(Clone, Copy, Default)]
struct Expanded {
    selections: usize,
    depth: usize,
}

impl Shape {
    fn of<'q>(
        selection_set: &q::SelectionSet<'q, &'q str>,
        by_name: &HashMap<&'q str, usize>,
    ) -> Self {
        let mut shape = Shape {
            spreads: Vec::new(),
            selections: 0,
            depth: 0,
        };
        shape.add(selection_set, by_name, 1);
        shape
    }

    /// Adds the selections of a set that sits `level` levels deep. The query parser refuses
    /// nesting deeper than 50 levels, so this recursion stays shallow.
    fn add<'q>(
        &mut self,
        selection_set: &q::SelectionSet<'q, &'q str>,
        by_name: &HashMap<&'q str, usize>,
        level: usize,
    ) {
        for selection in &selection_set.items {
            self.selections += 1;
            self.depth = self.depth.max(level);
            match selection {
                q::Selection::Field(field) => self.add(&field.selection_set, by_name, level + 1),
                q::Selection::InlineFragment(inline) => {
                    self.add(&inline.selection_set, by_name, level + 1)
                }
                // A spread of a fragment the query never defines leads nowhere, so it is left out.
                q::Selection::FragmentSpread(spread) => {
                    if let Some(&target) = by_name.get(spread.fragment_name) {
                        self.spreads.push((target, level));
                    }
                }
            }
        }
    }

    /// Expands the spreads, given every fragment they name already expanded.
    fn expand(&self, expanded: &[Expanded]) -> Expanded {
        let mut result = Expanded {
            selections: self.selections,
            depth: self.depth,
        };
        for &(target, level) in &self.spreads {
            result.selections = result
                .selections
                .saturating_add(expanded[target].selections);
            result.depth = result
                .depth
                .max(level.saturating_add(expanded[target].depth));
        }
        result
    }
}

/// Compiles a cost model row. A row with no rules gives no model, since the cost model would read
/// it as pricing nothing and refuse every query.
fn compile_model_row(
    model: Option<String>,
    variables: String,
) -> anyhow::Result<Option<CostModel>> {
    let has_rules = |model: &String| {
        model.lines().any(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
    };
    match model.filter(has_rules) {
        Some(model) => compile_cost_model(model, variables).map(Some),
        None => Ok(None),
    }
}

fn log_model_ignored(deployment: &str, error: &anyhow::Error) {
    tracing::error!(
        deployment,
        %error,
        "Ignoring a cost model that does not compile; any model already loaded stays in use"
    );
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

    use super::{compile_cost_model, compile_model_row, AgoraQuery, MinimumValue};
    use crate::{
        database::cost_model::{
            test::{self, add_cost_models, global_cost_model, to_db_models},
            DbCostModel,
        },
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

        // A row with no model text counts as no model.
        let with_rules = test_models.iter().filter(|model| model.model.is_some());
        assert_eq!(
            check.cost_model_map.read().unwrap().len(),
            with_rules.count()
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
    async fn should_treat_a_global_row_without_a_model_as_no_model() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let global_without_model = DbCostModel {
            deployment: "global".to_string(),
            model: None,
            variables: None,
        };
        add_cost_models(&pgpool, vec![global_without_model]).await;

        let check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;
        assert!(check.global_model.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn should_keep_watching_after_a_model_that_does_not_compile() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;

        let broken = DbCostModel {
            deployment: test::test_data()[0].deployment.to_string(),
            model: Some("not a cost model".to_string()),
            variables: None,
        };
        add_cost_models(&pgpool, vec![broken]).await;
        check.msg_receiver.recv().await.expect("Channel failed");
        assert_eq!(check.cost_model_map.read().unwrap().len(), 0);

        add_cost_models(&pgpool, vec![global_cost_model()]).await;
        check.msg_receiver.recv().await.expect("Channel failed");
        assert!(check.global_model.read().unwrap().is_some());
    }

    #[tokio::test]
    async fn should_keep_the_previous_model_when_an_update_does_not_compile() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let deployment = test::test_data()[1].deployment;
        let deployment_model = DbCostModel {
            deployment: deployment.to_string(),
            model: Some("default => 1;".to_string()),
            variables: None,
        };
        add_cost_models(&pgpool, vec![global_cost_model(), deployment_model]).await;
        let mut check = MinimumValue::new(pgpool.clone(), Duration::from_secs(0)).await;

        // indexer-agent's trigger sends a change without its model text, so the service reloads.
        for statement in [
            r#"ALTER TABLE "CostModels" DISABLE TRIGGER cost_models_update"#,
            r#"UPDATE "CostModels" SET model = 'not a cost model'"#,
            r#"SELECT pg_notify('cost_models_update_notification', '{"tg_op": "INSERT"}')"#,
        ] {
            sqlx::query(statement).execute(&pgpool).await.unwrap();
        }
        check.msg_receiver.recv().await.expect("Channel failed");

        assert!(check
            .cost_model_map
            .read()
            .unwrap()
            .contains_key(&deployment));
        assert!(check.global_model.read().unwrap().is_some());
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
        expected_value_with_variables(check, query, "")
    }

    fn expected_value_with_variables(
        check: &MinimumValue,
        query: &str,
        variables: &str,
    ) -> anyhow::Result<u128> {
        check.expected_value(&AgoraQuery {
            deployment_id: test::test_data()[1].deployment,
            query: query.to_string(),
            variables: variables.to_string(),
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

    /// A query that spreads fragment F0, where each fragment spreads the next one inside `wrap`
    /// inline fragments and the last one selects a field.
    fn wrapped_fragment_chain(length: usize, wrap: usize) -> String {
        let mut query = String::from("query { ...F0 }");
        for i in 0..length {
            let open = "... on Query { ".repeat(wrap);
            let close = "}".repeat(wrap);
            query.push_str(&format!(
                " fragment F{i} on Query {{ {open}...F{} {close} }}",
                i + 1
            ));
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
    fn fragments_nested_past_the_depth_limit_are_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // Each fragment spreads the next one 9 inline fragments deep, so it adds 10 levels.
        expected_value_of(&check, &wrapped_fragment_chain(99, 9)).expect("992 levels are allowed");
        let error = expected_value_of(&check, &wrapped_fragment_chain(100, 9)).unwrap_err();
        assert!(error.to_string().contains("levels deep"), "{error}");
    }

    #[test]
    fn fragments_that_multiply_past_the_selection_limit_are_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // Each fragment spreads the next one twice, so 17 levels expand to over 200,000 spreads.
        let error = expected_value_of(&check, &fragment_tree(17, 2)).unwrap_err();
        assert!(error.to_string().contains("selections"), "{error}");
    }

    #[test]
    fn a_wide_fragment_spread_past_the_selection_limit_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        let spread_times = |times: usize| {
            let fields = " c".repeat(1000);
            format!(
                "query {{{} }} fragment F on Query {{{fields} }}",
                " ...F".repeat(times)
            )
        };
        // Each spread counts once, plus the 1,000 fields it brings in.
        expected_value_of(&check, &spread_times(99)).expect("99,099 selections are allowed");
        let error = expected_value_of(&check, &spread_times(100)).unwrap_err();
        assert!(error.to_string().contains("selections"), "{error}");
    }

    #[test]
    fn a_query_past_the_selection_limit_is_refused_without_fragments() {
        let check = check_with_global_model(NESTED_MODEL);
        let query = format!("query {{{} }}", " a".repeat(100_001));
        let error = expected_value_of(&check, &query).unwrap_err();
        assert!(error.to_string().contains("selections"), "{error}");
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

    #[test]
    fn a_variable_the_request_leaves_out_takes_its_declared_default() {
        let model = "query { a(first: $n) } => $n * 0.001; default => 0.0001;";
        let check = check_with_global_model(model);
        let query =
            "query Q($n: Int = 100, $c: Boolean = false) { a(first: $n) c @include(if: $c) }";
        // $n defaults to 100, so a costs 0.1 GRT, and $c defaults to false, so c is left out.
        assert_eq!(
            expected_value_of(&check, query).unwrap(),
            100_000_000_000_000_000
        );
        // A value the request gives wins over the default.
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"n": 10}"#).unwrap(),
            10_000_000_000_000_000
        );
    }

    #[test]
    fn an_argument_whose_variable_is_left_unset_is_left_out() {
        let model = "query { tokens(skip: $s) } => $s * 0.00001; default => 0.0001;";
        let check = check_with_global_model(model);
        let query =
            "query Q($first: Int, $skip: Int) { tokens(first: $first, skip: $skip) { id } }";
        // With $skip unset, tokens has no skip argument, so only the default price applies.
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"first": 100}"#).unwrap(),
            100_000_000_000_000
        );
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"first": 100, "skip": 1000}"#)
                .unwrap(),
            10_000_000_000_000_000
        );
    }
    #[test]
    fn an_unset_variable_inside_an_object_leaves_out_only_its_field() {
        let model = "query { tokens(where: { owner: $o }) } => 0.01; default => 0.0001;";
        let check = check_with_global_model(model);
        let query = "query Q($owner: String, $after: String) \
                     { tokens(where: { owner: $owner, id_gt: $after }) { id } }";
        // With $after unset, graph-node runs where: { owner: \"0x1\" }, which the rule prices.
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"owner": "0x1"}"#).unwrap(),
            10_000_000_000_000_000
        );
    }

    #[test]
    fn a_variable_too_large_for_32_bits_is_still_priced() {
        let model = "query { swaps(first: $n) } => $n * 0.000000001; default => 0.0001;";
        let check = check_with_global_model(model);
        let query = "query Q($n: Int) { swaps(first: $n) { id } }";
        // 5,000,000,000 times 10^-9 GRT is 5 GRT.
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"n": 5000000000}"#).unwrap(),
            5_000_000_000_000_000_000
        );
    }

    #[test]
    fn a_deployment_model_with_no_price_for_a_query_refuses_it_despite_a_global_model() {
        let check = check_with_global_model("default => 0.0001;");
        check.cost_model_map.write().unwrap().insert(
            test::test_data()[1].deployment,
            compile_cost_model("query { pairs } => 0.01;".to_string(), String::new()).unwrap(),
        );
        assert_eq!(
            expected_value_of(&check, "query { pairs }").unwrap(),
            10_000_000_000_000_000
        );
        // The global price must not undercut the deployment's own rule for pairs.
        for query in ["query { tokens }", "query { pairs tokens }"] {
            let error = expected_value_of(&check, query).unwrap_err();
            assert!(error.to_string().contains("could not price"), "{error}");
        }
    }

    #[test]
    fn a_query_with_more_than_1_operation_is_refused() {
        let model = "query { a(first: $n) } => $n * 0.001; default => 0.0001;";
        let check = check_with_global_model(model);
        // graph-node runs no query that holds more than 1 operation, whatever name it is sent.
        let query =
            "query A($n: Int = 1) { a(first: $n) } query B($n: Int = 1000) { a(first: $n) }";
        let error = expected_value_of(&check, query).unwrap_err();
        assert!(error.to_string().contains("1 operation"), "{error}");
        let error = expected_value_of(&check, "fragment F on Query { a }").unwrap_err();
        assert!(error.to_string().contains("1 operation"), "{error}");
    }
    #[test]
    fn a_variable_the_query_does_not_declare_is_read_as_unset() {
        let model = "query { tokens(first: $n) } => $n * 0.0001; default => 0.01;";
        let check = check_with_global_model(model);
        // graph-node reads only declared variables, so it runs first: null, which means 100 rows.
        let query = "query { tokens(first: $n) { id } }";
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"n": 1}"#).unwrap(),
            10_000_000_000_000_000
        );
    }
    #[test]
    fn an_unset_skip_or_include_condition_reads_as_false() {
        let check = check_with_global_model("query { b } => 1; default => 0.0001;");
        let a_only = 100_000_000_000_000;
        let a_and_b = 1_000_100_000_000_000_000;
        // graph-node reads an unset condition as false: @include leaves b out, @skip keeps it.
        let include = "query Q($c: Boolean) { a b @include(if: $c) }";
        assert_eq!(expected_value_of(&check, include).unwrap(), a_only);
        let skip = "query Q($c: Boolean) { a b @skip(if: $c) }";
        assert_eq!(expected_value_of(&check, skip).unwrap(), a_and_b);
        // An undeclared variable is unset as well, so it cannot skip b either.
        let undeclared = "query { a b @skip(if: $x) }";
        assert_eq!(
            expected_value_with_variables(&check, undeclared, r#"{"x": true}"#).unwrap(),
            a_and_b
        );
    }
    #[test]
    fn a_small_whole_number_float_still_matches_a_float_rule() {
        let model = "query { trades(where: { price: 100.0 }) } => 0.1; default => 0.0001;";
        let check = check_with_global_model(model);
        let query = "query Q($p: BigDecimal) { trades(where: { price: $p }) { id } }";
        assert_eq!(
            expected_value_with_variables(&check, query, r#"{"p": 100.0}"#).unwrap(),
            100_000_000_000_000_000
        );
    }
    #[test]
    fn a_query_that_defines_a_fragment_twice_is_refused() {
        let check = check_with_global_model(NESTED_MODEL);
        // The cost model prices the first F, while graph-node runs the last one.
        let query = "query { ...F } fragment F on Query { a } fragment F on Query { a { b } }";
        let error = expected_value_of(&check, query).unwrap_err();
        assert!(error.to_string().contains("more than once"), "{error}");
    }
    #[test]
    fn a_query_priced_at_0_still_needs_1_wei() {
        let check = check_with_global_model("default => 0;");
        assert_eq!(expected_value_of(&check, "query { a }").unwrap(), 1);
    }
    #[test]
    fn a_cost_model_row_without_rules_counts_as_no_model() {
        assert!(compile_model_row(None, String::new()).unwrap().is_none());
        let only_a_comment = Some(" \n# no rules yet\n".to_string());
        assert!(compile_model_row(only_a_comment, String::new())
            .unwrap()
            .is_none());
        let broken = Some("not a cost model".to_string());
        assert!(compile_model_row(broken, String::new()).is_err());
        let model = Some("default => 0.0001;".to_string());
        assert!(compile_model_row(model, String::new()).unwrap().is_some());
    }
    #[test]
    fn skip_and_include_apply_to_a_fragment_definition_but_not_its_spread() {
        let check = check_with_global_model("query { b } => 1; default => 0.0001;");
        let a_only = 100_000_000_000_000;
        let a_and_b = 1_000_100_000_000_000_000;
        // graph-node ignores these directives on a fragment spread, so it runs b.
        let unset = "query Q($c: Boolean) { a ...F @include(if: $c) } fragment F on Query { b }";
        assert_eq!(expected_value_of(&check, unset).unwrap(), a_and_b);
        let literal = "query { a ...F @skip(if: true) } fragment F on Query { b }";
        assert_eq!(expected_value_of(&check, literal).unwrap(), a_and_b);
        // graph-node applies them on the fragment definition, reading an unset condition as false.
        let on_definition =
            "query Q($c: Boolean) { a ...F } fragment F on Query @include(if: $c) { b }";
        assert_eq!(expected_value_of(&check, on_definition).unwrap(), a_only);
    }
}
