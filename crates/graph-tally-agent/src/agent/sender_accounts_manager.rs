// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    str::FromStr,
    sync::LazyLock,
    time::Duration,
};

use anyhow::{anyhow, bail, Context};
use futures::{stream, StreamExt};
use indexer_allocation::Allocation;
use indexer_monitor::{EscrowAccounts, SubgraphClient};
use indexer_watcher::{
    map_watcher,
    notifications::{recv_notification, RECONNECT_DELAY},
    watch_pipe,
};
use prometheus::{register_counter_vec, CounterVec};
use ractor::{Actor, ActorCell, ActorProcessingErr, ActorRef, SupervisionEvent};
use reqwest::Url;
use serde::Deserialize;
use sqlx::{postgres::PgListener, PgPool, Row};
use thegraph_core::{
    alloy::{hex::ToHexExt, primitives::Address, sol_types::Eip712Domain},
    AllocationId as AllocationIdCore, CollectionId,
};
use tokio::sync::watch::Receiver;

use super::sender_account::{
    SenderAccount, SenderAccountArgs, SenderAccountConfig, SenderAccountMessage,
};
use crate::{
    agent::sender_allocation::SenderAllocationMessage,
    backoff::{retry_with_backoff, STARTUP_ATTEMPTS, STARTUP_FIRST_RETRY_DELAY},
};

pub(crate) static RECEIPTS_CREATED: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "tap_receipts_received_total",
        "Receipts received since start of the program.",
        &["sender", "allocation"]
    )
    .unwrap()
});

const RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// A failed sender restart is tried again after 1s, with the wait doubling up to 60s.
const SENDER_RESTART_FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const SENDER_RESTART_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Notification received by pgnotify for V2 (Horizon) receipts
///
/// This contains a list of properties that are sent by postgres when a V2 receipt is inserted
#[derive(Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct NewReceiptNotification {
    /// id inside the table
    pub id: u64,
    /// collection id (V2 uses 32-byte collection_id)
    pub collection_id: String, // 64-character hex string from database
    /// address of wallet that signed this receipt
    pub signer_address: Address,
    /// timestamp of the receipt
    pub timestamp_ns: u64,
    /// value of the receipt
    pub value: u128,
}

impl NewReceiptNotification {
    /// Get the ID regardless of version
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Get the signer address regardless of version
    pub fn signer_address(&self) -> Address {
        self.signer_address
    }

    /// Get the timestamp regardless of version
    pub fn timestamp_ns(&self) -> u64 {
        self.timestamp_ns
    }

    /// Get the value regardless of version
    pub fn value(&self) -> u128 {
        self.value
    }

    /// Get the allocation ID for V2 receipts.
    #[tracing::instrument(skip(self), ret)]
    pub fn allocation_id(&self) -> anyhow::Result<AllocationId> {
        // Convert the hex string to CollectionId (trim spaces from fixed-length DB field)
        let trimmed = self.collection_id.trim();
        let hex_str = trimmed.strip_prefix("0x").unwrap_or(trimmed);
        match hex_str.len() {
            64 => {
                let normalized = format!("0x{hex_str}");
                let collection_id = CollectionId::from_str(&normalized)
                    .map_err(|e| anyhow!("Failed to parse collection_id '{trimmed}': {e}"))?;
                Ok(AllocationId(collection_id))
            }
            40 => {
                let normalized = format!("0x{hex_str}");
                let address = Address::from_str(&normalized).map_err(|e| {
                    anyhow!("Failed to parse legacy allocation_id '{trimmed}': {e}")
                })?;
                tracing::warn!(
                    collection_id = %trimmed,
                    "Received legacy 20-byte allocation_id in receipt notification; treating as collection_id"
                );
                Ok(AllocationId(CollectionId::from(address)))
            }
            other => bail!(
                "Invalid collection_id length: expected 64 or 40 hex chars, got {} ({})",
                other,
                trimmed
            ),
        }
    }
}

/// Manager Actor
#[derive(Debug, Clone)]
pub struct SenderAccountsManager;

/// Horizon allocation identifier backed by a 32-byte CollectionId.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct AllocationId(pub CollectionId);

impl AllocationId {
    /// Canonical hex (no 0x); 64 chars for Horizon
    pub fn to_hex(&self) -> String {
        self.0.encode_hex()
    }

    /// Get a 20-byte Address representation for Horizon allocations.
    pub fn address(&self) -> Address {
        AllocationIdCore::from(self.0).into_inner()
    }

    /// Normalized 20-byte address as lowercase hex (no 0x prefix).
    ///
    /// Behavior:
    /// - Horizon (V2): derives the 20-byte address from the 32-byte `CollectionId`
    ///   via `thegraph_core::AllocationId::from(collection_id)` (last 20 bytes) and encodes as hex.
    ///
    /// Use for:
    /// - Actor names and routing (consistent identity across versions)
    /// - Metrics labels (uniform 20-byte form)
    /// - Network subgraph queries (which expect allocation addresses)
    ///
    /// Do NOT use for Horizon database queries where `collection_id` is stored
    /// as 32-byte hex; use `to_hex()` / `CollectionId::encode_hex()` instead.
    pub fn address_hex(&self) -> String {
        self.address().encode_hex()
    }
}

impl Display for AllocationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Enum containing all types of messages that a [SenderAccountsManager] can receive
#[derive(Debug)]
#[cfg_attr(any(test, feature = "test"), derive(Clone))]
pub enum SenderAccountsManagerMessage {
    /// Spawn and Stop [SenderAccount]s that were added or removed
    /// in comparison with it current state and updates the state
    ///
    /// This tracks only v2 accounts
    UpdateSenderAccountsV2(HashSet<Address>),

    /// Tries again to restart the failed [SenderAccount]s whose pending allocations could not be
    /// loaded from the database
    RetrySenderAccountRestarts,
}

/// How starting a sender's [SenderAccount] went
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SenderAccountStart {
    /// The [SenderAccount] is running
    Started,
    /// The sender has no aggregator endpoint, so it stays denied until the configuration changes
    UnknownSender,
    /// The [SenderAccount] failed to start, or the sender could not be denied, so a restart round
    /// tries again
    Failed,
}

/// Arguments received in startup while spawing [SenderAccount] actor
pub struct SenderAccountsManagerArgs {
    /// Config forwarded to [SenderAccount]
    pub config: &'static SenderAccountConfig,
    /// Domain separator used for tap v2 (Horizon)
    pub domain_separator_v2: Eip712Domain,

    /// Database connection
    pub pgpool: PgPool,
    /// Watcher that returns a map of open and recently closed allocation ids
    pub indexer_allocations: Receiver<HashMap<Address, Allocation>>,
    /// Watcher containing the escrow accounts for v2
    pub escrow_accounts_v2: Receiver<EscrowAccounts>,
    /// Strict escrow accounts watcher (excludes thawing signers, for RAV verification)
    pub escrow_accounts_v2_strict: Receiver<EscrowAccounts>,
    /// SubgraphClient of the network subgraph
    pub network_subgraph: &'static SubgraphClient,
    /// Map containing all endpoints for senders provided in the config
    pub sender_aggregator_endpoints: HashMap<Address, Url>,

    /// Prefix used to bypass limitations of global actor registry (used for tests)
    pub prefix: Option<String>,
}

/// State for [SenderAccountsManager] actor
///
/// This is a separate instance that makes it easier to have mutable
/// reference, for more information check ractor library
pub struct State {
    sender_ids_v2: HashSet<Address>,
    new_receipts_watcher_handle_v2: Option<tokio::task::JoinHandle<()>>,

    config: &'static SenderAccountConfig,
    domain_separator_v2: Eip712Domain,
    pgpool: PgPool,
    // Raw allocation watcher (address -> Allocation). Normalized per-sender later.
    indexer_allocations: Receiver<HashMap<Address, Allocation>>,
    /// Watcher containing the escrow accounts for v2
    escrow_accounts_v2: Receiver<EscrowAccounts>,
    /// Strict escrow accounts watcher (excludes thawing signers, for RAV verification)
    escrow_accounts_v2_strict: Receiver<EscrowAccounts>,
    network_subgraph: &'static SubgraphClient,
    sender_aggregator_endpoints: HashMap<Address, Url>,
    prefix: Option<String>,
    /// Senders waiting for the next restart round. A retry is scheduled whenever this is not empty.
    senders_awaiting_restart: HashSet<Address>,
    /// Restart rounds that failed in a row, which sets the wait before the next round
    failed_restart_rounds: u32,
    /// Whether the last lookup of pending allocations for a restart failed
    restart_lookup_failed: bool,
}

#[async_trait::async_trait]
impl Actor for SenderAccountsManager {
    type Msg = SenderAccountsManagerMessage;
    type State = State;
    type Arguments = SenderAccountsManagerArgs;

    /// This is called in the [ractor::Actor::spawn] method and is used
    /// to process the [SenderAccountsManagerArgs] with a reference to the current
    /// actor
    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        SenderAccountsManagerArgs {
            config,
            domain_separator_v2,
            indexer_allocations,
            pgpool,
            escrow_accounts_v2,
            escrow_accounts_v2_strict,
            network_subgraph,
            sender_aggregator_endpoints,
            prefix,
        }: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        // Do not pre-map allocations globally. We keep the raw watcher and
        // normalize per SenderAccount.
        tracing::info!("Using raw indexer_allocations watcher; normalization happens per sender");
        // We only listen to Horizon notifications.
        let pool = &pgpool;
        let pglistener_v2 = retry_with_backoff(
            "connect the Postgres receipt listener",
            STARTUP_ATTEMPTS,
            STARTUP_FIRST_RETRY_DELAY,
            || async move { Ok(PgListener::connect_with(pool).await?) },
        )
        .await?;

        let myself_clone = myself.clone();
        let _escrow_accounts_v2 = escrow_accounts_v2.clone();
        watch_pipe(_escrow_accounts_v2, move |escrow_accounts| {
            let senders = escrow_accounts.get_senders();
            myself_clone
                .cast(SenderAccountsManagerMessage::UpdateSenderAccountsV2(
                    senders,
                ))
                .unwrap_or_else(|e| {
                    tracing::error!(error = ?e, "Error while updating sender_accounts v2");
                });
            async {}
        });

        let mut state = State {
            config,
            domain_separator_v2,
            sender_ids_v2: HashSet::new(),
            new_receipts_watcher_handle_v2: None,
            pgpool: pgpool.clone(),
            indexer_allocations,
            escrow_accounts_v2: escrow_accounts_v2.clone(),
            escrow_accounts_v2_strict,
            network_subgraph,
            sender_aggregator_endpoints,
            prefix: prefix.clone(),
            senders_awaiting_restart: HashSet::new(),
            failed_restart_rounds: 0,
            restart_lookup_failed: false,
        };
        let lookup_timeout = state.config.tap_sender_timeout;
        let state_ref = &state;
        let sender_allocation_v2 = retry_with_backoff(
            "load pending sender allocations",
            STARTUP_ATTEMPTS,
            STARTUP_FIRST_RETRY_DELAY,
            || async move {
                tokio::time::timeout(
                    lookup_timeout,
                    state_ref.get_pending_sender_allocation_id_v2(),
                )
                .await
                .with_context(|| format!("timed out after {lookup_timeout:?}"))?
            },
        )
        .await?;

        state.sender_ids_v2.extend(sender_allocation_v2.keys());
        let state_ref = &state;
        let failed_senders: Vec<Address> = stream::iter(sender_allocation_v2)
            .map(|(sender_id, allocation_ids)| {
                let supervisor = myself.get_cell();
                async move {
                    let start = state_ref
                        .create_or_deny_sender(supervisor, sender_id, allocation_ids)
                        .await;
                    (start == SenderAccountStart::Failed).then_some(sender_id)
                }
            })
            .buffer_unordered(10) // Limit concurrency to 10 senders at a time
            .filter_map(std::future::ready)
            .collect()
            .await;
        state.schedule_restart_round(&myself, failed_senders);

        // Start the new_receipts_watcher task that will consume from the `pglistener`
        // after starting all senders
        state.new_receipts_watcher_handle_v2 = Some(tokio::spawn(
            new_receipts_watcher()
                .actor_cell(myself.get_cell())
                .pglistener(pglistener_v2)
                .escrow_accounts_rx(escrow_accounts_v2)
                .maybe_prefix(prefix)
                .call(),
        ));

        tracing::info!("SenderAccountManager created!");
        Ok(state)
    }

    async fn post_stop(
        &self,
        _: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        // Abort the notification watcher on drop. Otherwise it may panic because the PgPool could
        // get dropped before. (Observed in tests)
        if let Some(handle) = &state.new_receipts_watcher_handle_v2 {
            handle.abort();
        }

        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        tracing::trace!(
            message = ?msg,
            "New SenderAccountManager message"
        );

        match msg {
            SenderAccountsManagerMessage::UpdateSenderAccountsV2(target_senders) => {
                // Create new sender accounts
                let mut failed_senders = Vec::new();
                for sender in target_senders.difference(&state.sender_ids_v2) {
                    let start = state
                        .create_or_deny_sender(myself.get_cell(), *sender, HashSet::new())
                        .await;
                    if start == SenderAccountStart::Failed {
                        failed_senders.push(*sender);
                    }
                }

                // Remove sender accounts
                for sender in state.sender_ids_v2.difference(&target_senders) {
                    if let Some(sender_handle) = ActorRef::<SenderAccountMessage>::where_is(
                        state.format_sender_account(sender),
                    ) {
                        sender_handle.stop(None);
                    }
                }

                state.sender_ids_v2 = target_senders;
                state.schedule_restart_round(&myself, failed_senders);
            }
            SenderAccountsManagerMessage::RetrySenderAccountRestarts => {
                let senders: HashSet<Address> = std::mem::take(&mut state.senders_awaiting_restart)
                    .into_iter()
                    .filter(|sender_id| state.should_restart(sender_id))
                    .collect();
                if senders.is_empty() {
                    state.failed_restart_rounds = 0;
                    state.restart_lookup_failed = false;
                } else {
                    state.restart_sender_accounts(&myself, senders).await;
                }
            }
        }
        Ok(())
    }

    // we define the supervisor event to overwrite the default behavior which
    // is shutdown the supervisor on actor termination events
    async fn handle_supervisor_evt(
        &self,
        myself: ActorRef<Self::Msg>,
        message: SupervisionEvent,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SupervisionEvent::ActorTerminated(cell, _, reason) => {
                let sender_id = cell.get_name();
                tracing::info!(?sender_id, ?reason, "Actor SenderAccount was terminated")
            }
            SupervisionEvent::ActorFailed(cell, error) => {
                let sender_id = cell.get_name();
                tracing::warn!(
                    ?sender_id,
                    ?error,
                    "Actor SenderAccount failed. Restarting..."
                );
                let Some(sender_id) = cell.get_name() else {
                    tracing::error!("SenderAllocation doesn't have a name");
                    return Ok(());
                };
                let mut splitter = sender_id.split(':');
                let Some(sender_id) = splitter.next_back() else {
                    tracing::error!(%sender_id, "Could not extract sender_id from name");
                    return Ok(());
                };
                let Ok(sender_id) = Address::parse_checksummed(sender_id, None) else {
                    tracing::error!(%sender_id, "Could not convert sender_id to Address");
                    return Ok(());
                };
                match splitter.next_back() {
                    Some("horizon") => {}
                    _ => {
                        tracing::error!(%sender_id, "Could not extract sender_type from name");
                        return Ok(());
                    }
                };

                if state.should_restart(&sender_id) {
                    state.restart_sender_account(&myself, sender_id).await;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl State {
    fn format_sender_account(&self, sender: &Address) -> String {
        let mut sender_allocation_id = String::new();
        if let Some(prefix) = &self.prefix {
            sender_allocation_id.push_str(prefix);
            sender_allocation_id.push(':');
        }
        sender_allocation_id.push_str("horizon:");
        sender_allocation_id.push_str(&format!("{sender}"));
        sender_allocation_id
    }

    /// Starts a sender's [SenderAccount] under the manager. When that fails, it denies the sender
    /// so it can no longer send queries.
    async fn create_or_deny_sender(
        &self,
        supervisor: ActorCell,
        sender_id: Address,
        allocation_ids: HashSet<AllocationId>,
    ) -> SenderAccountStart {
        tracing::info!(
            sender = %sender_id,
            initial_allocations = allocation_ids.len(),
            "Creating SenderAccount",
        );
        for alloc_id in &allocation_ids {
            tracing::debug!(
                allocation_id = %alloc_id,
                variant = "Horizon",
                address = %alloc_id.address(),
                "Initial allocation",
            );
        }

        let known_sender = self.sender_aggregator_endpoints.contains_key(&sender_id);
        let Err(e) = self
            .create_sender_account(supervisor, sender_id, allocation_ids)
            .await
        else {
            return SenderAccountStart::Started;
        };
        tracing::error!(
            "There was an error while starting the sender {}, denying it. Error: {:?}",
            sender_id,
            e
        );
        if let Err(error) = SenderAccount::deny_sender(&self.pgpool, sender_id).await {
            tracing::error!(
                %sender_id,
                error = format!("{error:#}"),
                "Could not deny the sender, trying again with the next restart round"
            );
            return SenderAccountStart::Failed;
        }
        if known_sender {
            SenderAccountStart::Failed
        } else {
            SenderAccountStart::UnknownSender
        }
    }

    /// Helper function to create a [SenderAccount]
    ///
    /// It takes the current [SenderAccountsManager] cell to use it
    /// as supervisor, sender address and a list of initial allocations
    ///
    async fn create_sender_account(
        &self,
        supervisor: ActorCell,
        sender_id: Address,
        allocation_ids: HashSet<AllocationId>,
    ) -> anyhow::Result<()> {
        let Ok(args) = self.new_sender_account_args(&sender_id, allocation_ids) else {
            tracing::warn!(
                "Sender {} is not on your [graph_tally.sender_aggregator_endpoints] list. \
                        \
                        This means that you don't recognize this sender and don't want to \
                        provide queries for it.
                        \
                        If you do recognize and want to serve queries for it, \
                        add a new entry to the config [graph_tally.sender_aggregator_endpoints]",
                sender_id
            );
            bail!(
                "No sender_aggregator_endpoints found for sender {}",
                sender_id
            );
        };
        SenderAccount::spawn_linked(
            Some(self.format_sender_account(&sender_id)),
            SenderAccount,
            args,
            supervisor,
        )
        .await?;
        Ok(())
    }

    /// Whether a failed sender's [SenderAccount] should start again: the sender must still be in
    /// escrow, and no [SenderAccount] of that name may be running already.
    fn should_restart(&self, sender_id: &Address) -> bool {
        if !self.sender_ids_v2.contains(sender_id) {
            tracing::info!(%sender_id, "Sender is no longer in escrow, not restarting its SenderAccount");
            return false;
        }
        if ActorRef::<SenderAccountMessage>::where_is(self.format_sender_account(sender_id))
            .is_some()
        {
            tracing::info!(%sender_id, "SenderAccount is already running, not restarting it");
            return false;
        }
        true
    }

    /// Restarts a sender's failed [SenderAccount] now, or with the next restart round when the
    /// last lookup failed, so the senders waiting together cost 1 database lookup per round.
    async fn restart_sender_account(
        &mut self,
        myself: &ActorRef<SenderAccountsManagerMessage>,
        sender_id: Address,
    ) {
        if self.restart_lookup_failed && !self.senders_awaiting_restart.is_empty() {
            tracing::info!(%sender_id, "SenderAccount will restart with the next restart round");
            self.senders_awaiting_restart.insert(sender_id);
            return;
        }
        self.restart_sender_accounts(myself, HashSet::from([sender_id]))
            .await;
    }

    /// Restarts the [SenderAccount]s of `senders` after 1 lookup of pending allocations. When the
    /// lookup fails, the senders wait for the next round, after a wait that doubles up to 60s.
    async fn restart_sender_accounts(
        &mut self,
        myself: &ActorRef<SenderAccountsManagerMessage>,
        senders: HashSet<Address>,
    ) {
        let lookup_timeout = self.config.tap_sender_timeout;
        let error =
            match tokio::time::timeout(lookup_timeout, self.get_pending_sender_allocation_id_v2())
                .await
            {
                Ok(Ok(mut pending_allocations)) => {
                    self.restart_lookup_failed = false;
                    let mut failed_senders = Vec::new();
                    for sender_id in senders {
                        let allocations =
                            pending_allocations.remove(&sender_id).unwrap_or_default();
                        let start = self
                            .create_or_deny_sender(myself.get_cell(), sender_id, allocations)
                            .await;
                        if start == SenderAccountStart::Failed {
                            failed_senders.push(sender_id);
                        }
                    }
                    if failed_senders.is_empty() && self.senders_awaiting_restart.is_empty() {
                        self.failed_restart_rounds = 0;
                    } else {
                        self.schedule_restart_round(myself, failed_senders);
                    }
                    return;
                }
                Ok(Err(error)) => error,
                Err(_) => anyhow!("timed out after {lookup_timeout:?}"),
            };
        self.restart_lookup_failed = true;
        tracing::warn!(
            ?senders,
            error = format!("{error:#}"),
            "Could not load pending allocations to restart SenderAccounts, retrying later"
        );
        self.schedule_restart_round(myself, senders);
    }

    /// Adds `senders` to the next restart round, and schedules that round unless 1 is already
    /// waiting. Each round scheduled after a failed one waits twice as long, up to 60s.
    fn schedule_restart_round(
        &mut self,
        myself: &ActorRef<SenderAccountsManagerMessage>,
        senders: impl IntoIterator<Item = Address>,
    ) {
        let round_already_waiting = !self.senders_awaiting_restart.is_empty();
        self.senders_awaiting_restart.extend(senders);
        if round_already_waiting || self.senders_awaiting_restart.is_empty() {
            return;
        }
        self.failed_restart_rounds = self.failed_restart_rounds.saturating_add(1);
        let retry_in = sender_restart_retry_delay(self.failed_restart_rounds);
        tracing::warn!(
            senders = ?self.senders_awaiting_restart,
            failed_rounds = self.failed_restart_rounds,
            ?retry_in,
            "SenderAccounts will be started again later"
        );
        myself.send_after(retry_in, || {
            SenderAccountsManagerMessage::RetrySenderAccountRestarts
        });
    }

    /// Gathers the Horizon allocations with outstanding receipts or unfinalized RAVs, per sender,
    /// so a [SenderAccount] can be started for each sender to finalize them.
    async fn get_pending_sender_allocation_id_v2(
        &self,
    ) -> anyhow::Result<HashMap<Address, HashSet<AllocationId>>> {
        // First we accumulate all allocations for each sender. This is because we may have more
        // than one signer per sender in DB.
        let mut unfinalized_sender_allocations_map: HashMap<Address, HashSet<AllocationId>> =
            HashMap::new();

        let receipts_signer_collections_in_db = sqlx::query(
            r#"
                WITH grouped AS (
                    SELECT signer_address, collection_id
                    FROM tap_horizon_receipts
                    WHERE data_service = $1 AND service_provider = $2
                    GROUP BY signer_address, collection_id
                )
                SELECT 
                    signer_address,
                    ARRAY_AGG(collection_id) AS collection_ids
                FROM grouped
                GROUP BY signer_address
            "#,
        )
        .bind(self.config.subgraph_service_address.encode_hex())
        .bind(self.config.indexer_address.encode_hex())
        .fetch_all(&self.pgpool)
        .await
        .context("failed to fetch pending V2 receipts from the database")?;

        for row in receipts_signer_collections_in_db {
            let collection_ids: Option<Vec<String>> = row
                .try_get("collection_ids")
                .expect("collection_ids should be present");
            let collection_ids = collection_ids
                .expect("all receipts V2 should have a collection_id")
                .iter()
                .filter_map(|collection_id| {
                    match Self::parse_collection_id_to_allocation_id(collection_id) {
                        Ok(allocation_id) => Some(allocation_id),
                        Err(error) => {
                            tracing::warn!(
                                collection_id = %collection_id,
                                %error,
                                "Skipping invalid collection_id in tap_horizon_receipts"
                            );
                            None
                        }
                    }
                })
                .collect::<HashSet<_>>();
            let signer_address: String = row
                .try_get("signer_address")
                .expect("signer_address should be present");
            let signer_id = Address::from_str(&signer_address)
                .expect("signer_address should be a valid address");
            // Copy the result and drop the Ref before any .await
            let live_lookup = self
                .escrow_accounts_v2
                .borrow()
                .get_sender_for_signer(&signer_id)
                .ok();
            let sender_id = match live_lookup {
                Some(sender) => sender,
                None => {
                    tracing::warn!(
                        signer = %signer_id,
                        "Signer not found in escrow accounts; skipping"
                    );
                    continue;
                }
            };

            // Accumulate allocations for the sender
            unfinalized_sender_allocations_map
                .entry(sender_id)
                .or_default()
                .extend(collection_ids);
        }

        let nonfinal_ravs_sender_allocations_in_db = sqlx::query(
            r#"
                SELECT
                    payer,
                    ARRAY_AGG(DISTINCT collection_id) FILTER (WHERE NOT last) AS allocation_ids
                FROM tap_horizon_ravs
                WHERE data_service = $1 AND service_provider = $2
                GROUP BY payer
            "#,
        )
        // Constrain to our Horizon bucket to avoid conflating RAVs across services/providers
        .bind(self.config.subgraph_service_address.encode_hex())
        .bind(self.config.indexer_address.encode_hex())
        .fetch_all(&self.pgpool)
        .await
        .context("failed to fetch unfinalized V2 RAVs from the database")?;

        for row in nonfinal_ravs_sender_allocations_in_db {
            // Check if allocation_ids is Some before processing,
            // as ARRAY_AGG with FILTER returns NULL instead of an
            // empty array
            let allocation_id_strings: Option<Vec<String>> = row
                .try_get("allocation_ids")
                .expect("allocation_ids should be present");
            if let Some(allocation_id_strings) = allocation_id_strings {
                let allocation_ids = allocation_id_strings
                    .iter()
                    .filter_map(|collection_id| {
                        match Self::parse_collection_id_to_allocation_id(collection_id) {
                            Ok(allocation_id) => Some(allocation_id),
                            Err(error) => {
                                tracing::warn!(
                                    collection_id = %collection_id,
                                    %error,
                                    "Skipping invalid collection_id in tap_horizon_ravs"
                                );
                                None
                            }
                        }
                    })
                    .collect::<HashSet<_>>();

                if !allocation_ids.is_empty() {
                    let payer: String = row.try_get("payer").expect("payer should be present");
                    let sender_id = Address::from_str(&payer)
                        .expect("sender_address should be a valid address");

                    unfinalized_sender_allocations_map
                        .entry(sender_id)
                        .or_default()
                        .extend(allocation_ids);
                }
            } else {
                // Log the case when allocation_ids is NULL
                tracing::warn!(
                    "Found NULL allocation_ids. This may indicate all RAVs are finalized."
                );
            }
        }
        Ok(unfinalized_sender_allocations_map)
    }

    /// Parse collection_id strings that may be 20-byte (legacy migration) or 32-byte (Horizon V2).
    /// TODO: remove the 20-byte fallback once all production DBs are confirmed migrated.
    fn parse_collection_id_to_allocation_id(raw: &str) -> anyhow::Result<AllocationId> {
        let trimmed = raw.trim();
        let hex_str = trimmed.strip_prefix("0x").unwrap_or(trimmed);
        match hex_str.len() {
            64 => {
                let normalized = format!("0x{hex_str}");
                let collection_id = CollectionId::from_str(&normalized)
                    .map_err(|e| anyhow::anyhow!("Invalid 32-byte collection_id '{trimmed}': {e}"))?;
                Ok(AllocationId(collection_id))
            }
            40 => {
                let normalized = format!("0x{hex_str}");
                let address = Address::from_str(&normalized)
                    .map_err(|e| anyhow::anyhow!("Invalid 20-byte allocation_id '{trimmed}': {e}"))?;
                tracing::warn!(
                    collection_id = %trimmed,
                    "Found legacy 20-byte allocation_id in Horizon tables; treating as collection_id"
                );
                Ok(AllocationId(CollectionId::from(address)))
            }
            other => Err(anyhow::anyhow!(
                "Invalid collection_id length '{trimmed}': expected 64 or 40 hex characters, got {other}"
            )),
        }
    }

    /// Helper function to create [SenderAccountArgs]
    ///
    /// Fails if the provided sender_id is not present
    /// in the sender_aggregator_endpoints map
    fn new_sender_account_args(
        &self,
        sender_id: &Address,
        allocation_ids: HashSet<AllocationId>,
    ) -> anyhow::Result<SenderAccountArgs> {
        let escrow_accounts = self.escrow_accounts_v2.clone();

        // Build a normalized allocation watcher for Horizon using the isLegacy field from the subgraph
        // from the Network Subgraph.
        let indexer_allocations = {
            map_watcher(self.indexer_allocations.clone(), move |alloc_map| {
                let total = alloc_map.len();
                let mut legacy_count = 0usize;
                let mut horizon_count = 0usize;
                let mut mismatched = 0usize;
                let set: HashSet<AllocationId> = alloc_map
                    .iter()
                    .filter_map(|(addr, alloc)| {
                        if alloc.is_legacy {
                            legacy_count += 1;
                            mismatched += 1;
                            None
                        } else {
                            horizon_count += 1;
                            Some(AllocationId(CollectionId::from(*addr)))
                        }
                    })
                    .collect();

                tracing::info!(
                    total,
                    legacy = legacy_count,
                    horizon = horizon_count,
                    mismatched,
                    normalized = set.len(),
                    "Normalized indexer allocations using isLegacy field"
                );
                set
            })
        };

        Ok(SenderAccountArgs {
            config: self.config,
            pgpool: self.pgpool.clone(),
            sender_id: *sender_id,
            escrow_accounts,
            escrow_accounts_strict: self.escrow_accounts_v2_strict.clone(),
            indexer_allocations,
            network_subgraph: self.network_subgraph,
            domain_separator_v2: self.domain_separator_v2.clone(),
            sender_aggregator_endpoint: self
                .sender_aggregator_endpoints
                .get(sender_id)
                .ok_or(anyhow!(
                    "No sender_aggregator_endpoints found for sender {}",
                    sender_id
                ))?
                .clone(),
            allocation_ids,
            prefix: self.prefix.clone(),
            retry_interval: RETRY_INTERVAL,
        })
    }
}

/// Wait before the next restart round after `failed_rounds` failed in a row: 1s, doubling up to 60s.
fn sender_restart_retry_delay(failed_rounds: u32) -> Duration {
    let doublings = failed_rounds.saturating_sub(1);
    SENDER_RESTART_FIRST_RETRY_DELAY
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(SENDER_RESTART_MAX_RETRY_DELAY)
}

/// Continuously listens for new receipt notifications from Postgres and forwards them to the
/// corresponding SenderAccount.
#[bon::builder]
async fn new_receipts_watcher(
    actor_cell: ActorCell,
    mut pglistener: PgListener,
    escrow_accounts_rx: Receiver<EscrowAccounts>,
    prefix: Option<String>,
) {
    if let Err(error) = pglistener.listen("tap_horizon_receipt_notification").await {
        tracing::error!(
            %error,
            "Could not subscribe to Postgres Notify events on the channel \
            'tap_horizon_receipt_notification', stopping the manager"
        );
        kill_manager(&actor_cell).await;
        return;
    }

    tracing::info!(
        "New receipts watcher started and listening for Horizon notifications, prefix: {:?}",
        prefix
    );

    loop {
        tracing::debug!("Waiting for notification from pglistener...");

        let Ok(pg_notification) = recv_notification(&mut pglistener, RECONNECT_DELAY).await else {
            tracing::error!(
                "should be able to receive Postgres Notify events on the channel \
                'scalar_tap_receipt_notification'/'tap_horizon_receipt_notification'"
            );
            break;
        };

        tracing::info!(
            channel = pg_notification.channel(),
            payload = pg_notification.payload(),
            "Received notification from database"
        );
        let new_receipt_notification =
            match serde_json::from_str::<NewReceiptNotification>(pg_notification.payload()) {
                Ok(v2_notif) => v2_notif,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        payload = pg_notification.payload(),
                        "Failed to deserialize V2 notification payload",
                    );
                    break;
                }
            };
        match handle_notification(
            new_receipt_notification,
            escrow_accounts_rx.clone(),
            prefix.as_deref(),
        )
        .await
        {
            Ok(()) => {
                tracing::debug!(
                    event = "notification_handled",
                    "Successfully handled notification"
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "Error handling notification");
            }
        }
    }
    kill_manager(&actor_cell).await;
}

/// Kills the manager when the receipts watcher stops, so the agent exits with an error and its
/// supervisor restarts it.
async fn kill_manager(manager: &ActorCell) {
    match manager.kill_and_wait(None).await {
        Ok(()) => tracing::error!("Manager killed"),
        Err(error) => tracing::error!(%error, "Failed to kill the manager"),
    }
}

/// Handles a new detected [NewReceiptNotification] and routes to proper
/// reference of [super::sender_allocation::SenderAllocation]
///
/// If the allocation doesn't exist yet, we trust that the whoever has
/// access to the database already verified that the allocation really
/// exists and we ask for the sender to create a new allocation.
///
/// After a request to create allocation, we don't need to do anything
/// since the startup script is going to recalculate the receipt in the
/// database
#[tracing::instrument(
    skip_all,
    fields(
        sender_address = %new_receipt_notification.signer_address(),
    )
)]
async fn handle_notification(
    new_receipt_notification: NewReceiptNotification,
    escrow_accounts_rx: Receiver<EscrowAccounts>,
    prefix: Option<&str>,
) -> anyhow::Result<()> {
    tracing::trace!(
        notification = ?new_receipt_notification,
        "New receipt notification detected!"
    );
    let signer = new_receipt_notification.signer_address();
    tracing::debug!(
        sender_type_str = "V2",
        signer = ?signer,
        "Looking up sender for signer in escrow accounts",
    );

    // Copy the result and drop the Ref before any .await
    let live_lookup = escrow_accounts_rx
        .borrow()
        .get_sender_for_signer(&signer)
        .ok();
    let sender_address = match live_lookup {
        Some(sender) => sender,
        None => {
            tracing::error!(
                signer = ?signer,
                "No sender found for signer in escrow accounts",
            );
            bail!("No sender found for signer {} in escrow accounts", signer);
        }
    };

    let allocation_id = new_receipt_notification.allocation_id().with_context(|| {
        format!(
            "Failed to parse collection_id from receipt notification (id={}, signer={})",
            new_receipt_notification.id(),
            new_receipt_notification.signer_address()
        )
    })?;
    let allocation_str = allocation_id.to_hex();
    tracing::info!(
        sender_address = %sender_address,
        collection_id = %allocation_id,
        sender_type = "V2",
        receipt_value = %new_receipt_notification.value(),
        "Processing receipt notification",
    );

    // For actor lookup, use the address format that matches how actors are created
    // "0x...."
    let allocation_for_actor_name = allocation_id.address().to_string();

    let actor_name = format!(
        "{}{sender_address}:{allocation_for_actor_name}",
        prefix
            .as_ref()
            .map_or(String::default(), |prefix| format!("{prefix}:"))
    );

    // this logs must match regarding allocation type with
    // logs in   sender_account.rs:1174
    // otherwise there is a mistmatch!!!!
    tracing::debug!(
        actor_name,
        allocation_id = %allocation_id,
        variant = "Horizon",
        "Looking for SenderAllocation actor",
    );

    let Some(sender_allocation) = ActorRef::<SenderAllocationMessage>::where_is(actor_name) else {
        tracing::warn!(
            sender_address=%sender_address,
            allocation_id=%allocation_id,
            "No sender_allocation found for sender_address and allocation_id to process new \
                receipt notification. Starting a new sender_allocation.",
        );

        let sender_account_name = format!(
            "{}{}{sender_address}",
            prefix
                .as_ref()
                .map_or(String::default(), |prefix| format!("{prefix}:")),
            "horizon:",
        );
        tracing::debug!(
            sender_account_name,
            allocation_id = %allocation_id,
            "Looking for SenderAccount",
        );

        let Some(sender_account) = ActorRef::<SenderAccountMessage>::where_is(sender_account_name)
        else {
            bail!(
                "No sender_account was found for address: {}.",
                sender_address
            );
        };
        sender_account
            .cast(SenderAccountMessage::NewAllocationId(allocation_id))
            .map_err(|e| {
                anyhow!(
                    "Error while sendeing new allocation id message to sender_account: {:?}",
                    e
                )
            })?;
        return Ok(());
    };
    sender_allocation
        .cast(SenderAllocationMessage::NewReceipt(
            new_receipt_notification,
        ))
        .map_err(|e| {
            anyhow::anyhow!(
                "Error while forwarding new receipt notification to sender_allocation: {:?}",
                e
            )
        })?;
    RECEIPTS_CREATED
        .with_label_values(&[&sender_address.to_string(), &allocation_str])
        .inc();
    Ok(())
}

/// Force initialization of all LazyLock metrics in this module.
///
/// This ensures metrics are registered with Prometheus at startup,
/// even if no receipts have been processed yet.
pub fn init_metrics() {
    // Dereference each LazyLock to force initialization
    let _ = &*RECEIPTS_CREATED;
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        io::{Read, Write},
        time::Duration,
    };

    use indexer_monitor::{DeploymentDetails, EscrowAccounts, SubgraphClient};
    use ractor::{Actor, ActorCell, ActorProcessingErr, ActorRef, ActorStatus, SupervisionEvent};
    use reqwest::Url;
    use ruint::aliases::U256;
    use sqlx::{
        postgres::{PgListener, PgPoolOptions},
        PgPool, Row,
    };
    use test_assets::{
        assert_while_retry, flush_messages, TAP_SENDER as SENDER, TAP_SIGNER as SIGNER,
    };
    use thegraph_core::{
        alloy::{hex::ToHexExt, primitives::Address},
        CollectionId,
    };
    use tokio::sync::{
        mpsc::{self, error::TryRecvError},
        watch,
    };

    use super::{
        new_receipts_watcher, sender_restart_retry_delay, NewReceiptNotification,
        SenderAccountStart, SenderAccountsManager, SenderAccountsManagerArgs,
        SenderAccountsManagerMessage, State,
    };
    use crate::{
        agent::{
            sender_account::{SenderAccount, SenderAccountConfig, SenderAccountMessage},
            sender_accounts_manager::handle_notification,
        },
        test::{
            actors::{DummyActor, MockSenderAccount, MockSenderAllocation, TestableActor},
            create_rav_v2, create_received_receipt_v2, create_sender_accounts_manager,
            generate_random_prefix, get_grpc_url, get_sender_account_config, store_rav_v2,
            store_receipt, unreachable_pgpool, ALLOCATION_ID_0, ALLOCATION_ID_1, INDEXER, SENDER_2,
            TAP_EIP712_DOMAIN_SEPARATOR_V2,
        },
    };
    const DUMMY_URL: &str = "http://localhost:1234";

    async fn get_subgraph_client() -> &'static SubgraphClient {
        Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(DUMMY_URL).unwrap(),
            )
            .await,
        ))
    }

    struct TestState {
        prefix: String,
        state: State,
        _test_db: test_assets::TestDatabase,
    }

    async fn setup_state() -> TestState {
        let test_db = test_assets::setup_shared_test_db().await;
        let (prefix, state) = create_state(test_db.pool.clone()).await;
        TestState {
            prefix,
            state,
            _test_db: test_db,
        }
    }
    async fn setup_supervisor() -> ActorRef<()> {
        DummyActor::spawn().await
    }

    #[tokio::test]
    async fn test_create_sender_accounts_manager() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let (_, _, (actor, join_handle)) =
            create_sender_accounts_manager().pgpool(pgpool).call().await;
        actor.stop_and_wait(None, None).await.unwrap();
        join_handle.await.unwrap();
    }

    async fn create_state(pgpool: PgPool) -> (String, State) {
        let config = get_sender_account_config();
        let senders_to_signers = vec![(SENDER.1, vec![SIGNER.1])].into_iter().collect();
        let escrow_accounts = EscrowAccounts::new(HashMap::new(), senders_to_signers);

        let prefix = generate_random_prefix();
        (
            prefix.clone(),
            State {
                config,
                domain_separator_v2: TAP_EIP712_DOMAIN_SEPARATOR_V2.clone(),
                sender_ids_v2: HashSet::new(),
                new_receipts_watcher_handle_v2: None,
                pgpool,
                indexer_allocations: watch::channel(HashMap::new()).1,
                escrow_accounts_v2: watch::channel(escrow_accounts.clone()).1,
                escrow_accounts_v2_strict: watch::channel(escrow_accounts).1,
                network_subgraph: get_subgraph_client().await,
                sender_aggregator_endpoints: HashMap::from([
                    (SENDER.1, Url::parse(&get_grpc_url().await).unwrap()),
                    (SENDER_2.1, Url::parse(&get_grpc_url().await).unwrap()),
                ]),
                prefix: Some(prefix),
                senders_awaiting_restart: HashSet::new(),
                failed_restart_rounds: 0,
                restart_lookup_failed: false,
            },
        )
    }

    #[tokio::test]
    async fn test_pending_sender_allocations() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let (_, state) = create_state(pgpool.clone()).await;
        // add receipts to the database
        for i in 1..=10 {
            let receipt = create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, i, i, i.into());
            let signed = receipt.signed_receipt().0.clone();
            store_receipt(&pgpool, &signed).await.unwrap();
        }
        // add non-final ravs
        let signed_rav = create_rav_v2(
            *CollectionId::from(ALLOCATION_ID_1),
            SIGNER.0.clone(),
            4,
            10,
        );
        store_rav_v2(&pgpool, signed_rav, SENDER.1).await.unwrap();

        let pending_allocation_id = state.get_pending_sender_allocation_id_v2().await.unwrap();

        // check if pending allocations are correct
        assert_eq!(pending_allocation_id.len(), 1);
        assert!(pending_allocation_id.contains_key(&SENDER.1));
        assert_eq!(pending_allocation_id.get(&SENDER.1).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_update_sender_account() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let (prefix, mut notify, (actor, join_handle)) =
            create_sender_accounts_manager().pgpool(pgpool).call().await;

        actor
            .cast(SenderAccountsManagerMessage::UpdateSenderAccountsV2(
                vec![SENDER.1].into_iter().collect(),
            ))
            .unwrap();

        flush_messages(&mut notify).await;

        assert_while_retry! {
            ActorRef::<SenderAccountMessage>::where_is(format!(
                "{}:horizon:{}",
                prefix.clone(),
                SENDER.1
            )).is_none()
        };

        // verify if create sender account
        let sender_ref = ActorRef::<SenderAccountMessage>::where_is(format!(
            "{}:horizon:{}",
            prefix.clone(),
            SENDER.1
        ))
        .unwrap();

        actor
            .cast(SenderAccountsManagerMessage::UpdateSenderAccountsV2(
                HashSet::new(),
            ))
            .unwrap();

        flush_messages(&mut notify).await;

        sender_ref.wait(None).await.unwrap();
        // verify if it gets removed
        let actor_ref =
            ActorRef::<SenderAccountMessage>::where_is(format!("{}:horizon:{}", prefix, SENDER.1));
        assert!(actor_ref.is_none());

        // safely stop the manager
        actor.stop_and_wait(None, None).await.unwrap();
        join_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_create_sender_account() {
        let state = setup_state().await;
        let supervisor = setup_supervisor().await;
        // we wait to check if the sender is created
        state
            .state
            .create_sender_account(supervisor.get_cell(), SENDER_2.1, HashSet::new())
            .await
            .unwrap();

        let actor_ref = ActorRef::<SenderAccountMessage>::where_is(format!(
            "{}:horizon:{}",
            state.prefix, SENDER_2.1
        ));
        assert!(actor_ref.is_some());
    }

    #[tokio::test]
    async fn test_deny_sender_account_on_failure() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let supervisor = DummyActor::spawn().await;
        let (_prefix, state) = create_state(pgpool.clone()).await;
        let start = state
            .create_or_deny_sender(supervisor.get_cell(), INDEXER.1, HashSet::new())
            .await;
        assert_eq!(start, SenderAccountStart::UnknownSender);

        let denied = sqlx::query(
            r#"
                SELECT EXISTS (
                    SELECT 1
                    FROM tap_horizon_denylist
                    WHERE sender_address = $1
                ) as denied
            "#,
        )
        .bind(INDEXER.1.encode_hex())
        .fetch_one(&pgpool)
        .await
        .unwrap()
        .try_get::<Option<bool>, _>("denied")
        .expect("Deny status cannot be null")
        .expect("Deny status cannot be null");

        assert!(denied, "Sender was not denied after failing.");
    }

    #[tokio::test]
    async fn test_receive_notifications() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let prefix = generate_random_prefix();
        // create dummy allocation

        let (mock_sender_allocation, mut receipts) = MockSenderAllocation::new_with_receipts();
        let (tx, mut notify) = mpsc::channel(10);
        let actor = TestableActor::new(mock_sender_allocation, tx);
        let _ = Actor::spawn(
            Some(format!(
                "{}:{}:{}",
                prefix.clone(),
                SENDER.1,
                ALLOCATION_ID_0
            )),
            actor,
            (),
        )
        .await
        .unwrap();

        let mut pglistener = PgListener::connect_with(&pgpool.clone()).await.unwrap();
        pglistener
            .listen("tap_horizon_receipt_notification")
            .await
            .expect(
                "should be able to subscribe to Postgres Notify events on the channel \
            'tap_horizon_receipt_notification'",
            );

        let escrow_accounts_rx = watch::channel(EscrowAccounts::new(
            HashMap::from([(SENDER.1, U256::from(1000))]),
            HashMap::from([(SENDER.1, vec![SIGNER.1])]),
        ))
        .1;
        let dummy_actor = DummyActor::spawn().await;

        // Start the new_receipts_watcher task that will consume from the `pglistener`
        let new_receipts_watcher_handle = tokio::spawn(
            new_receipts_watcher()
                .actor_cell(dummy_actor.get_cell())
                .pglistener(pglistener)
                .escrow_accounts_rx(escrow_accounts_rx)
                .prefix(prefix.clone())
                .call(),
        );

        let receipts_count = 10;
        // add receipts to the database
        for i in 1..=receipts_count {
            let receipt = create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, i, i, i.into());
            let signed = receipt.signed_receipt().0.clone();
            store_receipt(&pgpool, &signed).await.unwrap();
        }
        flush_messages(&mut notify).await;

        // check if receipt notification was sent to the allocation
        for i in 1..=receipts_count {
            let receipt = receipts.recv().await.unwrap();

            assert_eq!(i, receipt.id());
        }
        assert_eq!(receipts.try_recv().unwrap_err(), TryRecvError::Empty);

        new_receipts_watcher_handle.abort();
    }

    #[tokio::test]
    async fn test_manager_killed_in_database_connection() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;
        let mut pglistener = PgListener::connect_with(&pgpool).await.unwrap();
        pglistener
            .listen("tap_horizon_receipt_notification")
            .await
            .expect(
                "should be able to subscribe to Postgres Notify events on the channel \
                'tap_horizon_receipt_notification'",
            );

        let escrow_accounts_rx = watch::channel(EscrowAccounts::default()).1;
        let dummy_actor = DummyActor::spawn().await;

        // Start the new_receipts_watcher task that will consume from the `pglistener`
        let new_receipts_watcher_handle = tokio::spawn(
            new_receipts_watcher()
                .actor_cell(dummy_actor.get_cell())
                .pglistener(pglistener)
                .escrow_accounts_rx(escrow_accounts_rx)
                .call(),
        );
        pgpool.close().await;
        new_receipts_watcher_handle.await.unwrap();

        assert_eq!(dummy_actor.get_status(), ActorStatus::Stopped)
    }

    #[tokio::test]
    async fn test_create_allocation_id() {
        let test_db = test_assets::setup_shared_test_db().await;
        let _pgpool = test_db.pool;
        let senders_to_signers = vec![(SENDER.1, vec![SIGNER.1])].into_iter().collect();
        let escrow_accounts = EscrowAccounts::new(HashMap::new(), senders_to_signers);
        let escrow_accounts = watch::channel(escrow_accounts).1;

        let prefix = generate_random_prefix();

        let (last_message_emitted, mut rx) = mpsc::channel(64);

        let (sender_account, join_handle) = MockSenderAccount::spawn(
            Some(format!("{}:horizon:{}", prefix.clone(), SENDER.1,)),
            MockSenderAccount {
                last_message_emitted,
            },
            (),
        )
        .await
        .unwrap();

        let collection_id = CollectionId::from(ALLOCATION_ID_0).encode_hex();
        let new_receipt_notification = NewReceiptNotification {
            id: 1,
            collection_id,
            signer_address: SIGNER.1,
            timestamp_ns: 1,
            value: 1,
        };

        handle_notification(new_receipt_notification, escrow_accounts, Some(&prefix))
            .await
            .unwrap();

        let new_alloc_msg = rx.recv().await.unwrap();
        insta::assert_debug_snapshot!(new_alloc_msg);
        sender_account.stop_and_wait(None, None).await.unwrap();
        join_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_pending_allocations_missing_signer_does_not_panic() {
        let test_db = test_assets::setup_shared_test_db().await;
        let pgpool = test_db.pool;

        // Create state where SIGNER.1 is NOT in escrow accounts
        let other_signer = Address::new([0xAA; 20]);
        let senders_to_signers = vec![(SENDER.1, vec![other_signer])].into_iter().collect();
        let escrow_accounts = EscrowAccounts::new(HashMap::new(), senders_to_signers);

        let prefix = generate_random_prefix();
        let state = State {
            config: get_sender_account_config(),
            domain_separator_v2: TAP_EIP712_DOMAIN_SEPARATOR_V2.clone(),
            sender_ids_v2: HashSet::new(),
            new_receipts_watcher_handle_v2: None,
            pgpool: pgpool.clone(),
            indexer_allocations: watch::channel(HashMap::new()).1,
            escrow_accounts_v2: watch::channel(escrow_accounts.clone()).1,
            escrow_accounts_v2_strict: watch::channel(escrow_accounts).1,
            network_subgraph: get_subgraph_client().await,
            sender_aggregator_endpoints: HashMap::from([
                (SENDER.1, Url::parse(&get_grpc_url().await).unwrap()),
                (SENDER_2.1, Url::parse(&get_grpc_url().await).unwrap()),
            ]),
            prefix: Some(prefix),
            senders_awaiting_restart: HashSet::new(),
            failed_restart_rounds: 0,
            restart_lookup_failed: false,
        };

        // Store a receipt signed by SIGNER.1 (which is NOT in escrow accounts)
        let receipt =
            create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, 1u64, 1u64, 1u64.into());
        store_receipt(&pgpool, &receipt.signed_receipt().0.clone())
            .await
            .unwrap();

        // Should NOT panic -- signer can't be resolved, so result should be empty
        let result = state.get_pending_sender_allocation_id_v2().await.unwrap();
        assert!(
            result.is_empty(),
            "Expected empty result when signer is not in escrow accounts"
        );
    }
    /// A pool whose only connection completes the Postgres handshake, then answers every query
    /// with an error while staying open, as a database that refuses LISTEN would.
    fn pgpool_that_refuses_queries() -> PgPool {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut length = [0; 4];
            socket.read_exact(&mut length).unwrap();
            let mut startup_message = vec![0; u32::from_be_bytes(length) as usize - 4];
            socket.read_exact(&mut startup_message).unwrap();
            // AuthenticationOk, then ReadyForQuery.
            socket
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .unwrap();

            let error_fields = b"SERROR\0VERROR\0C42501\0Mpermission denied\0\0";
            let mut error_then_ready = vec![b'E'];
            error_then_ready.extend_from_slice(&(error_fields.len() as u32 + 4).to_be_bytes());
            error_then_ready.extend_from_slice(error_fields);
            error_then_ready.extend_from_slice(b"Z\0\0\0\x05I");
            let mut header = [0; 5];
            while socket.read_exact(&mut header).is_ok() {
                let length = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
                let mut body = vec![0; length - 4];
                if socket.read_exact(&mut body).is_err() {
                    break;
                }
                if header[0] == b'Q' && socket.write_all(&error_then_ready).is_err() {
                    break;
                }
            }
        });
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_millis(500))
            .connect_lazy(&format!(
                "postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"
            ))
            .unwrap()
    }

    /// Stands in for the manager's own actor when a test calls its handlers directly, and passes
    /// on every message the handlers send it.
    struct ManagerStandIn {
        messages: mpsc::Sender<SenderAccountsManagerMessage>,
    }

    #[async_trait::async_trait]
    impl Actor for ManagerStandIn {
        type Msg = SenderAccountsManagerMessage;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            _: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            message: Self::Msg,
            _: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            self.messages.send(message).await?;
            Ok(())
        }
    }

    async fn spawn_manager_stand_in() -> (
        ActorRef<SenderAccountsManagerMessage>,
        mpsc::Receiver<SenderAccountsManagerMessage>,
    ) {
        let (messages, received) = mpsc::channel(10);
        let (manager, _) = Actor::spawn(None, ManagerStandIn { messages }, ())
            .await
            .unwrap();
        (manager, received)
    }

    /// A stopped actor named like the sender's SenderAccount, standing in for one that failed.
    async fn failed_sender_account(prefix: &str, sender_id: Address) -> ActorCell {
        let (failed_sender, _) = Actor::spawn(
            Some(format!("{prefix}:horizon:{sender_id}")),
            DummyActor,
            (),
        )
        .await
        .unwrap();
        failed_sender.stop_and_wait(None, None).await.unwrap();
        failed_sender.get_cell()
    }

    /// Reports that the sender's SenderAccount failed, as ractor does to the manager.
    async fn report_failed_sender_account(
        manager: ActorRef<SenderAccountsManagerMessage>,
        state: &mut State,
        prefix: &str,
        sender_id: Address,
    ) -> Result<(), ActorProcessingErr> {
        let failed_sender = failed_sender_account(prefix, sender_id).await;
        SenderAccountsManager
            .handle_supervisor_evt(
                manager,
                SupervisionEvent::ActorFailed(failed_sender, "sender failed".into()),
                state,
            )
            .await
    }

    #[tokio::test]
    async fn test_sender_restart_is_retried_when_database_is_unreachable() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;

        let result = report_failed_sender_account(manager, &mut state, &prefix, SENDER.1).await;

        assert!(
            result.is_ok(),
            "A failed database lookup during a sender restart should not stop the manager"
        );
        let message = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .expect("The manager should schedule another restart attempt")
            .unwrap();
        assert!(
            matches!(
                message,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts
            ),
            "Unexpected message: {message:?}"
        );
        assert_eq!(state.senders_awaiting_restart, HashSet::from([SENDER.1]));
    }

    #[tokio::test]
    async fn test_sender_restart_is_retried_when_database_lookup_times_out() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.config = Box::leak(Box::new(SenderAccountConfig {
            tap_sender_timeout: Duration::from_millis(100),
            ..state.config.clone()
        }));
        state.sender_ids_v2.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;

        let result = report_failed_sender_account(manager, &mut state, &prefix, SENDER.1).await;

        assert!(result.is_ok());
        let message = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .expect("The manager should schedule another restart attempt after a timeout")
            .unwrap();
        assert!(
            matches!(
                message,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts
            ),
            "Unexpected message: {message:?}"
        );
        assert_eq!(state.senders_awaiting_restart, HashSet::from([SENDER.1]));
    }

    #[tokio::test]
    async fn test_sender_restart_retry_restarts_the_sender_once_database_is_back() {
        let test_db = test_assets::setup_shared_test_db().await;
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;
        report_failed_sender_account(manager.clone(), &mut state, &prefix, SENDER.1)
            .await
            .unwrap();
        let retry = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .expect("The manager should schedule another restart attempt")
            .unwrap();

        state.pgpool = test_db.pool.clone();
        SenderAccountsManager
            .handle(manager, retry, &mut state)
            .await
            .unwrap();

        let sender_account =
            ActorRef::<SenderAccountMessage>::where_is(format!("{prefix}:horizon:{}", SENDER.1));
        assert!(
            sender_account.is_some(),
            "The retry should restart the sender's SenderAccount"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_sender_restarts_share_one_retry() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.extend([SENDER.1, SENDER_2.1]);
        let (manager, mut received) = spawn_manager_stand_in().await;

        report_failed_sender_account(manager.clone(), &mut state, &prefix, SENDER.1)
            .await
            .unwrap();
        report_failed_sender_account(manager, &mut state, &prefix, SENDER_2.1)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(120), received.recv())
            .await
            .expect("The manager should schedule a retry")
            .unwrap();
        let second_retry = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(
            second_retry.is_err(),
            "Both failed senders should wait for the same retry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_sender_restart_retry_runs_one_lookup_for_all_waiting_senders() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.extend([SENDER.1, SENDER_2.1]);
        state
            .senders_awaiting_restart
            .extend([SENDER.1, SENDER_2.1]);
        let (manager, mut received) = spawn_manager_stand_in().await;
        let start = tokio::time::Instant::now();

        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts,
                &mut state,
            )
            .await
            .unwrap();

        // Each lookup on this pool waits out its 500ms acquire timeout, so 2 lookups take 1s.
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "The retry should load pending allocations once for both senders, took {:?}",
            start.elapsed()
        );
        assert_eq!(
            state.senders_awaiting_restart,
            HashSet::from([SENDER.1, SENDER_2.1])
        );
        assert_eq!(state.failed_restart_rounds, 1);
        tokio::time::timeout(Duration::from_secs(120), received.recv())
            .await
            .expect("The manager should schedule the next retry")
            .unwrap();
        let second_retry = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(second_retry.is_err(), "Only 1 retry should be scheduled");
    }

    #[tokio::test]
    async fn test_sender_that_fails_to_start_is_retried() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        let (manager, mut received) = spawn_manager_stand_in().await;

        // The new SenderAccount cannot read the denylist without a database, so it fails to start.
        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::UpdateSenderAccountsV2(HashSet::from([SENDER.1])),
                &mut state,
            )
            .await
            .unwrap();

        let message = tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await
            .expect("The manager should retry a sender whose SenderAccount failed to start")
            .unwrap();
        assert!(
            matches!(
                message,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts
            ),
            "Unexpected message: {message:?}"
        );
    }

    #[tokio::test]
    async fn test_sender_that_cannot_be_denied_is_retried() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        let (manager, mut received) = spawn_manager_stand_in().await;

        // INDEXER has no aggregator endpoint, and without a database the manager cannot deny it.
        let result = SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::UpdateSenderAccountsV2(HashSet::from([INDEXER.1])),
                &mut state,
            )
            .await;

        assert!(
            result.is_ok(),
            "A sender that cannot be denied should wait for a restart round, got {result:?}"
        );
        assert_eq!(state.senders_awaiting_restart, HashSet::from([INDEXER.1]));
        let message = tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await
            .expect("The manager should schedule a restart round")
            .unwrap();
        assert!(
            matches!(
                message,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts
            ),
            "Unexpected message: {message:?}"
        );
    }

    #[tokio::test]
    async fn test_unknown_sender_is_not_retried() {
        let test_db = test_assets::setup_shared_test_db().await;
        let (_, mut state) = create_state(test_db.pool.clone()).await;
        let (manager, mut received) = spawn_manager_stand_in().await;

        // INDEXER has no aggregator endpoint, so the manager denies it and leaves it alone.
        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::UpdateSenderAccountsV2(HashSet::from([INDEXER.1])),
                &mut state,
            )
            .await
            .unwrap();

        // A restart round would be scheduled 1s out.
        let next_message = tokio::time::timeout(Duration::from_secs(3), received.recv()).await;
        assert!(
            next_message.is_err(),
            "A sender without an aggregator endpoint should not be retried"
        );
        assert!(state.senders_awaiting_restart.is_empty());
    }

    #[tokio::test]
    async fn test_restart_rounds_back_off_while_a_sender_fails_to_start() {
        let test_db = test_assets::setup_shared_test_db().await;
        let (_, mut state) = create_state(test_db.pool.clone()).await;
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        state.sender_aggregator_endpoints.insert(
            SENDER.1,
            Url::parse(&format!("http://127.0.0.1:{closed_port}")).unwrap(),
        );
        state.sender_ids_v2.insert(SENDER.1);
        state.senders_awaiting_restart.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;

        // The SenderAccount cannot reach its aggregator, so each round fails to start it.
        for expected_failed_rounds in 1..=2 {
            SenderAccountsManager
                .handle(
                    manager.clone(),
                    SenderAccountsManagerMessage::RetrySenderAccountRestarts,
                    &mut state,
                )
                .await
                .unwrap();

            assert_eq!(state.failed_restart_rounds, expected_failed_rounds);
            assert_eq!(state.senders_awaiting_restart, HashSet::from([SENDER.1]));
            tokio::time::timeout(Duration::from_secs(10), received.recv())
                .await
                .expect("The manager should schedule the next restart round")
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_sender_restart_skips_a_sender_that_was_removed() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        let (manager, mut received) = spawn_manager_stand_in().await;

        report_failed_sender_account(manager, &mut state, &prefix, SENDER.1)
            .await
            .unwrap();

        let next_message = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(
            next_message.is_err(),
            "A sender that is no longer in escrow should not be restarted"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_sender_restart_skips_a_sender_that_is_already_running() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;
        let failed_sender = failed_sender_account(&prefix, SENDER.1).await;
        let (last_message_emitted, _) = mpsc::channel(1);
        let _running_sender = MockSenderAccount::spawn(
            Some(format!("{prefix}:horizon:{}", SENDER.1)),
            MockSenderAccount {
                last_message_emitted,
            },
            (),
        )
        .await
        .unwrap();

        SenderAccountsManager
            .handle_supervisor_evt(
                manager,
                SupervisionEvent::ActorFailed(failed_sender, "sender failed".into()),
                &mut state,
            )
            .await
            .unwrap();

        let next_message = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(
            next_message.is_err(),
            "A sender whose SenderAccount is already running should not be started twice"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_sender_restart_retry_skips_a_sender_that_was_removed() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        state.senders_awaiting_restart.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;

        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts,
                &mut state,
            )
            .await
            .unwrap();

        let next_message = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(
            next_message.is_err(),
            "A sender that is no longer in escrow should not be restarted"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_sender_restart_retry_skips_a_sender_that_is_already_running() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.insert(SENDER.1);
        let (manager, mut received) = spawn_manager_stand_in().await;
        let (last_message_emitted, _) = mpsc::channel(1);
        let _running_sender = MockSenderAccount::spawn(
            Some(format!("{prefix}:horizon:{}", SENDER.1)),
            MockSenderAccount {
                last_message_emitted,
            },
            (),
        )
        .await
        .unwrap();
        state.senders_awaiting_restart.insert(SENDER.1);

        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts,
                &mut state,
            )
            .await
            .unwrap();

        let next_message = tokio::time::timeout(Duration::from_secs(120), received.recv()).await;
        assert!(
            next_message.is_err(),
            "A sender whose SenderAccount is running again should not be restarted twice"
        );
    }

    #[test]
    fn test_sender_restart_retry_delay_doubles_up_to_a_minute() {
        let delays_in_secs: Vec<u64> = (1..=8)
            .map(|attempt| sender_restart_retry_delay(attempt).as_secs())
            .collect();

        assert_eq!(delays_in_secs, vec![1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(
            sender_restart_retry_delay(u32::MAX),
            Duration::from_secs(60)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_manager_startup_gives_up_with_error_when_database_is_unreachable() {
        let senders_to_signers = vec![(SENDER.1, vec![SIGNER.1])].into_iter().collect();
        let escrow_accounts = EscrowAccounts::new(HashMap::new(), senders_to_signers);
        let args = SenderAccountsManagerArgs {
            config: get_sender_account_config(),
            domain_separator_v2: TAP_EIP712_DOMAIN_SEPARATOR_V2.clone(),
            pgpool: unreachable_pgpool(),
            indexer_allocations: watch::channel(HashMap::new()).1,
            escrow_accounts_v2: watch::channel(escrow_accounts.clone()).1,
            escrow_accounts_v2_strict: watch::channel(escrow_accounts).1,
            network_subgraph: get_subgraph_client().await,
            sender_aggregator_endpoints: HashMap::new(),
            prefix: Some(generate_random_prefix()),
        };

        let Err(error) = Actor::spawn(None, SenderAccountsManager, args).await else {
            panic!("The manager should not start without a database");
        };

        let message = format!("{error:#}");
        assert!(
            message.contains("after 5 attempts"),
            "Startup should retry and then fail with an error, got: {message}"
        );
    }

    #[tokio::test]
    async fn test_pending_sender_allocations_returns_error_when_database_is_unreachable() {
        let (_, state) = create_state(unreachable_pgpool()).await;

        let result = state.get_pending_sender_allocation_id_v2().await;

        assert!(
            result.is_err(),
            "The lookup should return an error when the database cannot be reached"
        );
    }

    #[tokio::test]
    async fn test_receipts_watcher_stops_the_manager_when_listen_fails() {
        let pgpool = pgpool_that_refuses_queries();
        let pglistener = PgListener::connect_with(&pgpool).await.unwrap();
        let manager = DummyActor::spawn().await;

        let watcher = tokio::spawn(
            new_receipts_watcher()
                .actor_cell(manager.get_cell())
                .pglistener(pglistener)
                .escrow_accounts_rx(watch::channel(EscrowAccounts::default()).1)
                .call(),
        );
        let watcher_result = tokio::time::timeout(Duration::from_secs(10), watcher)
            .await
            .expect("The receipts watcher should stop when it cannot subscribe to notifications");

        assert_eq!(
            manager.get_status(),
            ActorStatus::Stopped,
            "The manager should stop when the receipts watcher cannot subscribe to notifications"
        );
        assert!(
            watcher_result.is_ok(),
            "The receipts watcher should not panic when it cannot subscribe to notifications"
        );
    }
    #[tokio::test]
    async fn test_deny_sender_returns_error_when_database_is_unreachable() {
        let result = SenderAccount::deny_sender(&unreachable_pgpool(), SENDER.1).await;

        assert!(
            result.is_err(),
            "Denying a sender should return an error when the database cannot be reached"
        );
    }
    #[tokio::test]
    async fn test_sender_account_that_fails_to_start_leaves_no_tasks_running() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        let (allocations_tx, allocations_rx) = watch::channel(HashMap::new());
        state.indexer_allocations = allocations_rx;
        let (_escrow_tx, escrow_rx) = watch::channel(state.escrow_accounts_v2.borrow().clone());
        state.escrow_accounts_v2 = escrow_rx;
        let supervisor = DummyActor::spawn().await;
        // Let the test aggregator servers start their own tasks before counting.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let runtime = tokio::runtime::Handle::current();
        let tasks_before = runtime.metrics().num_alive_tasks();

        // The SenderAccount cannot read the denylist without a database, so it fails to start.
        state
            .create_sender_account(supervisor.get_cell(), SENDER.1, HashSet::new())
            .await
            .unwrap_err();
        // The sender's own allocations watcher stops at an update once nothing reads it, and the
        // network subgraph sends 1 every poll.
        let tasks_stopped = tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.metrics().num_alive_tasks() > tasks_before {
                allocations_tx.send(HashMap::new()).unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            tasks_stopped.is_ok(),
            "{} tasks of the failed SenderAccount are still running",
            runtime.metrics().num_alive_tasks() - tasks_before
        );
    }
    #[tokio::test(start_paused = true)]
    async fn test_failed_sender_restarts_at_once_while_only_failed_starts_wait() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.extend([SENDER.1, SENDER_2.1]);
        // SENDER_2's SenderAccount failed to start, so it waits for a restart round.
        state.senders_awaiting_restart.insert(SENDER_2.1);
        let (manager, _received) = spawn_manager_stand_in().await;
        let start = tokio::time::Instant::now();

        report_failed_sender_account(manager, &mut state, &prefix, SENDER.1)
            .await
            .unwrap();

        // Each lookup on this pool waits out its 500ms acquire timeout.
        assert!(
            start.elapsed() >= Duration::from_millis(500),
            "A failed sender should restart at once when the round waits only for failed starts"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_failed_sender_waits_for_the_round_after_a_failed_lookup() {
        let (prefix, mut state) = create_state(unreachable_pgpool()).await;
        state.sender_ids_v2.extend([SENDER.1, SENDER_2.1]);
        let (manager, _received) = spawn_manager_stand_in().await;
        report_failed_sender_account(manager.clone(), &mut state, &prefix, SENDER_2.1)
            .await
            .unwrap();
        let start = tokio::time::Instant::now();

        report_failed_sender_account(manager, &mut state, &prefix, SENDER.1)
            .await
            .unwrap();

        assert!(
            start.elapsed() < Duration::from_millis(500),
            "A failed sender should wait for the round instead of loading pending allocations again"
        );
        assert_eq!(
            state.senders_awaiting_restart,
            HashSet::from([SENDER.1, SENDER_2.1])
        );
    }

    #[tokio::test]
    async fn test_other_sender_restart_keeps_the_backoff_of_a_waiting_sender() {
        let test_db = test_assets::setup_shared_test_db().await;
        let (prefix, mut state) = create_state(test_db.pool.clone()).await;
        state.sender_ids_v2.extend([SENDER.1, SENDER_2.1]);
        // SENDER_2's SenderAccount failed to start in 3 rounds in a row, so it waits longer.
        state.senders_awaiting_restart.insert(SENDER_2.1);
        state.failed_restart_rounds = 3;
        let (manager, _received) = spawn_manager_stand_in().await;

        report_failed_sender_account(manager, &mut state, &prefix, SENDER.1)
            .await
            .unwrap();

        let sender_account =
            ActorRef::<SenderAccountMessage>::where_is(format!("{prefix}:horizon:{}", SENDER.1));
        assert!(
            sender_account.is_some(),
            "The failed sender should restart at once"
        );
        assert_eq!(
            state.failed_restart_rounds, 3,
            "Another sender's restart should not cut the wait of a sender still waiting"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_restart_round_with_no_sender_left_forgets_a_failed_lookup() {
        let (_, mut state) = create_state(unreachable_pgpool()).await;
        // The last lookup failed, and its sender left escrow before the round.
        state.restart_lookup_failed = true;
        state.senders_awaiting_restart.insert(SENDER.1);
        let (manager, _received) = spawn_manager_stand_in().await;

        SenderAccountsManager
            .handle(
                manager,
                SenderAccountsManagerMessage::RetrySenderAccountRestarts,
                &mut state,
            )
            .await
            .unwrap();

        assert!(
            !state.restart_lookup_failed,
            "A round with no sender left should not keep the failed lookup for later senders"
        );
    }
}
