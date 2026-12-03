//! Bounded diagnostics for process, trading and recovery events.
//!
//! Answers "why did it reconnect / not quote / stop". The WALs remain the
//! source for accounting and recovery. Discardable debug emitters only
//! try_send into a bounded queue; file I/O runs on a separate writer.
//! Write failures are surfaced through a diagnostic counter.

use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub directory: PathBuf,
    #[serde(default = "d_file_bytes")]
    pub maximum_file_bytes: u64,
    #[serde(default = "d_file_age")]
    pub maximum_file_age_ms: u64,
    /// Retention for event and fault diagnostics.
    #[serde(default = "d_window")]
    pub debug_window_ms: u64,
    #[serde(default = "d_total_bytes")]
    pub maximum_total_bytes: u64,
    #[serde(default = "d_queue")]
    pub queue_capacity: usize,
    #[serde(default = "d_latency")]
    pub latency_window_ms: u64,
}
fn d_file_bytes() -> u64 {
    64 << 20
}
fn d_file_age() -> u64 {
    1_000
}
fn d_total_bytes() -> u64 {
    128 << 20
}
fn d_queue() -> usize {
    4096
}
fn d_window() -> u64 {
    60_000
}
fn d_latency() -> u64 {
    10_000
}
impl Config {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            maximum_file_bytes: d_file_bytes(),
            maximum_file_age_ms: d_file_age(),
            debug_window_ms: d_window(),
            maximum_total_bytes: d_total_bytes(),
            queue_capacity: d_queue(),
            latency_window_ms: d_latency(),
        }
    }
    pub fn validate(&self) -> crate::Result<()> {
        if self.directory.as_os_str().is_empty()
            // Oversized diagnostics are dropped rather than exceeding this cap.
            || self.maximum_file_bytes < 1024
            || self.maximum_total_bytes < self.maximum_file_bytes
            || self.maximum_file_age_ms == 0
            || !(30_000..=60_000).contains(&self.debug_window_ms)
            || self.queue_capacity == 0
            || self.latency_window_ms == 0
        {
            return Err("invalid run log bounds".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Process,
    Connection,
    Book,
    Feed,
    Gate,
    Command,
    Trip,
    Emergency,
    Fault,
    Recovery,
    Latency,
    Runlog,
    /// Core checkpoints and WAL retention.
    Wal,
    Model,
}

/// Current diagnostic reason codes, shared with log consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    ProcessStart,
    ProcessExitClean,
    ProcessExitUnclean,
    ProcessExitError,
    // Connection lifecycle, classified from worker disconnect reasons.
    ConnectionReady,
    WsHeartbeatTimeout,
    WsClosed,
    WsReadFailed,
    WsWriteFailed,
    WsHandshakeFailed,
    WsConnectFailed,
    SubscriptionRejected,
    SnapshotUnavailable,
    ProtocolResubscribe,
    ListenKeyFailed,
    TransportOther,
    // Reconnects requested by the service, and terminal worker loss.
    ReconnectDeliveryDeadline,
    ReconnectBookInvalid,
    ReconnectPrivateApplyFailed,
    StreamWorkerExhausted,
    InputFault,
    ApplyFailed,
    BookInvalid,
    BookRestored,
    FeedHealthy,
    FeedStale,
    FeedInvalid,
    FeedMissing,
    // First blocker derived from committed state (diagnostic, not the decision).
    GateOpen,
    GateBlockedHalted,
    GateBlockedModelFault,
    GateBlockedBook,
    GateBlockedAccount,
    GateBlockedNoStrategy,
    GateBlockedRequestCooldown,
    CommandRejected,
    CommandUnknown,
    CommandWithdrawnBeforeAttempt,
    CommandRevokedAfterAttempt,
    CommandDispatchFinished,
    HaltShutdownRequested,
    HaltDriverFailure,
    HaltPrivateConnectionLost,
    HaltPrivateEvidenceInvalid,
    HaltPrivateSequenceUnanchored,
    HaltPrivateStreamGap,
    HaltAccountRefreshRequired,
    HaltWatchdogTakeover,
    HaltReconciliationRequired,
    HaltModelObservationUnsupported,
    HaltMarkLossLimit,
    HaltOther,
    HaltCleared,
    EmergencyPlanPrepared,
    RecoveryStarted,
    RecoveryCompleted,
    RecoveryAccountChanged,
    RecoveryAbandoned,
    RecoveryMismatch,
    LatencyIngressLag,
    LatencySessionApply,
    LatencyDriverTick,
    RunlogDropped,
    // Added after the first release of the table: integration of the
    // egress, WAL-budget, safe-exit and model-liveness changes.
    HaltComplianceHalt,
    HaltWalBudget,
    HaltRiskBudgetExceeded,
    GateBlockedModelUnavailable,
    /// A transition of the automatic model lifecycle (`model_lifecycle`).
    ModelLifecycle,
    WsComplianceRefused,
    WsThrottled,
    EgressRefused,
    // Added with the ingress overload policy and the reduce-refusal backoff.
    ReconnectIngressOverload,
    PrivateIngressOverload,
    HaltPublicIngressOverload,
    HaltReduceRefusedRepeatedly,
    // Added with the core WAL reserve stop of public observation.
    PublicStoppedWalReserve,
    // Added with ingress queue and WAL commit observability.
    LatencyWalCommit,
    IngressBatch,
    /// Book construction completed (decode→book boundary).
    LatencyBook,
    /// Posterior (Hawkes + Bayesian) update completed (belief boundary).
    LatencyBelief,
    /// Published policy decision selected (decision boundary).
    LatencyDecide,
    /// Proposal finalized (proposal boundary).
    LatencyPlan,
    /// Admission/readiness gate evaluated (admit boundary).
    LatencyAdmit,
    /// Command durable-before-send gate passed (durable boundary).
    LatencyDurable,
    /// Command entered actual network send (send boundary).
    LatencySend,
    /// Venue ACK received (ack boundary).
    LatencyAck,
    /// Venue private event observed (private boundary).
    LatencyPrivate,
    /// Order/account reconciled with venue truth (reconciled boundary).
    LatencyReconciled,
    // Added with core checkpoints and WAL retention.
    CoreCheckpoint,
    CoreCheckpointFailed,
    ResumeCheckpoint,
    CheckpointRejected,
    /// A decision record committed at a cut (chosen, baseline or Unknown).
    DecisionTaken,
    /// A decision evaluation refused before a record was committed.
    DecisionRefused,
    // Added with the emergency exit before a fatal stop.
    StopExitSettled,
    StopExitTimedOut,
    StopExitFailed,
    // Added with checkpoint hygiene.
    CheckpointQuarantined,
    CheckpointTemporaryRemoved,
    // Added with the clean-stop handling of a resume.
    ResumeAfterCleanStop,
    ResumeAfterUncleanStop,
    // Added with clock jump detection.
    ClockJump,
    // Added with the consecutive-instability reconnect budget.
    ConnectionRotated,
    // Added with the bounded rate-limit cooldown and its operator release.
    RequestCooldownCleared,
    /// An operator released `external_algo_order` or `margin_call` offline.
    OperatorHaltCleared,
    // Added with the periodic venue clock check.
    ServerClockOutOfBounds,
    ServerClockCheckFailed,
    HaltServerClockOffset,
    // Added with the run-time fee schedule expiry.
    FeeScheduleExpired,
    // Added with the deadman renewal interval.
    DeadmanRenewalLost,
    // Added with the full-chain stage marks (final design §12.3).
    LatencyReceiveToDecode,
    LatencyReceiveToBook,
    LatencyReceiveToObserve,
    LatencyReceiveToBelief,
    LatencyReceiveToDecide,
    LatencyReceiveToPlan,
    LatencyReceiveToAdmit,
    LatencyReceiveToDurable,
    LatencyReceiveToSend,
    LatencyReceiveToAck,
    LatencyReceiveToPrivate,
    LatencyReceiveToReconciled,
    // Added with the separated operational rates (#111).
    OperationalRates,
}
impl Reason {
    pub fn code(self) -> &'static str {
        REASON_CODES
            .iter()
            .find(|(r, _)| *r == self)
            .map_or("unknown", |(_, c)| c)
    }
    /// Classifies a stream worker disconnect reason (free text) into a code.
    pub fn from_disconnect(reason: &str) -> Self {
        let r = reason.to_ascii_lowercase();
        let has = |s: &str| r.contains(s);
        // A planned rotation is no failure; its text names the connection.
        if reason == crate::stream::BINANCE_CONNECTION_LIFETIME_REASON {
            Self::ConnectionRotated
        // Typed egress outcomes first: their text also names the handshake.
        } else if has("compliance halt") {
            Self::WsComplianceRefused
        } else if has("throttled") {
            Self::WsThrottled
        } else if has("proxy") || has("refusing all network") {
            Self::EgressRefused
        } else if has("protocol recovery requested") {
            Self::ProtocolResubscribe
        } else if has("heartbeat timeout") {
            Self::WsHeartbeatTimeout
        } else if has("websocket closed") {
            Self::WsClosed
        } else if has("read failed") {
            Self::WsReadFailed
        } else if has("write") || has("flush failed") || has("ping failed") {
            Self::WsWriteFailed
        } else if has("handshake") {
            Self::WsHandshakeFailed
        } else if has("connect") || has("dns") || has("tls") {
            Self::WsConnectFailed
        } else if has("subscription") {
            Self::SubscriptionRejected
        } else if has("snapshot unavailable") || has("snapshot timeout") {
            Self::SnapshotUnavailable
        } else if has("listen-key") || has("listen key") {
            Self::ListenKeyFailed
        } else {
            Self::TransportOther
        }
    }
    /// Maps a core halt reason to its code. Unknown halts keep the text in detail.
    pub fn from_halt(halt: &str) -> Self {
        match halt {
            "shutdown_requested" => Self::HaltShutdownRequested,
            "driver_failure" => Self::HaltDriverFailure,
            "private_connection_lost" => Self::HaltPrivateConnectionLost,
            "private_evidence_invalid" => Self::HaltPrivateEvidenceInvalid,
            "private_sequence_unanchored" => Self::HaltPrivateSequenceUnanchored,
            "private_stream_gap" => Self::HaltPrivateStreamGap,
            "account_refresh_required" => Self::HaltAccountRefreshRequired,
            "watchdog_takeover" => Self::HaltWatchdogTakeover,
            "reconciliation_required" => Self::HaltReconciliationRequired,
            "model_observation_unsupported" => Self::HaltModelObservationUnsupported,
            "mark_loss_limit" => Self::HaltMarkLossLimit,
            h if h == mm_core::engine::LIQUIDATION_LOSS_HALT => Self::HaltMarkLossLimit,
            "compliance_halt" => Self::HaltComplianceHalt,
            "risk_budget_exceeded" => Self::HaltRiskBudgetExceeded,
            h if h == mm_core::engine::WAL_BUDGET_HALT => Self::HaltWalBudget,
            h if h == crate::daemon::PUBLIC_OVERLOAD_HALT => Self::HaltPublicIngressOverload,
            h if h == mm_core::engine::REDUCE_REFUSED_HALT => Self::HaltReduceRefusedRepeatedly,
            h if h == crate::clock_check::SERVER_CLOCK_HALT => Self::HaltServerClockOffset,
            _ => Self::HaltOther,
        }
    }
}
// Explicit table so `code()` needs no allocation.
const REASON_CODES: &[(Reason, &str)] = &[
    (Reason::ProcessStart, "process_start"),
    (Reason::ProcessExitClean, "process_exit_clean"),
    (Reason::ProcessExitUnclean, "process_exit_unclean"),
    (Reason::ProcessExitError, "process_exit_error"),
    (Reason::ConnectionReady, "connection_ready"),
    (Reason::WsHeartbeatTimeout, "ws_heartbeat_timeout"),
    (Reason::WsClosed, "ws_closed"),
    (Reason::WsReadFailed, "ws_read_failed"),
    (Reason::WsWriteFailed, "ws_write_failed"),
    (Reason::WsHandshakeFailed, "ws_handshake_failed"),
    (Reason::WsConnectFailed, "ws_connect_failed"),
    (Reason::SubscriptionRejected, "subscription_rejected"),
    (Reason::SnapshotUnavailable, "snapshot_unavailable"),
    (Reason::ProtocolResubscribe, "protocol_resubscribe"),
    (Reason::ListenKeyFailed, "listen_key_failed"),
    (Reason::TransportOther, "transport_other"),
    (
        Reason::ReconnectDeliveryDeadline,
        "reconnect_delivery_deadline",
    ),
    (Reason::ReconnectBookInvalid, "reconnect_book_invalid"),
    (
        Reason::ReconnectPrivateApplyFailed,
        "reconnect_private_apply_failed",
    ),
    (Reason::StreamWorkerExhausted, "stream_worker_exhausted"),
    (Reason::InputFault, "input_fault"),
    (Reason::ApplyFailed, "apply_failed"),
    (Reason::BookInvalid, "book_invalid"),
    (Reason::BookRestored, "book_restored"),
    (Reason::FeedHealthy, "feed_healthy"),
    (Reason::FeedStale, "feed_stale"),
    (Reason::FeedInvalid, "feed_invalid"),
    (Reason::FeedMissing, "feed_missing"),
    (Reason::GateOpen, "gate_open"),
    (Reason::GateBlockedHalted, "gate_blocked_halted"),
    (Reason::GateBlockedModelFault, "gate_blocked_model_fault"),
    (Reason::GateBlockedBook, "gate_blocked_book"),
    (Reason::GateBlockedAccount, "gate_blocked_account"),
    (Reason::GateBlockedNoStrategy, "gate_blocked_no_strategy"),
    (
        Reason::GateBlockedRequestCooldown,
        "gate_blocked_request_cooldown",
    ),
    (Reason::CommandRejected, "command_rejected"),
    (Reason::CommandUnknown, "command_unknown"),
    (Reason::CommandWithdrawnBeforeAttempt, "command_withdrawn_before_attempt"),
    (Reason::CommandRevokedAfterAttempt, "command_revoked_after_attempt"),
    (Reason::CommandDispatchFinished, "command_dispatch_finished"),
    (Reason::HaltShutdownRequested, "halt_shutdown_requested"),
    (Reason::HaltDriverFailure, "halt_driver_failure"),
    (
        Reason::HaltPrivateConnectionLost,
        "halt_private_connection_lost",
    ),
    (
        Reason::HaltPrivateEvidenceInvalid,
        "halt_private_evidence_invalid",
    ),
    (
        Reason::HaltPrivateSequenceUnanchored,
        "halt_private_sequence_unanchored",
    ),
    (Reason::HaltPrivateStreamGap, "halt_private_stream_gap"),
    (
        Reason::HaltAccountRefreshRequired,
        "halt_account_refresh_required",
    ),
    (Reason::HaltWatchdogTakeover, "halt_watchdog_takeover"),
    (
        Reason::HaltReconciliationRequired,
        "halt_reconciliation_required",
    ),
    (
        Reason::HaltModelObservationUnsupported,
        "halt_model_observation_unsupported",
    ),
    (Reason::HaltMarkLossLimit, "halt_mark_loss_limit"),
    (Reason::HaltOther, "halt_other"),
    (Reason::HaltCleared, "halt_cleared"),
    (Reason::EmergencyPlanPrepared, "emergency_plan_prepared"),
    (Reason::RecoveryStarted, "recovery_started"),
    (Reason::RecoveryCompleted, "recovery_completed"),
    (Reason::RecoveryAccountChanged, "recovery_account_changed"),
    (Reason::RecoveryAbandoned, "recovery_abandoned"),
    (Reason::RecoveryMismatch, "recovery_mismatch"),
    (Reason::LatencyIngressLag, "latency_ingress_lag"),
    (Reason::LatencySessionApply, "latency_session_apply"),
    (Reason::LatencyDriverTick, "latency_driver_tick"),
    (Reason::RunlogDropped, "runlog_dropped"),
    (Reason::HaltComplianceHalt, "halt_compliance_halt"),
    (Reason::HaltWalBudget, "halt_wal_budget"),
    (Reason::HaltRiskBudgetExceeded, "halt_risk_budget_exceeded"),
    (
        Reason::GateBlockedModelUnavailable,
        "gate_blocked_model_unavailable",
    ),
    (Reason::ModelLifecycle, "model_lifecycle"),
    (Reason::WsComplianceRefused, "ws_compliance_refused"),
    (Reason::WsThrottled, "ws_throttled"),
    (Reason::EgressRefused, "egress_refused"),
    (
        Reason::ReconnectIngressOverload,
        "reconnect_ingress_overload",
    ),
    (Reason::PrivateIngressOverload, "private_ingress_overload"),
    (
        Reason::HaltPublicIngressOverload,
        "halt_public_ingress_overload",
    ),
    (
        Reason::HaltReduceRefusedRepeatedly,
        "halt_reduce_refused_repeatedly",
    ),
    (
        Reason::PublicStoppedWalReserve,
        "public_stopped_wal_reserve",
    ),
    (Reason::LatencyWalCommit, "latency_wal_commit"),
    (Reason::IngressBatch, "ingress_batch"),
    (Reason::LatencyBook, "latency_book"),
    (Reason::LatencyBelief, "latency_belief"),
    (Reason::LatencyDecide, "latency_decide"),
    (Reason::LatencyPlan, "latency_plan"),
    (Reason::LatencyAdmit, "latency_admit"),
    (Reason::LatencyDurable, "latency_durable"),
    (Reason::LatencySend, "latency_send"),
    (Reason::LatencyAck, "latency_ack"),
    (Reason::LatencyPrivate, "latency_private"),
    (Reason::LatencyReconciled, "latency_reconciled"),
    (Reason::CoreCheckpoint, "core_checkpoint"),
    (Reason::CoreCheckpointFailed, "core_checkpoint_failed"),
    (Reason::ResumeCheckpoint, "resume_checkpoint"),
    (Reason::CheckpointRejected, "checkpoint_rejected"),
    (Reason::DecisionTaken, "decision_taken"),
    (Reason::DecisionRefused, "decision_refused"),
    (Reason::StopExitSettled, "stop_exit_settled"),
    (Reason::StopExitTimedOut, "stop_exit_timed_out"),
    (Reason::StopExitFailed, "stop_exit_failed"),
    (Reason::CheckpointQuarantined, "checkpoint_quarantined"),
    (
        Reason::CheckpointTemporaryRemoved,
        "checkpoint_temporary_removed",
    ),
    (Reason::ResumeAfterCleanStop, "resume_after_clean_stop"),
    (Reason::ResumeAfterUncleanStop, "resume_after_unclean_stop"),
    (Reason::ClockJump, "clock_jump"),
    (Reason::ConnectionRotated, "connection_rotated"),
    (Reason::RequestCooldownCleared, "request_cooldown_cleared"),
    (Reason::ServerClockOutOfBounds, "server_clock_out_of_bounds"),
    (Reason::ServerClockCheckFailed, "server_clock_check_failed"),
    (Reason::HaltServerClockOffset, "halt_server_clock_offset"),
    (Reason::FeeScheduleExpired, "fee_schedule_expired"),
    (Reason::DeadmanRenewalLost, "deadman_renewal_lost"),
    (Reason::OperatorHaltCleared, "operator_halt_cleared"),
    (Reason::LatencyReceiveToDecode, "latency_receive_to_decode"),
    (Reason::LatencyReceiveToBook, "latency_receive_to_book"),
    (
        Reason::LatencyReceiveToObserve,
        "latency_receive_to_observe",
    ),
    (Reason::LatencyReceiveToBelief, "latency_receive_to_belief"),
    (Reason::LatencyReceiveToDecide, "latency_receive_to_decide"),
    (
        Reason::LatencyReceiveToPlan,
        "latency_receive_to_plan",
    ),
    (Reason::LatencyReceiveToAdmit, "latency_receive_to_admit"),
    (
        Reason::LatencyReceiveToDurable,
        "latency_receive_to_durable",
    ),
    (Reason::LatencyReceiveToSend, "latency_receive_to_send"),
    (Reason::LatencyReceiveToAck, "latency_receive_to_ack"),
    (
        Reason::LatencyReceiveToPrivate,
        "latency_receive_to_private",
    ),
    (
        Reason::LatencyReceiveToReconciled,
        "latency_receive_to_reconciled",
    ),
    (Reason::OperationalRates, "operational_rates"),
];

const MAXIMUM_DETAIL_CHARS: usize = 160;
const REDACTED: &str = "<redacted>";

/// The single redaction entry point. Every free-text detail goes through it.
/// Masks the value of any secret-like `key=value` / `"key":"value"` pair, any
/// long opaque token (API keys, signatures, listen keys, UUID account ids),
/// long digit runs (numeric account ids), and truncates to a fixed length.
pub fn redact(text: &str) -> String {
    const KEYS: [&str; 11] = [
        "key",
        "secret",
        "sign",
        "token",
        "auth",
        "password",
        "passphrase",
        "account",
        "uid",
        "nonce",
        "bearer",
    ];
    let text: String = text.chars().take(4 * MAXIMUM_DETAIL_CHARS).collect();
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    // pending: last token was a secret-like key; armed: a ':'/'=' followed it.
    let (mut pending, mut armed) = (false, false);
    let flush = |token: &mut String, out: &mut String, pending: &mut bool, armed: &mut bool| {
        if token.is_empty() {
            return;
        }
        let lower = token.to_ascii_lowercase();
        let digits = token.bytes().filter(u8::is_ascii_digit).count();
        let letters = token.bytes().filter(u8::is_ascii_alphabetic).count();
        let mixed = token.bytes().any(|b| b.is_ascii_uppercase())
            && token.bytes().any(|b| b.is_ascii_lowercase());
        let opaque = (token.len() >= 16 && digits > 0 && letters > 0)
            || (token.len() >= 24 && mixed)
            || (digits >= 9 && digits == token.len());
        if *armed || opaque {
            out.push_str(REDACTED);
        } else {
            out.push_str(token);
        }
        // "Bearer <token>" masks the token even without a key before it;
        // "Authorization: Basic <token>" masks both words.
        *armed = lower == "bearer" || (*armed && lower == "basic");
        // "account id: N" keeps the key armed across the "id" word.
        *pending = KEYS.iter().any(|k| lower.contains(k))
            || (*pending && matches!(lower.as_str(), "id" | "ids" | "no" | "number"));
        token.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-' | '.') {
            token.push(c);
            continue;
        }
        flush(&mut token, &mut out, &mut pending, &mut armed);
        match c {
            ':' | '=' if pending => armed = true,
            '"' | '\'' | ' ' | ':' | '=' => {}
            _ => {
                pending = false;
                armed = false;
            }
        }
        out.push(if c.is_control() { ' ' } else { c });
    }
    flush(&mut token, &mut out, &mut pending, &mut armed);
    if out.chars().count() > MAXIMUM_DETAIL_CHARS {
        out = out.chars().take(MAXIMUM_DETAIL_CHARS).collect();
        out.push('…');
    }
    out
}

/// One run log record. Fields are few and fixed; numbers are integers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub seq: u64,
    /// Same clock domain as WAL receive_ns/clock_ns (service base + monotonic).
    pub mono_ns: u64,
    pub wall_ms: u64,
    pub category: Category,
    pub reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub values: std::collections::BTreeMap<String, i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Public SHA-256 hex digest (e.g. config hash); never free text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Bounded structured diagnostics. Set only for an explicit no-send model
    /// decision trace; arbitrary log detail remains redacted and short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<serde_json::Value>,
}

/// Builder for an event; `detail` is always redacted.
pub struct Event {
    category: Category,
    reason: Reason,
    stream: Option<&'static str>,
    epoch: Option<u64>,
    command: Option<u64>,
    order: Option<u64>,
    wal_seq: Option<u64>,
    state_sequence: Option<u64>,
    values: Vec<(&'static str, i128)>,
    detail: Option<String>,
    hash: Option<String>,
    diagnostic: Option<serde_json::Value>,
}
impl Event {
    pub fn new(category: Category, reason: Reason) -> Self {
        Self {
            category,
            reason,
            stream: None,
            epoch: None,
            command: None,
            order: None,
            wal_seq: None,
            state_sequence: None,
            values: Vec::new(),
            detail: None,
            hash: None,
            diagnostic: None,
        }
    }
    /// Accepts only a 64-char lowercase hex digest; anything else is dropped.
    pub fn hash(mut self, digest: &str) -> Self {
        if digest.len() == 64
            && digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            self.hash = Some(digest.to_owned());
        }
        self
    }
    pub fn stream(mut self, private: bool) -> Self {
        self.stream = Some(if private { "private" } else { "public" });
        self
    }
    pub fn source(mut self, source: &'static str) -> Self {
        self.stream = Some(source);
        self
    }
    pub fn epoch(mut self, epoch: u64) -> Self {
        self.epoch = Some(epoch);
        self
    }
    pub fn command(mut self, id: u64) -> Self {
        self.command = Some(id);
        self
    }
    pub fn order(mut self, id: u64) -> Self {
        self.order = Some(id);
        self
    }
    pub fn wal_seq(mut self, sequence: u64) -> Self {
        self.wal_seq = Some(sequence);
        self
    }
    pub fn state_sequence(mut self, sequence: u64) -> Self {
        self.state_sequence = Some(sequence);
        self
    }
    pub fn value(mut self, name: &'static str, value: impl Into<i128>) -> Self {
        self.values.push((name, value.into()));
        self
    }
    pub fn detail(mut self, text: &str) -> Self {
        self.detail = Some(redact(text));
        self
    }
    pub fn diagnostic(mut self, value: serde_json::Value) -> Self {
        if self.category == Category::Model
            && matches!(
                self.reason,
                Reason::DecisionTaken | Reason::DecisionRefused
            )
        {
            self.diagnostic = Some(value);
        }
        self
    }
}

enum Message {
    Entry(Box<Entry>),
    Close,
}
/// State shared by emitters and the writer. It holds no sender, so the
/// writer's reference never keeps the channel open.
struct Shared {
    seq: AtomicU64,
    dropped: AtomicU64,
    truncated_diagnostics: AtomicU64,
    persistence_errors: AtomicU64,
    origin: Instant,
    base_ns: u64,
}
impl Shared {
    fn mono_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos())
            .ok()
            .and_then(|n| self.base_ns.checked_add(n))
            .unwrap_or(u64::MAX)
    }
}

/// Cheap cloneable emitter. A disabled log ignores everything.
#[derive(Clone, Default)]
pub struct RunLog {
    inner: Option<(SyncSender<Message>, Arc<Shared>)>,
}
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
impl RunLog {
    pub fn disabled() -> Self {
        Self::default()
    }
    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }
    pub fn dropped(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |(_, s)| s.dropped.load(Ordering::Relaxed))
    }
    pub fn truncated_diagnostics(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |(_, s)| s.truncated_diagnostics.load(Ordering::Relaxed))
    }
    /// Diagnostic persistence failures since startup.
    pub fn persistence_errors(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |(_, s)| s.persistence_errors.load(Ordering::Relaxed))
    }
    /// Never blocks and never fails; a full queue counts a drop.
    pub fn emit(&self, event: Event) {
        let Some((tx, shared)) = &self.inner else {
            return;
        };
        let entry = Entry {
            seq: shared.seq.fetch_add(1, Ordering::Relaxed),
            mono_ns: shared.mono_ns(),
            wall_ms: wall_ms(),
            category: event.category,
            reason: event.reason,
            stream: event.stream.map(str::to_owned),
            epoch: event.epoch,
            command: event.command,
            order: event.order,
            wal_seq: event.wal_seq,
            state_sequence: event.state_sequence,
            values: event
                .values
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            detail: event.detail,
            hash: event.hash,
            diagnostic: event.diagnostic,
        };
        match tx.try_send(Message::Entry(Box::new(entry))) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                if event.category == Category::Fault {
                    shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    pub fn fault(
        &self,
        reason: Reason,
        detail: Option<&str>,
        state: &mm_core::engine::State,
    ) {
        if !self.enabled() {
            return;
        }
        const ID_LIMIT: usize = 32;
        let active = state.active_orders();
        let open_orders = active.len();
        let active_order_ids: Vec<_> = active.take(ID_LIMIT).map(|(id, _)| *id).collect();
        let mut pending_command_ids = Vec::new();
        let mut pending_commands = 0;
        let mut unknown_commands = 0;
        for (id, intent) in state.pending_commands() {
            pending_commands += 1;
            if intent.status == mm_core::engine::CommandStatus::Unknown {
                unknown_commands += 1;
            }
            if pending_command_ids.len() < ID_LIMIT {
                pending_command_ids.push(id);
            }
        }
        let mut event = Event::new(Category::Fault, reason)
            .state_sequence(state.sequence)
            .value("position", state.ledger.position)
            .value("open_orders", open_orders as u64)
            .value("pending_commands", pending_commands)
            .value("unknown_commands", unknown_commands);
        if let Some(detail) = detail {
            event = event.detail(detail);
        }
        event.diagnostic = Some(serde_json::json!({
            "model_sha256": state.model.as_ref().and_then(|model| model.sha256().ok()),
            "control_sha256": state.control.as_ref().and_then(|control| control.sha256().ok()),
            "active_order_ids": active_order_ids,
            "pending_command_ids": pending_command_ids,
            "recovery_completed_ns": state.recovery.as_ref().map(|recovery| recovery.completed_ns),
        }));
        self.emit(event);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: u64,
    pub write_errors: u64,
    pub files: u64,
}
/// Owns the writer thread. `finish` waits a bounded time for the final flush.
pub struct Guard {
    shared: Arc<Shared>,
    tx: SyncSender<Message>,
    done: mpsc::Receiver<Stats>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Guard {
    /// Closes the log after queued records. Bounded: a stuck disk cannot hold
    /// up process exit; the writer thread is then detached.
    pub fn finish(mut self, wait: Duration) -> Option<Stats> {
        let deadline = Instant::now() + wait;
        loop {
            match self.tx.try_send(Message::Close) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                Err(TrySendError::Full(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(_)) => {
                    self.shared
                        .persistence_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return None;
                }
            }
        }
        let stats = self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok();
        if stats.is_none() {
            self.shared
                .persistence_errors
                .fetch_add(1, Ordering::Relaxed);
        }
        if stats.is_some()
            && let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            self.shared
                .persistence_errors
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        stats
    }
}

/// Starts the bounded diagnostic writer thread.
pub fn start(
    config: &Config,
    origin: Instant,
    base_ns: u64,
) -> crate::Result<(RunLog, Guard)> {
    config.validate()?;
    std::fs::create_dir_all(&config.directory).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::sync_channel(config.queue_capacity);
    let shared = Arc::new(Shared {
        seq: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        truncated_diagnostics: AtomicU64::new(0),
        persistence_errors: AtomicU64::new(0),
        origin,
        base_ns,
    });
    let (done_tx, done) = mpsc::sync_channel(1);
    let mut writer = Writer::new(config.clone(), shared.clone());
    let thread = std::thread::Builder::new()
        .name("runlog".into())
        .spawn(move || {
            writer.run(rx);
            let _ = done_tx.send(writer.stats.clone());
        })
        .map_err(|e| e.to_string())?;
    Ok((
        RunLog {
            inner: Some((tx.clone(), shared.clone())),
        },
        Guard {
            shared,
            tx,
            done,
            thread: Some(thread),
        },
    ))
}

struct Writer {
    config: Config,
    file: Option<(std::io::BufWriter<std::fs::File>, PathBuf, u64, Instant)>,
    file_index: u64,
    last_dropped: u64,
    stats: Stats,
    prefix: String,
    shared: Arc<Shared>,
    last_maintenance: Instant,
}
impl Writer {
    fn new(config: Config, shared: Arc<Shared>) -> Self {
        let prefix = format!("runlog-{:013}-{}-", wall_ms(), std::process::id());
        Self {
            config,
            file: None,
            file_index: 0,
            last_dropped: 0,
            stats: Stats::default(),
            prefix,
            shared,
            last_maintenance: Instant::now(),
        }
    }
    fn run(&mut self, rx: mpsc::Receiver<Message>) {
        self.prune();
        let mut open = true;
        while open {
            let first = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(message) => Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    open = false;
                    None
                }
            };
            for message in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
                .take(self.config.queue_capacity)
            {
                match message {
                    Message::Entry(mut entry) => {
                        if entry.diagnostic.as_ref().is_some_and(|value| {
                            serde_json::to_vec(value).map_or(true, |wire| wire.len() > 16 * 1024)
                        }) {
                            self.shared.truncated_diagnostics.fetch_add(1, Ordering::Relaxed);
                            entry.diagnostic = Some(serde_json::json!({
                                "state_sequence": entry.state_sequence,
                                "wal_seq": entry.wal_seq,
                                "diagnostic_oversize": true,
                            }));
                        }
                        self.write_entry(&entry);
                    }
                    Message::Close => open = false,
                }
                if !open {
                    break;
                }
            }
            self.note_drops();
            self.flush();
            if !open || self.last_maintenance.elapsed() >= Duration::from_secs(1) {
                self.last_maintenance = Instant::now();
                if self
                    .file
                    .as_ref()
                    .is_some_and(|(_, _, _, opened)| opened.elapsed() >= Duration::from_secs(1))
                {
                    self.file = None;
                }
                self.prune();
            }
        }
    }
    fn note_drops(&mut self) {
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        if dropped > self.last_dropped {
            let entry = Entry {
                seq: self.shared.seq.fetch_add(1, Ordering::Relaxed),
                mono_ns: self.shared.mono_ns(),
                wall_ms: wall_ms(),
                category: Category::Runlog,
                reason: Reason::RunlogDropped,
                stream: None,
                epoch: None,
                command: None,
                order: None,
                wal_seq: None,
                state_sequence: None,
                values: [
                    (
                        "dropped".to_owned(),
                        i128::from(dropped - self.last_dropped),
                    ),
                    ("dropped_total".to_owned(), i128::from(dropped)),
                ]
                .into_iter()
                .collect(),
                detail: None,
                hash: None,
                diagnostic: None,
            };
            self.last_dropped = dropped;
            self.write_entry(&entry);
        }
    }
    fn write_entry(&mut self, entry: &Entry) {
        let Ok(line) = serde_json::to_string(entry) else {
            self.write_failure();
            return;
        };
        let bytes = line.len() as u64 + 1;
        if bytes > self.config.maximum_file_bytes {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            if entry.category == Category::Fault {
                self.write_failure();
            }
            return;
        }
        let rotate = self.file.as_ref().is_some_and(|(_, _, size, opened)| {
            size.saturating_add(bytes) > self.config.maximum_file_bytes
                || opened.elapsed()
                    >= Duration::from_millis(self.config.maximum_file_age_ms.min(1_000))
        });
        if rotate {
            self.flush();
            self.file = None;
        }
        if self.file.is_none() {
            self.open();
        }
        let Some((file, _, size, _)) = &mut self.file else {
            self.write_failure();
            return;
        };
        if file.write_all(line.as_bytes()).is_ok() && file.write_all(b"\n").is_ok() {
            *size = size.saturating_add(bytes);
            self.stats.written += 1;
        } else {
            self.write_failure();
            self.file = None;
        }
    }
    fn open(&mut self) {
        if !self.prune() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let path = self
            .config
            .directory
            .join(format!("{}{:06}.ndjson", self.prefix, self.file_index));
        self.file_index += 1;
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                self.stats.files += 1;
                self.file = Some((std::io::BufWriter::new(file), path, 0, Instant::now()));
            }
            Err(_) => self.write_failure(),
        }
    }
    fn flush(&mut self) {
        if let Some((file, _, _, _)) = &mut self.file
            && file.flush().is_err()
        {
            self.write_failure();
            self.file = None;
        }
    }
    /// Ordinary debug segments rotate at most each second and expire after
    /// the configured trailing window (one segment of granularity).
    fn prune(&mut self) -> bool {
        let current = self.file.as_ref().map(|(_, p, _, _)| p.clone());
        let Ok(dir) = std::fs::read_dir(&self.config.directory) else {
            self.write_failure();
            return false;
        };
        let age = Duration::from_millis(self.config.maximum_file_age_ms.min(1_000));
        let mut files: Vec<(String, PathBuf, u64, bool, bool)> = dir
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if !name.starts_with("runlog-") || !name.ends_with(".ndjson") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                let own = name.starts_with(&self.prefix);
                let stale = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|e| e >= age);
                let expired = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|e| e >= Duration::from_millis(self.config.debug_window_ms));
                Some((name, e.path(), meta.len(), own || stale, expired))
            })
            .collect();
        files.sort();
        let reserve_floor = self.config.maximum_total_bytes - self.config.maximum_file_bytes;
        let mut total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.2));
        for (_, path, len, removable, expired) in &files {
            if !expired && total <= reserve_floor {
                continue;
            }
            if !removable || Some(path) == current.as_ref() {
                continue;
            }
            if std::fs::remove_file(path).is_ok() {
                total = total.saturating_sub(*len);
            }
        }
        total <= reserve_floor
    }
    fn write_failure(&mut self) {
        self.stats.write_errors += 1;
        self.shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// Log2-bucket latency histogram, flushed as one record per stage per window.
#[derive(Clone)]
struct Histogram {
    buckets: [u64; 64],
    count: u64,
    sum: u128,
    max: u64,
}
impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: [0; 64],
            count: 0,
            sum: 0,
            max: 0,
        }
    }
}
impl Histogram {
    fn record(&mut self, ns: u64) {
        let bucket = 63 - (ns | 1).leading_zeros() as usize;
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.sum = self.sum.saturating_add(u128::from(ns));
        self.max = self.max.max(ns);
    }
    /// Upper bound of the bucket holding quantile q (per mille).
    fn quantile(&self, per_mille: u64) -> u64 {
        let target = (self.count.saturating_mul(per_mille)).div_ceil(1000).max(1);
        let mut seen = 0u64;
        for (i, n) in self.buckets.iter().enumerate() {
            seen = seen.saturating_add(*n);
            if seen >= target {
                return if i >= 63 { u64::MAX } else { (2u64 << i) - 1 }.min(self.max);
            }
        }
        self.max
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    IngressLag,
    SessionApply,
    DriverTick,
    /// Canonical book construction completed (decode→book stage boundary).
    Book,
    /// Posterior (Hawkes + Bayesian) update completed (belief stage boundary).
    Belief,
    /// QVI candidate decision computed (qvi stage boundary).
    QVI,
    /// Proposal finalized (proposal stage boundary).
    Plan,
    /// Admission/readiness gate evaluated (admit stage boundary).
    Admit,
    /// Command durable-before-send gate passed (durable stage boundary).
    Durable,
    /// Command entered actual network send (send stage boundary).
    Send,
    /// Venue ACK received (ack stage boundary).
    Ack,
    /// Venue private event observed (private stage boundary).
    Private,
    /// Order/account reconciled with venue truth (reconciled stage boundary).
    Reconciled,
    /// One write and fsync of the Core journal by its durability worker.
    WalCommit,
    /// Receive → each full-chain mark (`stage_marks::Mark`).
    ReceiveToDecode,
    ReceiveToBook,
    ReceiveToObserve,
    ReceiveToBelief,
    ReceiveToDecide,
    ReceiveToPlan,
    ReceiveToAdmit,
    ReceiveToDurable,
    ReceiveToSend,
    ReceiveToAck,
    ReceiveToPrivate,
    ReceiveToReconciled,
}
impl Stage {
    // Exhaustive at compile time: new stages cannot be silently recorded as
    // IngressLag. Keep indices aligned with STAGES and its Reason labels.
    fn index(self) -> usize {
        match self {
            Self::IngressLag => 0,
            Self::SessionApply => 1,
            Self::DriverTick => 2,
            Self::Book => 3,
            Self::Belief => 4,
            Self::QVI => 5,
            Self::Plan => 6,
            Self::Admit => 7,
            Self::Durable => 8,
            Self::Send => 9,
            Self::Ack => 10,
            Self::Private => 11,
            Self::Reconciled => 12,
            Self::WalCommit => 13,
            Self::ReceiveToDecode => 14,
            Self::ReceiveToBook => 15,
            Self::ReceiveToObserve => 16,
            Self::ReceiveToBelief => 17,
            Self::ReceiveToDecide => 18,
            Self::ReceiveToPlan => 19,
            Self::ReceiveToAdmit => 20,
            Self::ReceiveToDurable => 21,
            Self::ReceiveToSend => 22,
            Self::ReceiveToAck => 23,
            Self::ReceiveToPrivate => 24,
            Self::ReceiveToReconciled => 25,
        }
    }
    /// The latency window of a full-chain mark.
    pub fn of_mark(mark: crate::stage_marks::Mark) -> Self {
        match mark {
            crate::stage_marks::Mark::Decode => Stage::ReceiveToDecode,
            crate::stage_marks::Mark::Book => Stage::ReceiveToBook,
            crate::stage_marks::Mark::Observe => Stage::ReceiveToObserve,
            crate::stage_marks::Mark::Belief => Stage::ReceiveToBelief,
            crate::stage_marks::Mark::Decide => Stage::ReceiveToDecide,
            crate::stage_marks::Mark::Plan => Stage::ReceiveToPlan,
            crate::stage_marks::Mark::Admit => Stage::ReceiveToAdmit,
            crate::stage_marks::Mark::Durable => Stage::ReceiveToDurable,
            crate::stage_marks::Mark::Send => Stage::ReceiveToSend,
            crate::stage_marks::Mark::Ack => Stage::ReceiveToAck,
            crate::stage_marks::Mark::Private => Stage::ReceiveToPrivate,
            crate::stage_marks::Mark::Reconciled => Stage::ReceiveToReconciled,
        }
    }
}
const STAGES: [(Stage, Reason); 26] = [
    (Stage::IngressLag, Reason::LatencyIngressLag),
    (Stage::SessionApply, Reason::LatencySessionApply),
    (Stage::DriverTick, Reason::LatencyDriverTick),
    (Stage::Book, Reason::LatencyBook),
    (Stage::Belief, Reason::LatencyBelief),
    (Stage::QVI, Reason::LatencyDecide),
    (Stage::Plan, Reason::LatencyPlan),
    (Stage::Admit, Reason::LatencyAdmit),
    (Stage::Durable, Reason::LatencyDurable),
    (Stage::Send, Reason::LatencySend),
    (Stage::Ack, Reason::LatencyAck),
    (Stage::Private, Reason::LatencyPrivate),
    (Stage::Reconciled, Reason::LatencyReconciled),
    (Stage::WalCommit, Reason::LatencyWalCommit),
    (Stage::ReceiveToDecode, Reason::LatencyReceiveToDecode),
    (Stage::ReceiveToBook, Reason::LatencyReceiveToBook),
    (Stage::ReceiveToObserve, Reason::LatencyReceiveToObserve),
    (Stage::ReceiveToBelief, Reason::LatencyReceiveToBelief),
    (Stage::ReceiveToDecide, Reason::LatencyReceiveToDecide),
    (Stage::ReceiveToPlan, Reason::LatencyReceiveToPlan),
    (Stage::ReceiveToAdmit, Reason::LatencyReceiveToAdmit),
    (Stage::ReceiveToDurable, Reason::LatencyReceiveToDurable),
    (Stage::ReceiveToSend, Reason::LatencyReceiveToSend),
    (Stage::ReceiveToAck, Reason::LatencyReceiveToAck),
    (Stage::ReceiveToPrivate, Reason::LatencyReceiveToPrivate),
    (
        Stage::ReceiveToReconciled,
        Reason::LatencyReceiveToReconciled,
    ),
];

/// Ingress records drained per loop turn. The largest batch of a window is a
/// lower bound of the queue depth reached in it (bounded by its capacity).
#[derive(Default)]
struct Batches {
    batches: u64,
    records: u64,
    max: u64,
}

/// Process-wide resident-memory high-water mark normalized to bytes.
pub(crate) fn peak_rss_bytes() -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // getrusage initializes the complete record on successful return.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        let peak = u64::try_from(unsafe { usage.assume_init() }.ru_maxrss).ok()?;
        #[cfg(target_os = "linux")]
        return peak.checked_mul(1024);
        #[cfg(target_os = "macos")]
        return Some(peak);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

/// Caller-side stage timing. Allocation-free on record; one record per
/// non-empty stage per window.
pub struct Latency {
    window: Duration,
    started: Instant,
    stages: [Histogram; 26],
    batches: Batches,
    /// Core batch fsync totals and the last reported total.
    fsyncs: u64,
    flushed_fsyncs: u64,
    rates: Rates,
}
/// The separated operational rates: real market/private events applied,
/// decisions taken, decisions with a chosen non-baseline action, decisions
/// ending Unknown, decision refusals, real sends and real fills. Kept apart
/// so a bottleneck is visible where it is, never inferred from one blended
/// counter.
#[derive(Default, Clone, Copy)]
pub struct Rates {
    pub events: u64,
    pub decisions: u64,
    pub chosen: u64,
    pub unknown: u64,
    pub refusals: u64,
    pub sends: u64,
    pub fills: u64,
}
impl Latency {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window: Duration::from_millis(window_ms.max(1)),
            started: Instant::now(),
            stages: Default::default(),
            batches: Batches::default(),
            fsyncs: 0,
            flushed_fsyncs: 0,
            rates: Rates::default(),
        }
    }
    /// Adds this window's operational counts.
    pub fn record_rates(&mut self, delta: Rates) {
        let r = &mut self.rates;
        r.events = r.events.saturating_add(delta.events);
        r.decisions = r.decisions.saturating_add(delta.decisions);
        r.chosen = r.chosen.saturating_add(delta.chosen);
        r.unknown = r.unknown.saturating_add(delta.unknown);
        r.refusals = r.refusals.saturating_add(delta.refusals);
        r.sends = r.sends.saturating_add(delta.sends);
        r.fills = r.fills.saturating_add(delta.fills);
    }
    /// The Core WAL batch fsync total (`Journal::fsyncs`).
    pub fn record_fsyncs(&mut self, core: u64) {
        self.fsyncs = core;
    }
    /// Records one loop turn that drained `records` ingress records; idle
    /// turns (none drained) are not counted.
    pub fn record_batch(&mut self, records: usize) {
        if records == 0 {
            return;
        }
        let records = records as u64;
        let b = &mut self.batches;
        b.batches = b.batches.saturating_add(1);
        b.records = b.records.saturating_add(records);
        b.max = b.max.max(records);
    }
    pub fn record(&mut self, stage: Stage, ns: u64) {
        let i = stage.index();
        self.stages[i].record(ns);
    }
    pub fn record_since(&mut self, stage: Stage, since: Instant) {
        self.record(
            stage,
            u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
    }
    pub fn flush_if_due(&mut self, log: &RunLog) {
        if self.started.elapsed() >= self.window {
            self.flush(log);
        }
    }
    pub fn flush(&mut self, log: &RunLog) {
        for (i, (_, reason)) in STAGES.iter().enumerate() {
            let h = std::mem::take(&mut self.stages[i]);
            if h.count == 0 {
                continue;
            }
            log.emit(
                Event::new(Category::Latency, *reason)
                    .value("count", h.count)
                    .value("max_ns", h.max)
                    .value("p50_ns", h.quantile(500))
                    .value("p95_ns", h.quantile(950))
                    .value("quantiles_are_bucket_upper_bounds", 1)
                    .value("p99_ns", h.quantile(990))
                    .value("p999_ns", h.quantile(999))
                    .value("sum_ns", i128::try_from(h.sum).unwrap_or(i128::MAX)),
            );
        }
        let b = std::mem::take(&mut self.batches);
        if b.batches > 0 {
            log.emit(
                Event::new(Category::Latency, Reason::IngressBatch)
                    .value("batches", b.batches)
                    .value("records", b.records)
                    .value("max", b.max)
                    .value(
                        "core_fsyncs",
                        self.fsyncs.saturating_sub(self.flushed_fsyncs),
                    ),
            );
            self.flushed_fsyncs = self.fsyncs;
        }
        let r = std::mem::take(&mut self.rates);
        let seconds = self.started.elapsed().as_secs_f64().max(1e-9);
        let per = |n: u64| n as f64 / seconds;
        log.emit(
            Event::new(Category::Latency, Reason::OperationalRates)
                .value("window_ms", (seconds * 1e3) as u64)
                .value("events", r.events)
                .value("decisions", r.decisions)
                .value("chosen", r.chosen)
                .value("unknown", r.unknown)
                .value("refusals", r.refusals)
                .value("sends", r.sends)
                .value("fills", r.fills)
                .value("events_per_s_milli", (per(r.events) * 1e3) as u64)
                .value("decisions_per_s_milli", (per(r.decisions) * 1e3) as u64)
                .value("chosen_per_s_milli", (per(r.chosen) * 1e3) as u64)
                .value("sends_per_s_milli", (per(r.sends) * 1e3) as u64)
                .value("fills_per_s_milli", (per(r.fills) * 1e3) as u64),
        );
        self.started = Instant::now();
    }
}

/// Diffs committed engine state into change records: halts (Trip), book
/// validity, per-feed health, the first quoting blocker and recovery reports.
/// Records a diagnostic fault on a new halt or reconciliation mismatch.
#[derive(Default)]
pub struct Watch {
    started: bool,
    sequence: u64,
    last_check: Option<Instant>,
    halted: std::collections::BTreeSet<String>,
    book_invalid: Option<String>,
    feeds: [Option<mm_core::health::FeedStatus>; 6],
    gate: Option<Reason>,
    decision_ns: Option<u64>,
    recovery: Option<(u64, usize)>,
}
fn gate_of(state: &mm_core::engine::State, now_ns: u64) -> (Reason, Option<&str>) {
    if let Some(h) = state.halted.iter().next() {
        return (Reason::GateBlockedHalted, Some(h));
    }
    if let Some(f) = &state.model_fault {
        return (Reason::GateBlockedModelFault, Some(f));
    }
    if let Some(r) = &state.model_unavailable {
        return (Reason::GateBlockedModelUnavailable, Some(r));
    }
    if let Some(r) = &state.book.invalid {
        return (Reason::GateBlockedBook, Some(r));
    }
    if state
        .system_health
        .as_ref()
        .is_none_or(|h| !h.book.is_usable(now_ns))
    {
        return (Reason::GateBlockedBook, Some("book feed not usable"));
    }
    if state.health.is_none() {
        return (Reason::GateBlockedAccount, None);
    }
    if state
        .model
        .as_ref()
        .is_none_or(|m| m.expires_ns <= now_ns)
        || state.control.is_none()
    {
        return (Reason::GateBlockedNoStrategy, None);
    }
    if state.requests.budget.blocked_until_ms > wall_ms() {
        return (Reason::GateBlockedRequestCooldown, None);
    }
    (Reason::GateOpen, None)
}
impl Watch {
    pub fn observe(&mut self, log: &RunLog, state: &mm_core::engine::State, now_ns: u64) {
        if !log.enabled() {
            return;
        }
        // Event-driven, plus a slow re-check for time-based expiry.
        let due = self
            .last_check
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(100));
        if self.started && state.sequence == self.sequence && !due {
            return;
        }
        self.last_check = Some(Instant::now());
        let first = !self.started;
        self.started = true;
        self.sequence = state.sequence;
        let seq = state.sequence;

        if state.halted != self.halted {
            let mut incident = None;
            for halt in state.halted.difference(&self.halted) {
                let reason = Reason::from_halt(halt);
                let mut event = Event::new(Category::Trip, reason).state_sequence(seq);
                if reason == Reason::HaltOther || first {
                    event = event.detail(halt);
                }
                if first {
                    event = event.value("initial", 1);
                }
                log.emit(event);
                if !first && incident.is_none() {
                    incident = Some((reason, halt.clone()));
                }
            }
            for halt in self.halted.difference(&state.halted) {
                log.emit(
                    Event::new(Category::Trip, Reason::HaltCleared)
                        .state_sequence(seq)
                        .detail(halt),
                );
            }
            self.halted = state.halted.clone();
            if let Some((reason, halt)) = incident {
                log.fault(reason, Some(&halt), state);
            }
        }
        if state.book.invalid != self.book_invalid {
            let event = match &state.book.invalid {
                Some(r) => Event::new(Category::Book, Reason::BookInvalid).detail(r),
                None => Event::new(Category::Book, Reason::BookRestored),
            };
            log.emit(event.state_sequence(seq));
            self.book_invalid = state.book.invalid.clone();
        }
        if let Some(h) = &state.system_health {
            let feeds = [
                ("book", &h.book),
                ("trade", &h.trade),
                ("reference", &h.reference),
                ("private", &h.private),
                ("account", &h.account),
                ("model", &h.model),
            ];
            for (i, (name, feed)) in feeds.iter().enumerate() {
                if self.feeds[i] != Some(feed.status) {
                    use mm_core::health::FeedStatus as F;
                    let reason = match feed.status {
                        F::Healthy => Reason::FeedHealthy,
                        F::Stale => Reason::FeedStale,
                        F::Invalid => Reason::FeedInvalid,
                        F::Missing => Reason::FeedMissing,
                    };
                    let mut event = Event::new(Category::Feed, reason).source(name).state_sequence(seq);
                    if let Some(r) = &feed.reason {
                        event = event.detail(r);
                    }
                    log.emit(event);
                    self.feeds[i] = Some(feed.status);
                }
            }
        }
        let (gate, why) = gate_of(state, now_ns);
        if self.gate != Some(gate) {
            let mut event = Event::new(Category::Gate, gate).state_sequence(seq);
            if let Some(why) = why {
                event = event.detail(why);
            }
            log.emit(event);
            self.gate = Some(gate);
        }
        if let Some(record) = &state.last_decision
            && self.decision_ns != Some(record.decision.now_ns)
            && let mm_core::control::select::Choice::Unknown(reason) = &record.decision.choice
        {
            log.emit(
                Event::new(Category::Model, Reason::DecisionTaken)
                    .state_sequence(seq)
                    .hash(&record.decision.basis_sha256)
                    .detail(&format!("unknown: {reason}")),
            );
            self.decision_ns = Some(record.decision.now_ns);
        }
        let recovery = state
            .recovery
            .as_ref()
            .map(|r| (r.completed_ns, r.issues.len()));
        if recovery != self.recovery {
            if let Some(r) = &state.recovery
                && !r.issues.is_empty()
            {
                let detail = r.issues.first().map(String::as_str).unwrap_or_default();
                log.emit(
                    Event::new(Category::Recovery, Reason::RecoveryMismatch)
                        .state_sequence(seq)
                        .value("issues", r.issues.len() as u64)
                        .detail(detail),
                );
                if !first {
                    log.fault(Reason::RecoveryMismatch, Some(detail), state);
                }
            }
            self.recovery = recovery;
        }
    }
}

/// Opens the run log, or returns a disabled one. A run log that cannot start
/// must not stop the service, so the error only goes to stderr.
pub fn open(
    config: Option<&Config>,
    origin: Instant,
    base_ns: u64,
    config_hash: &str,
    values: &[(&'static str, i128)],
) -> (RunLog, Option<Guard>) {
    let Some(config) = config else {
        return (RunLog::disabled(), None);
    };
    match start(config, origin, base_ns) {
        Ok((log, guard)) => {
            let mut event = Event::new(Category::Process, Reason::ProcessStart)
                .hash(config_hash)
                .value("pid", std::process::id())
                .detail(env!("CARGO_PKG_VERSION"));
            for (name, value) in values {
                event = event.value(name, *value);
            }
            log.emit(event);
            (log, Some(guard))
        }
        Err(reason) => {
            eprintln!("run log disabled: {}", redact(&reason));
            (RunLog::disabled(), None)
        }
    }
}

/// Records the exit cause, logs a fault on an unclean stop, and
/// closes the writer within a bounded wait.
pub fn exit(
    log: &RunLog,
    guard: Option<Guard>,
    outcome: Result<bool, &str>,
    state: &mm_core::engine::State,
) {
    let (reason, detail) = match outcome {
        Ok(true) => (Reason::ProcessExitClean, None),
        Ok(false) => (Reason::ProcessExitUnclean, None),
        Err(e) => (Reason::ProcessExitError, Some(e)),
    };
    let mut event = Event::new(Category::Process, reason)
        .state_sequence(state.sequence)
        .value("dropped_total", log.dropped());
    if let Some(detail) = detail {
        event = event.detail(detail);
    }
    log.emit(event);
    if reason != Reason::ProcessExitClean {
        log.fault(reason, detail, state);
    }
    if let Some(guard) = guard {
        if guard.finish(Duration::from_secs(2)).is_none() {
            eprintln!("run log final flush is unverified");
        }
    }
}

/// Connection lifecycle from stream records: first record of a new epoch is
/// `connection_ready`; a disconnect record is classified by its reason.
#[derive(Default)]
pub struct Connections {
    epochs: [Option<u32>; 2],
}
impl Connections {
    pub fn record(&mut self, log: &RunLog, record: &crate::stream::Record) {
        if !log.enabled() {
            return;
        }
        let private = record.kind.starts_with("private");
        let slot = usize::from(private);
        if matches!(record.kind.as_str(), "disconnect" | "private_disconnect") {
            let reason = record
                .payload
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or_default();
            log.emit(
                Event::new(Category::Connection, Reason::from_disconnect(reason))
                    .stream(private)
                    .epoch(record.connection.into())
                    .detail(reason),
            );
            self.epochs[slot] = None;
        } else if self.epochs[slot] != Some(record.connection) {
            log.emit(
                Event::new(Category::Connection, Reason::ConnectionReady)
                    .stream(private)
                    .epoch(record.connection.into())
                    .detail(&record.kind),
            );
            self.epochs[slot] = Some(record.connection);
        }
    }
}

/// Logs completed transport outcomes and rejected or unknown commands.
pub fn note_step(log: &RunLog, step: &crate::session::Step, state: &mm_core::engine::State) {
    use mm_core::engine::CommandStatus as S;
    let crate::session::Step::Sent(outcome) = step else {
        return;
    };
    let intent = state.commands.get(&outcome.command_id);
    let ack = outcome.response.as_ref().is_some_and(|response| {
        intent.and_then(|intent| intent.receipt.as_ref()).is_some_and(|receipt| {
            receipt.outcome.confirms_command() && receipt.evidence == response.evidence_hash
        })
    });
    log.emit(Event::new(Category::Command, Reason::CommandDispatchFinished)
        .command(outcome.command_id)
        .state_sequence(state.sequence)
        .value("transport_started", u8::from(outcome.sent))
        .value("exchange_ack", u8::from(ack)));
    let Some(intent) = intent else {
        return;
    };
    let reason = match intent.status {
        S::Rejected => Reason::CommandRejected,
        S::Unknown => Reason::CommandUnknown,
        _ => return,
    };
    let mut event = Event::new(Category::Command, reason)
        .command(outcome.command_id)
        .state_sequence(state.sequence)
        .value("sent", u8::from(outcome.sent));
    if let Some(why) = &outcome.uncertainty {
        event = event.detail(why);
    }
    log.emit(event);
}
