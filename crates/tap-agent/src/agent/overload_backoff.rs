// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! # Overload backoff
//!
//! One aggregator serves all allocations of a sender. When it sheds a RAV request or does not
//! answer in time, a request for the next allocation would fail too. [OverloadBackoff] is shared
//! by a [SenderAccount](super::sender_account::SenderAccount) and its
//! [SenderAllocation](super::sender_allocation::SenderAllocation)s, and holds back all of their
//! RAV requests for a random delay, so that indexers that failed together do not retry together.
//!
//! How a failed aggregation is read ([AggregationFailure::from_status]), by its origin first:
//! - **Transport**: the status did not come from the aggregator. tonic made it from a local
//!   error (this side's deadline, a refused connection, an h2 stream reset, a closed connection)
//!   or from an HTTP response without a gRPC status (a proxy's 4xx/5xx, a stream cut short).
//!   Whatever its code, it is an **overload**.
//! - **The aggregator's (or a proxy's) gRPC status**:
//!   - **overload**: UNAVAILABLE, RESOURCE_EXHAUSTED, DEADLINE_EXCEEDED and CANCELLED. A
//!     `grpc-retry-pushback-ms` with it is the shortest delay, up to 60 s;
//!   - **rejected**: every other code, such as INVALID_ARGUMENT or FAILED_PRECONDITION for
//!     receipts the aggregator does not accept.
//!
//! Every failure also backs off its allocation, as before; only an overload backs off the
//! sender.
//!
//! The backoff runs in episodes. The first overload outside a backoff starts one, with a
//! uniformly random delay in `[0, min(60 s, 1 s * 2 ^ episodes in a row)]` ("full jitter").
//! Further overloads during it, e.g. the other requests that were in flight, belong to the same
//! episode: they never shorten it and only extend it to a server's retry hint. A success ends
//! the backoff and the escalation, but only for a request sent after the current episode began:
//! a request admitted before the overload says nothing about the aggregator now.

use std::{
    error::Error,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use prometheus::{register_gauge_vec, register_int_counter_vec, GaugeVec, IntCounterVec};
use thegraph_core::alloy::primitives::Address;
use tonic::{Code, Status, TimeoutExpired};

use super::sender_allocation::RavError;
use crate::backoff::BackoffInfo;

/// Ceiling of the first delay. It doubles with each overload episode in a row, up to [CAP].
const BASE: Duration = Duration::from_secs(1);
/// Longest delay, also the longest server retry hint honoured.
const CAP: Duration = Duration::from_secs(60);
/// gRPC's server retry hint, in milliseconds.
const RETRY_PUSHBACK_MS: &str = "grpc-retry-pushback-ms";
/// Starts of the messages tonic gives a status it made from an HTTP response that carried no
/// gRPC status (`tonic::status::infer_grpc_status`).
const FROM_HTTP_STATUS: [&str; 2] = [
    "grpc-status header missing",
    "protocol error: missing grpc-status trailer",
];

static AGGREGATION_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "tap_rav_aggregation_failures_total",
        "RAV requests the aggregator failed, by gRPC code (or `client_timeout` when this side's \
         deadline expired first) and origin: `aggregator` for a gRPC status it (or a proxy) \
         sent, `transport` for a status tonic made from a connection or HTTP failure",
        &["sender", "code", "origin"]
    )
    .unwrap()
});
static OVERLOAD_BACKOFF_UNTIL: LazyLock<GaugeVec> = LazyLock::new(|| {
    register_gauge_vec!(
        "tap_rav_overload_backoff_until_seconds",
        "Unix time until which the sender's RAV requests are held back because its aggregator \
         was overloaded or out of reach; the backoff is active while this is above time()",
        &["sender"]
    )
    .unwrap()
});

pub(crate) fn init_metrics() {
    LazyLock::force(&AGGREGATION_FAILURES);
    LazyLock::force(&OVERLOAD_BACKOFF_UNTIL);
}

/// What a failed aggregation says about the aggregator.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AggregationFailure {
    /// The aggregator shed the request, did not answer in time or could not be reached. The
    /// next request, for any allocation of the sender, would likely fail the same way.
    Overload {
        /// Retry delay the aggregator asked for, if any.
        retry_after: Option<Duration>,
    },
    /// The aggregator answered that this request is wrong.
    Rejected,
}

impl AggregationFailure {
    pub(crate) fn from_status(status: &Status) -> Self {
        if is_transport_failure(status) {
            return Self::Overload { retry_after: None };
        }
        match status.code() {
            Code::Unavailable
            | Code::ResourceExhausted
            | Code::DeadlineExceeded
            | Code::Cancelled => Self::Overload {
                retry_after: status
                    .metadata()
                    .get(RETRY_PUSHBACK_MS)
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                    .map(Duration::from_millis),
            },
            _ => Self::Rejected,
        }
    }
}

/// Whether tonic made this status from a failure of the connection or of HTTP, not from a gRPC
/// status the aggregator or a proxy sent. tonic keeps the local error it started from (an h2 or
/// hyper error, a refused connection, its own deadline) as the status's source; a status read
/// from `grpc-status` has none.
pub(crate) fn is_transport_failure(status: &Status) -> bool {
    status.source().is_some()
        || FROM_HTTP_STATUS
            .iter()
            .any(|prefix| status.message().starts_with(prefix))
}

/// Whether tonic ended the call because this side's deadline expired. tonic reports that as
/// CANCELLED "Timeout expired", with [TimeoutExpired] as the source; the aggregator's or a
/// proxy's timeout comes back as DEADLINE_EXCEEDED (or, from Envoy, UNAVAILABLE) instead.
pub(crate) fn is_client_timeout(status: &Status) -> bool {
    if status.code() != Code::Cancelled {
        return false;
    }
    let mut source = status.source();
    while let Some(err) = source {
        if err.is::<TimeoutExpired>() {
            return true;
        }
        source = err.source();
    }
    false
}

/// Whether the request took too long, on either side: worth retrying with a smaller batch.
pub(crate) fn is_timeout(status: &Status) -> bool {
    is_client_timeout(status) || status.code() == Code::DeadlineExceeded
}

/// Whether this RAV request error is an aggregator failure, which
/// [SenderAllocation](super::sender_allocation::SenderAllocation) already logged at the level
/// its classification calls for.
pub(crate) fn is_logged_aggregation_failure(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<RavError>(), Some(RavError::Grpc(_)))
}

/// Counts a failed aggregation in `tap_rav_aggregation_failures_total`.
pub(crate) fn count_failure(sender: Address, status: &Status) {
    let origin = if is_transport_failure(status) {
        "transport"
    } else {
        "aggregator"
    };
    AGGREGATION_FAILURES
        .with_label_values(&[&sender.to_string(), code_label(status), origin])
        .inc();
}

fn code_label(status: &Status) -> &'static str {
    if is_client_timeout(status) {
        return "client_timeout";
    }
    match status.code() {
        Code::Ok => "ok",
        Code::Cancelled => "cancelled",
        Code::Unknown => "unknown",
        Code::InvalidArgument => "invalid_argument",
        Code::DeadlineExceeded => "deadline_exceeded",
        Code::NotFound => "not_found",
        Code::AlreadyExists => "already_exists",
        Code::PermissionDenied => "permission_denied",
        Code::ResourceExhausted => "resource_exhausted",
        Code::FailedPrecondition => "failed_precondition",
        Code::Aborted => "aborted",
        Code::OutOfRange => "out_of_range",
        Code::Unimplemented => "unimplemented",
        Code::Internal => "internal",
        Code::Unavailable => "unavailable",
        Code::DataLoss => "data_loss",
        Code::Unauthenticated => "unauthenticated",
    }
}

/// Taken when a RAV request is sent; tells whether its success may end the backoff.
#[derive(Clone, Copy, Debug)]
pub struct RequestTicket(u64);

#[derive(Debug, Default)]
struct State {
    backoff: BackoffInfo,
    /// Backoff episodes started so far.
    episodes: u64,
}

/// Sender-wide backoff while the sender's aggregator is overloaded or out of reach. Clones
/// share one state. See the [module](self) for the rules.
#[derive(Clone, Debug)]
pub struct OverloadBackoff {
    sender: Address,
    state: Arc<Mutex<State>>,
}

impl OverloadBackoff {
    /// A backoff for `sender`, not backing off.
    pub fn new(sender: Address) -> Self {
        Self {
            sender,
            state: Arc::default(),
        }
    }

    /// Whether the sender's RAV requests are held back.
    pub fn in_backoff(&self) -> bool {
        self.lock().backoff.in_backoff()
    }

    /// Time left until the sender may request RAVs again.
    pub fn remaining(&self) -> Duration {
        self.lock().backoff.remaining()
    }

    /// To be taken just before a RAV request is sent, and given back to [Self::succeeded].
    pub fn ticket(&self) -> RequestTicket {
        RequestTicket(self.lock().episodes)
    }

    /// Records an overload and returns how long the sender is held back.
    pub fn overloaded(&self, retry_after: Option<Duration>) -> Duration {
        let left = {
            let mut state = self.lock();
            if !state.backoff.in_backoff() {
                state.episodes += 1;
            }
            state
                .backoff
                .fail_jittered(BASE, CAP, retry_after.map(|hint| hint.min(CAP)))
        };
        let until = SystemTime::now() + left;
        OVERLOAD_BACKOFF_UNTIL
            .with_label_values(&[&self.sender.to_string()])
            .set(
                until
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
            );
        left
    }

    /// Records a successful request. If it was sent after the current episode began, the
    /// aggregator is serving again: ends the backoff, and starts the next one from the shortest
    /// delay.
    pub fn succeeded(&self, ticket: RequestTicket) {
        let mut state = self.lock();
        if ticket.0 != state.episodes {
            return;
        }
        state.backoff.reset();
        drop(state);
        OVERLOAD_BACKOFF_UNTIL
            .with_label_values(&[&self.sender.to_string()])
            .set(0.0);
    }

    pub(crate) fn remove_metrics(&self) {
        let _ = OVERLOAD_BACKOFF_UNTIL.remove_label_values(&[&self.sender.to_string()]);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use tonic::{metadata::MetadataValue, Code, Status, TimeoutExpired};

    use super::{
        code_label, is_client_timeout, is_transport_failure, AggregationFailure, OverloadBackoff,
        CAP,
    };

    #[test]
    fn overload_codes_back_off_the_sender() {
        for code in [
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::DeadlineExceeded,
            Code::Cancelled,
        ] {
            assert_eq!(
                AggregationFailure::from_status(&Status::new(code, "")),
                AggregationFailure::Overload { retry_after: None },
                "{code:?}"
            );
        }
    }

    #[test]
    fn request_errors_back_off_only_the_allocation() {
        for code in [
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::Internal,
            Code::Unknown,
            Code::PermissionDenied,
            Code::Unimplemented,
        ] {
            assert_eq!(
                AggregationFailure::from_status(&Status::new(code, "")),
                AggregationFailure::Rejected,
                "{code:?}"
            );
        }
    }

    /// Statuses tonic makes from connection and HTTP failures, whatever their code.
    #[test]
    fn transport_failures_are_overload() {
        // As tonic builds it from an h2 RST_STREAM(INTERNAL_ERROR): the h2 error is the source.
        let mut reset = Status::internal("h2 protocol error: stream error received");
        reset.set_source(Arc::new(std::io::Error::other("stream reset")));
        let closed = Status::from_error(Box::new(std::io::Error::other("connection closed")));
        assert_eq!(closed.code(), Code::Unknown);
        let http_400 =
            Status::internal("grpc-status header missing, mapped from HTTP status code 400");
        let http_524 =
            Status::unknown("grpc-status header missing, mapped from HTTP status code 524");
        let truncated = Status::unknown(
            "protocol error: missing grpc-status trailer, stream was terminated without a final \
             status (possible truncation by a proxy or load balancer)",
        );
        for status in [reset, closed, http_400, http_524, truncated] {
            assert!(is_transport_failure(&status), "{status:?}");
            assert_eq!(
                AggregationFailure::from_status(&status),
                AggregationFailure::Overload { retry_after: None },
                "{status:?}"
            );
        }
        assert!(!is_transport_failure(&Status::internal("server bug")));
    }

    #[test]
    fn server_retry_hint_is_read() {
        let mut status = Status::unavailable("at limit");
        status
            .metadata_mut()
            .insert("grpc-retry-pushback-ms", MetadataValue::from_static("2500"));
        assert_eq!(
            AggregationFailure::from_status(&status),
            AggregationFailure::Overload {
                retry_after: Some(Duration::from_millis(2500))
            }
        );
    }

    /// tonic's own client timeout, as `Status::from_error` builds it, against a server's.
    #[test]
    fn client_timeout_is_told_apart_from_a_server_deadline() {
        let client = Status::from_error(Box::new(TimeoutExpired(())));
        assert_eq!(client.code(), Code::Cancelled);
        assert!(is_client_timeout(&client));
        assert_eq!(code_label(&client), "client_timeout");

        let server = Status::deadline_exceeded("request exceeded the aggregator's timeout");
        assert!(!is_client_timeout(&server));
        assert_eq!(code_label(&server), "deadline_exceeded");

        let reset = Status::cancelled("h2 protocol error: stream cancelled");
        assert!(!is_client_timeout(&reset));
        assert_eq!(code_label(&reset), "cancelled");
    }

    #[test]
    fn backoff_is_shared_between_clones_and_ended_by_a_later_request() {
        let account = OverloadBackoff::new(Default::default());
        let allocation = account.clone();
        assert!(!account.in_backoff());

        let before = account.ticket();
        let delay = allocation.overloaded(Some(Duration::from_secs(5)));
        assert!(delay >= Duration::from_secs(5), "{delay:?}");
        assert!(account.in_backoff());
        assert!(account.remaining() > Duration::from_secs(4));

        // A request sent before the overload says nothing about the aggregator now.
        account.succeeded(before);
        assert!(allocation.in_backoff());

        let after = account.ticket();
        account.succeeded(after);
        assert!(!allocation.in_backoff());
        assert_eq!(allocation.remaining(), Duration::ZERO);
    }

    /// The requests in flight when an overload began belong to its episode: a success of one
    /// sent during the episode, before another of its failures, still ends it.
    #[test]
    fn failures_during_an_episode_do_not_start_another() {
        let backoff = OverloadBackoff::new(Default::default());
        backoff.overloaded(Some(Duration::from_secs(30)));
        let during = backoff.ticket();
        backoff.overloaded(None);
        backoff.overloaded(None);
        backoff.succeeded(during);
        assert!(!backoff.in_backoff());
    }

    #[test]
    fn server_retry_hint_is_capped() {
        let backoff = OverloadBackoff::new(Default::default());
        let delay = backoff.overloaded(Some(Duration::from_secs(3600)));
        assert_eq!(delay, CAP);
    }
}
