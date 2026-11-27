//! Discardable diagnostics run log and incident snapshots.
//!
//! Answers "why did it reconnect / not quote / stop". The WALs remain the
//! source for accounting and recovery. Discardable debug emitters only
//! try_send into a bounded queue; file I/O runs on a separate writer. Durable
//! incident failures latch a counter so the reactor can suspend new risk.
pub mod incident_archive;

use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub struct IncidentUsage {
    pub snapshots: usize,
    pub bytes: u64,
}

impl IncidentUsage {
    /// Measure the same files charged against the writer's incident limits.
    pub fn add_entry(&mut self, entry: &std::fs::DirEntry) -> std::io::Result<()> {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let snapshot = name.starts_with("incident-") && name.ends_with(".json");
        let sidecar = name.starts_with("incident-") && name.ends_with(".json.after.ndjson");
        let temporary = name.starts_with(".incident-") && name.ends_with(".json.tmp");
        if snapshot || sidecar || temporary {
            let bytes = match entry.metadata() {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            self.snapshots = self.snapshots.saturating_add(usize::from(snapshot));
            self.bytes = self.bytes.saturating_add(bytes);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub directory: PathBuf,
    #[serde(default = "d_file_bytes")]
    pub maximum_file_bytes: u64,
    #[serde(default = "d_file_age")]
    pub maximum_file_age_ms: u64,
    /// Ordinary debug retention, separate from durable incidents and learning.
    #[serde(default = "d_window")]
    pub debug_window_ms: u64,
    #[serde(default = "d_total_bytes")]
    pub maximum_total_bytes: u64,
    #[serde(default = "d_queue")]
    pub queue_capacity: usize,
    /// Incident snapshots keep records from this trailing window.
    #[serde(default = "d_window")]
    pub incident_window_ms: u64,
    #[serde(default = "d_ring")]
    pub maximum_incident_records: usize,
    #[serde(default = "d_incidents")]
    pub maximum_incident_files: usize,
    /// Combined size of incident snapshots and their after-window files.
    #[serde(default = "d_incident_bytes")]
    pub maximum_incident_bytes: u64,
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
fn d_ring() -> usize {
    20_000
}
fn d_incident_bytes() -> u64 {
    320 << 20
}
fn d_incidents() -> usize {
    32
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
            incident_window_ms: d_window(),
            maximum_incident_records: d_ring(),
            maximum_incident_files: d_incidents(),
            maximum_incident_bytes: d_incident_bytes(),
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
            || self.incident_window_ms == 0
            || self.maximum_incident_records == 0
            || self.maximum_incident_files == 0
            || self.maximum_incident_bytes < self.maximum_file_bytes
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
    Recovery,
    Latency,
    Runlog,
    /// Core checkpoints, archiving and archive retention.
    Wal,
    Model,
}

/// Stable reason codes. Renaming a variant breaks log consumers; add instead.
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
    CommandDefinitivelyRejected,
    CommandUnknown,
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
    LatencyEvidenceAppend,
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
    /// QVI candidate decision computed (qvi boundary).
    LatencyQvi,
    /// Proposal finalized (proposal boundary).
    LatencyProposal,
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
    // Added with core checkpoints and archive retention.
    CoreCheckpoint,
    CoreCheckpointFailed,
    ResumeCheckpoint,
    CheckpointRejected,
    ArchivePruned,
    ArchivePruneFailed,
    /// A no-send QVI candidate evaluated from the currently visible evidence.
    DecisionShadowEvaluated,
    DecisionShadowDetail,
    DecisionShadowComputeDeadline,
    DecisionShadowFault,
    ActionEconomicWait,
    ActionModelUnavailable,
    ActionOutOfDomain,
    ActionAuthorizationDenied,
    ActionProtectiveRequired,
    // Added with the emergency exit before a fatal stop.
    StopExitSettled,
    StopExitTimedOut,
    StopExitFailed,
    // Added with checkpoint hygiene.
    CheckpointQuarantined,
    CheckpointTemporaryRemoved,
    ArchiveAlreadyArchived,
    ArchiveNameConflict,
    // Added with the clean-stop handling of a resume.
    ResumeAfterCleanStop,
    ResumeAfterUncleanStop,
    // Added with clock jump detection.
    ClockJump,
    // Added with the archive retention guard and compression hook.
    ArchivePruneWithheld,
    ArchiveCompressed,
    ArchiveCompressFailed,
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
    LatencyReceiveToQvi,
    LatencyReceiveToProposal,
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
    (
        Reason::CommandDefinitivelyRejected,
        "command_definitively_rejected",
    ),
    (Reason::CommandUnknown, "command_unknown"),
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
    (Reason::LatencyEvidenceAppend, "latency_evidence_append"),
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
    (Reason::LatencyQvi, "latency_qvi"),
    (Reason::LatencyProposal, "latency_proposal"),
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
    (Reason::ArchivePruned, "archive_pruned"),
    (Reason::ArchivePruneFailed, "archive_prune_failed"),
    (Reason::DecisionShadowEvaluated, "decision_shadow_evaluated"),
    (Reason::DecisionShadowDetail, "decision_shadow_detail"),
    (Reason::DecisionShadowComputeDeadline, "decision_shadow_compute_deadline"),
    (Reason::DecisionShadowFault, "decision_shadow_fault"),
    (Reason::ActionEconomicWait, "action_economic_wait"),
    (Reason::ActionModelUnavailable, "action_model_unavailable"),
    (Reason::ActionOutOfDomain, "action_out_of_domain"),
    (
        Reason::ActionAuthorizationDenied,
        "action_authorization_denied",
    ),
    (
        Reason::ActionProtectiveRequired,
        "action_protective_required",
    ),
    (Reason::StopExitSettled, "stop_exit_settled"),
    (Reason::StopExitTimedOut, "stop_exit_timed_out"),
    (Reason::StopExitFailed, "stop_exit_failed"),
    (Reason::CheckpointQuarantined, "checkpoint_quarantined"),
    (
        Reason::CheckpointTemporaryRemoved,
        "checkpoint_temporary_removed",
    ),
    (Reason::ArchiveAlreadyArchived, "archive_already_archived"),
    (Reason::ArchiveNameConflict, "archive_name_conflict"),
    (Reason::ResumeAfterCleanStop, "resume_after_clean_stop"),
    (Reason::ResumeAfterUncleanStop, "resume_after_unclean_stop"),
    (Reason::ClockJump, "clock_jump"),
    (Reason::ArchivePruneWithheld, "archive_prune_withheld"),
    (Reason::ArchiveCompressed, "archive_compressed"),
    (Reason::ArchiveCompressFailed, "archive_compress_failed"),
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
    (Reason::LatencyReceiveToQvi, "latency_receive_to_qvi"),
    (
        Reason::LatencyReceiveToProposal,
        "latency_receive_to_proposal",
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
                Reason::DecisionShadowEvaluated
                    | Reason::DecisionShadowDetail
                    | Reason::DecisionShadowComputeDeadline
                    | Reason::DecisionShadowFault
                    | Reason::ActionEconomicWait
                    | Reason::ActionModelUnavailable
                    | Reason::ActionOutOfDomain
                    | Reason::ActionAuthorizationDenied
                    | Reason::ActionProtectiveRequired
            )
        {
            if diagnostic_fits(&value) {
                self.diagnostic = Some(value);
            }
        }
        self
    }
}

pub(crate) fn diagnostic_fits(value: &serde_json::Value) -> bool {
    serde_json::to_vec(value).is_ok_and(|encoded| encoded.len() <= 16 * 1024)
}

/// Key state copied into an incident file. No secrets or account identifiers.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Summary {
    pub wal_sequence: u64,
    pub clock_ns: u64,
    pub position: i64,
    pub halted: Vec<String>,
    pub book_invalid: Option<String>,
    pub account_health: bool,
    pub model_fault: Option<String>,
    /// Recoverable model outage (no new risk, not a halt) and its count.
    pub model_unavailable: Option<String>,
    pub model_outages: u64,
    pub open_orders: u64,
    pub pending_commands: u64,
    pub unknown_commands: u64,
    pub recovery_completed_ns: Option<u64>,
    pub recovery_issues: Vec<String>,
}
impl Summary {
    pub fn of(state: &mm_core::engine::State) -> Self {
        use mm_core::engine::CommandStatus as S;
        let pending = |s: &S| matches!(s, S::Prepared | S::Waiting | S::Attempted | S::Unknown);
        Self {
            wal_sequence: state.sequence,
            clock_ns: state.clock_ns,
            position: state.ledger.position,
            halted: state.halted.iter().map(|h| redact(h)).collect(),
            book_invalid: state.book.invalid.as_deref().map(redact),
            account_health: state.health.is_some(),
            model_fault: state.model_fault.as_deref().map(redact),
            model_unavailable: state.model_unavailable.as_deref().map(redact),
            model_outages: state.model_outages,
            open_orders: state.orders.values().filter(|o| !o.order.terminal).count() as u64,
            pending_commands: state
                .commands
                .values()
                .filter(|c| pending(&c.status))
                .count() as u64,
            unknown_commands: state
                .commands
                .values()
                .filter(|c| c.status == S::Unknown)
                .count() as u64,
            recovery_completed_ns: state.recovery.as_ref().map(|r| r.completed_ns),
            recovery_issues: state
                .recovery
                .as_ref()
                .map(|r| r.issues.iter().take(32).map(|i| redact(i)).collect())
                .unwrap_or_default(),
        }
    }
}

struct IncidentRequest {
    trigger: Reason,
    detail: Option<String>,
    mono_ns: u64,
    wall_ms: u64,
    summary: Summary,
}
enum Message {
    Entry(Box<Entry>),
    Incident(Box<IncidentRequest>),
    Close,
}
/// State shared by emitters and the writer. It holds no sender, so the
/// writer's reference never keeps the channel open.
struct Shared {
    seq: AtomicU64,
    dropped: AtomicU64,
    persistence_errors: AtomicU64,
    // Incidents that did not fit the queue; the writer takes them after draining.
    overflow: Mutex<Vec<IncidentRequest>>,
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
    /// Durable incident failures require new-risk suspension by the reactor.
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
            }
            Err(TrySendError::Disconnected(_)) => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                // A dead writer cannot preserve the next incident either.
                shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    /// Requests an atomic incident file with the recent ring and `summary`.
    pub fn incident(&self, trigger: Reason, detail: Option<&str>, summary: Summary) {
        let Some((tx, shared)) = &self.inner else {
            return;
        };
        let request = IncidentRequest {
            trigger,
            detail: detail.map(redact),
            mono_ns: shared.mono_ns(),
            wall_ms: wall_ms(),
            summary,
        };
        match tx.try_send(Message::Incident(Box::new(request))) {
            Ok(()) => {}
            Err(TrySendError::Full(Message::Incident(request))) => {
                // Never wait on the trading thread: try_lock, bounded backlog.
                if let Ok(mut overflow) = shared.overflow.try_lock()
                    && overflow.len() < 4
                {
                    overflow.push(*request);
                    return;
                }
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Process metadata written into each incident file.
#[derive(Debug, Clone, Serialize)]
pub struct Meta {
    pub version: &'static str,
    pub config_hash: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: u64,
    pub write_errors: u64,
    pub incidents: u64,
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

/// Starts the writer thread. Failure disables durable incident capture;
/// callers must withhold new risk while preserving protective operations.
pub fn start(
    config: &Config,
    origin: Instant,
    base_ns: u64,
    meta: Meta,
) -> crate::Result<(RunLog, Guard)> {
    config.validate()?;
    std::fs::create_dir_all(&config.directory).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::sync_channel(config.queue_capacity);
    let shared = Arc::new(Shared {
        seq: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        persistence_errors: AtomicU64::new(0),
        overflow: Mutex::new(Vec::new()),
        origin,
        base_ns,
    });
    let (done_tx, done) = mpsc::sync_channel(1);
    let mut writer = Writer::new(config.clone(), meta, shared.clone());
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

struct AfterIncident {
    file: std::fs::File,
    trigger_ns: u64,
    until_ns: u64,
    records: usize,
    bytes: u64,
}
struct Writer {
    config: Config,
    meta: Meta,
    file: Option<(std::io::BufWriter<std::fs::File>, PathBuf, u64, Instant)>,
    file_index: u64,
    ring: VecDeque<(u64, String)>,
    ring_bytes: u64,
    last_dropped: u64,
    stats: Stats,
    prefix: String,
    shared: Arc<Shared>,
    // Last written incident per trigger, to coalesce repeats (e.g. emergency rounds).
    last_incident: Vec<(Reason, Instant)>,
    suppressed: u64,
    last_maintenance: Instant,
    after_incidents: Vec<AfterIncident>,
}
impl Writer {
    fn new(config: Config, meta: Meta, shared: Arc<Shared>) -> Self {
        let prefix = format!("runlog-{:013}-{}-", wall_ms(), meta.pid);
        Self {
            config,
            meta,
            file: None,
            file_index: 0,
            ring: VecDeque::new(),
            ring_bytes: 0,
            last_dropped: 0,
            stats: Stats::default(),
            prefix,
            shared,
            last_incident: Vec::new(),
            suppressed: 0,
            last_maintenance: Instant::now(),
            after_incidents: Vec::new(),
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
                    Message::Entry(entry) => self.write_entry(&entry),
                    Message::Incident(request) => self.write_incident(*request),
                    Message::Close => open = false,
                }
                if !open {
                    break;
                }
            }
            let overflow = self
                .shared
                .overflow
                .lock()
                .map(|mut o| std::mem::take(&mut *o))
                .unwrap_or_default();
            for request in overflow {
                self.write_incident(request);
            }
            self.note_drops();
            self.flush();
            if !open || self.last_maintenance.elapsed() >= Duration::from_secs(1) {
                self.last_maintenance = Instant::now();
                self.maintain_after_incidents(!open);
                if self
                    .file
                    .as_ref()
                    .is_some_and(|(_, _, _, opened)| opened.elapsed() >= Duration::from_secs(1))
                {
                    self.file = None;
                }
                self.prune();
                let cutoff = self
                    .shared
                    .mono_ns()
                    .saturating_sub(self.config.incident_window_ms.saturating_mul(1_000_000));
                while self.ring.front().is_some_and(|(time, _)| *time < cutoff) {
                    if let Some((_, line)) = self.ring.pop_front() {
                        self.ring_bytes = self.ring_bytes.saturating_sub(line.len() as u64 + 1);
                    }
                }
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
            self.stats.write_errors += 1;
            return;
        };
        self.capture_after_incidents(entry.mono_ns, &line);
        self.remember(entry.mono_ns, line.clone());
        let bytes = line.len() as u64 + 1;
        if bytes > self.config.maximum_file_bytes {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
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
            self.stats.write_errors += 1;
            return;
        };
        if file.write_all(line.as_bytes()).is_ok() && file.write_all(b"\n").is_ok() {
            *size = size.saturating_add(bytes);
            self.stats.written += 1;
        } else {
            self.stats.write_errors += 1;
            self.file = None;
        }
    }
    fn remember(&mut self, mono_ns: u64, line: String) {
        self.ring_bytes = self.ring_bytes.saturating_add(line.len() as u64 + 1);
        self.ring.push_back((mono_ns, line));
        let horizon =
            mono_ns.saturating_sub(self.config.incident_window_ms.saturating_mul(1_000_000));
        while self.ring.len() > self.config.maximum_incident_records
            || self.ring_bytes > self.config.maximum_file_bytes
            || self.ring.front().is_some_and(|(w, _)| *w < horizon)
        {
            if let Some((_, line)) = self.ring.pop_front() {
                self.ring_bytes = self.ring_bytes.saturating_sub(line.len() as u64 + 1);
            }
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
            Err(_) => self.stats.write_errors += 1,
        }
    }
    fn flush(&mut self) {
        if let Some((file, _, _, _)) = &mut self.file
            && file.flush().is_err()
        {
            self.stats.write_errors += 1;
            self.file = None;
        }
    }
    /// Ordinary debug segments rotate at most each second and expire after
    /// the configured trailing window (one segment of granularity). Incident
    /// and learning files are excluded from this discardable byte/time cap.
    fn prune(&mut self) -> bool {
        let current = self.file.as_ref().map(|(_, p, _, _)| p.clone());
        let Ok(dir) = std::fs::read_dir(&self.config.directory) else {
            self.stats.write_errors += 1;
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
    fn incident_failure(&mut self) {
        self.stats.write_errors += 1;
        self.shared
            .persistence_errors
            .fetch_add(1, Ordering::Relaxed);
    }
    fn close_after_incident(&mut self, mut after: AfterIncident, status: &str) {
        let footer = serde_json::json!({
            "kind":"incident_after_closed", "status":status,
            "observed_until_ns":self.shared.mono_ns(),
            "requested_until_ns":after.until_ns,"records":after.records,
        });
        let result = serde_json::to_vec(&footer)
            .map_err(std::io::Error::other)
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                after.file.write_all(&bytes)?;
                after.file.sync_all()
            });
        if result.is_err() {
            self.incident_failure();
        }
    }
    fn capture_after_incidents(&mut self, mono_ns: u64, line: &str) {
        for mut after in std::mem::take(&mut self.after_incidents) {
            if mono_ns > after.until_ns {
                self.close_after_incident(after, "window_elapsed");
                continue;
            }
            if mono_ns < after.trigger_ns {
                self.after_incidents.push(after);
                continue;
            }
            let bytes = line.len() as u64 + 1;
            // Reserve space for the final status record. Capacity cannot
            // silently turn an incomplete incident into a complete bundle.
            if after.records >= self.config.maximum_incident_records
                || after.bytes.saturating_add(bytes).saturating_add(512)
                    > self.config.maximum_file_bytes
            {
                self.close_after_incident(after, "capacity_exceeded");
                self.incident_failure();
                continue;
            }
            if after.file.write_all(line.as_bytes()).is_err()
                || after.file.write_all(b"\n").is_err()
            {
                self.incident_failure();
                continue;
            }
            after.records += 1;
            after.bytes += bytes;
            self.after_incidents.push(after);
        }
    }
    fn maintain_after_incidents(&mut self, closing: bool) {
        let now = self.shared.mono_ns();
        for after in std::mem::take(&mut self.after_incidents) {
            if closing || now >= after.until_ns {
                self.close_after_incident(
                    after,
                    if closing {
                        "process_exit_available_window_only"
                    } else {
                        "window_elapsed"
                    },
                );
            } else if after.file.sync_data().is_err() {
                self.incident_failure();
            } else {
                self.after_incidents.push(after);
            }
        }
    }
    fn write_incident(&mut self, request: IncidentRequest) {
        // Repeats of one trigger within a sixth of the window add nothing the
        // next file will not hold; they are counted instead.
        let quiet = Duration::from_millis((self.config.incident_window_ms / 6).max(1));
        if let Some((_, at)) = self
            .last_incident
            .iter()
            .find(|(r, _)| *r == request.trigger)
            && at.elapsed() < quiet
        {
            self.suppressed += 1;
            return;
        }
        // Unresolved incidents are evidence: reaching capacity must never
        // delete the oldest one. A separate operator archive can free space.
        let usage = std::fs::read_dir(&self.config.directory).and_then(|entries| {
            let mut usage = IncidentUsage::default();
            for entry in entries {
                usage.add_entry(&entry?)?;
            }
            Ok(usage)
        });
        let Ok(usage) = usage else {
            self.incident_failure();
            return;
        };
        if usage.snapshots >= self.config.maximum_incident_files {
            self.incident_failure();
            return;
        }
        self.flush();
        let name = format!(
            "incident-{:013}-{}-{}-{:04}.json",
            request.wall_ms, self.meta.pid, self.shared.base_ns, self.stats.incidents
        );
        let after_name = format!("{name}.after.ndjson");
        let until_ns = request
            .mono_ns
            .saturating_add(self.config.incident_window_ms.saturating_mul(1_000_000));
        let mut body = Vec::new();
        let header = serde_json::json!({
            "format": "runlog-incident-v1",
            "incident_id": name,
            "severity": "error",
            "trigger": request.trigger,
            "source_fact_ids": {"status":"see records source/epoch/hash/wal_seq"},
            "model_id":null,"posterior_id":null,"value_id":null,"risk_id":null,
            "before": {"status":"frozen available records; bounded by bytes and count",
                "requested_window_ms":self.config.incident_window_ms,
                "maximum_records":self.config.maximum_incident_records,
                "maximum_record_bytes":self.config.maximum_file_bytes},
            "after": {"file":after_name,"requested_until_ns":until_ns,
                "status":"closure is authoritative only in the sidecar footer; absence is Unknown"},
            "predicted_vs_observed":null,
            "latency": {"status":"available stage histogram records; bucket upper bounds"},
            "unknowns":["root cause unconfirmed","unprovided model/posterior/value/risk identities",
                "unobserved exchange effects","post-window availability until sidecar closure"],
            "suspected_layer":null,
            "safe_action":"NotVerified: inspect Core WAL and independent protection",
            "repair_hint":"reconcile the first divergent durable fact before resuming new risk",
            "detail": request.detail,
            "mono_ns": request.mono_ns,
            "wall_ms": request.wall_ms,
            "version": self.meta.version,
            "config_hash": self.meta.config_hash,
            "pid": self.meta.pid,
            "dropped_total": self.shared.dropped.load(Ordering::Relaxed),
            "suppressed_incidents": self.suppressed,
            "summary": request.summary,
        });
        let Ok(header) = serde_json::to_vec(&header) else {
            self.stats.write_errors += 1;
            self.shared
                .persistence_errors
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Splice the ring (already-serialized lines) into the header object.
        body.extend_from_slice(&header[..header.len() - 1]);
        body.extend_from_slice(b",\"records\":[");
        for (i, (_, line)) in self.ring.iter().enumerate() {
            if i > 0 {
                body.push(b',');
            }
            body.extend_from_slice(line.as_bytes());
        }
        body.extend_from_slice(b"]}\n");
        // Reserve the unwritten part of each open sidecar, including the
        // one for this snapshot. Existing incidents are never evicted.
        let after_reserve = self.after_incidents.iter().fold(
            self.config.maximum_file_bytes,
            |reserve, after| reserve.saturating_add(self.config.maximum_file_bytes.saturating_sub(after.bytes)),
        );
        if usage.bytes.saturating_add(body.len() as u64).saturating_add(after_reserve)
            > self.config.maximum_incident_bytes
        {
            self.incident_failure();
            return;
        }
        match write_atomic(&self.config.directory, &name, &body) {
            Ok(()) => {
                self.stats.incidents += 1;
                self.last_incident.retain(|(r, _)| *r != request.trigger);
                self.last_incident.push((request.trigger, Instant::now()));
                use std::os::unix::fs::OpenOptionsExt;
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(self.config.directory.join(after_name))
                    .and_then(|file| {
                        file.sync_all()?;
                        std::fs::File::open(&self.config.directory)?.sync_all()?;
                        Ok(file)
                    }) {
                    Ok(file) => self.after_incidents.push(AfterIncident {
                        file,
                        trigger_ns: request.mono_ns,
                        until_ns,
                        records: 0,
                        bytes: 0,
                    }),
                    Err(_) => self.incident_failure(),
                }
            }
            Err(_) => {
                self.stats.write_errors += 1;
                self.shared
                    .persistence_errors
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Write and fsync a temp file, publish without overwriting any existing
/// incident, and fsync directory metadata. Readers see a complete snapshot.
fn write_atomic(dir: &Path, name: &str, body: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let temp = dir.join(format!(".{name}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(body)?;
    file.sync_all()?;
    drop(file);
    std::fs::hard_link(&temp, dir.join(name))?;
    std::fs::File::open(dir)?.sync_all()?;
    std::fs::remove_file(&temp)?;
    std::fs::File::open(dir)?.sync_all()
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
    EvidenceAppend,
    SessionApply,
    DriverTick,
    /// Canonical book construction completed (decode→book stage boundary).
    Book,
    /// Posterior (Hawkes + Bayesian) update completed (belief stage boundary).
    Belief,
    /// QVI candidate decision computed (qvi stage boundary).
    QVI,
    /// Proposal finalized (proposal stage boundary).
    Proposal,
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
    /// The end-of-turn group commit of both WALs (fsync included).
    WalCommit,
    /// Receive → each full-chain mark (`stage_marks::Mark`).
    ReceiveToDecode,
    ReceiveToBook,
    ReceiveToObserve,
    ReceiveToBelief,
    ReceiveToQvi,
    ReceiveToProposal,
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
            Self::EvidenceAppend => 1,
            Self::SessionApply => 2,
            Self::DriverTick => 3,
            Self::Book => 4,
            Self::Belief => 5,
            Self::QVI => 6,
            Self::Proposal => 7,
            Self::Admit => 8,
            Self::Durable => 9,
            Self::Send => 10,
            Self::Ack => 11,
            Self::Private => 12,
            Self::Reconciled => 13,
            Self::WalCommit => 14,
            Self::ReceiveToDecode => 15,
            Self::ReceiveToBook => 16,
            Self::ReceiveToObserve => 17,
            Self::ReceiveToBelief => 18,
            Self::ReceiveToQvi => 19,
            Self::ReceiveToProposal => 20,
            Self::ReceiveToAdmit => 21,
            Self::ReceiveToDurable => 22,
            Self::ReceiveToSend => 23,
            Self::ReceiveToAck => 24,
            Self::ReceiveToPrivate => 25,
            Self::ReceiveToReconciled => 26,
        }
    }
    /// The latency window of a full-chain mark.
    pub fn of_mark(mark: crate::stage_marks::Mark) -> Self {
        match mark {
            crate::stage_marks::Mark::Decode => Stage::ReceiveToDecode,
            crate::stage_marks::Mark::Book => Stage::ReceiveToBook,
            crate::stage_marks::Mark::Observe => Stage::ReceiveToObserve,
            crate::stage_marks::Mark::Belief => Stage::ReceiveToBelief,
            crate::stage_marks::Mark::Qvi => Stage::ReceiveToQvi,
            crate::stage_marks::Mark::Proposal => Stage::ReceiveToProposal,
            crate::stage_marks::Mark::Admit => Stage::ReceiveToAdmit,
            crate::stage_marks::Mark::Durable => Stage::ReceiveToDurable,
            crate::stage_marks::Mark::Send => Stage::ReceiveToSend,
            crate::stage_marks::Mark::Ack => Stage::ReceiveToAck,
            crate::stage_marks::Mark::Private => Stage::ReceiveToPrivate,
            crate::stage_marks::Mark::Reconciled => Stage::ReceiveToReconciled,
        }
    }
}
const STAGES: [(Stage, Reason); 27] = [
    (Stage::IngressLag, Reason::LatencyIngressLag),
    (Stage::EvidenceAppend, Reason::LatencyEvidenceAppend),
    (Stage::SessionApply, Reason::LatencySessionApply),
    (Stage::DriverTick, Reason::LatencyDriverTick),
    (Stage::Book, Reason::LatencyBook),
    (Stage::Belief, Reason::LatencyBelief),
    (Stage::QVI, Reason::LatencyQvi),
    (Stage::Proposal, Reason::LatencyProposal),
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
    (Stage::ReceiveToQvi, Reason::LatencyReceiveToQvi),
    (Stage::ReceiveToProposal, Reason::LatencyReceiveToProposal),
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
    stages: [Histogram; 27],
    batches: Batches,
    /// WAL batch fsyncs (core, evidence) reported so far, and at the last
    /// flush: each batch summary carries those of its window.
    fsyncs: (u64, u64),
    flushed_fsyncs: (u64, u64),
    rates: Rates,
}
/// The five separated operational rates (#111): real market/private events
/// applied, decision evaluations, proposals, decisions ending in
/// ComputeDeadline, real sends and real fills. Kept apart so a bottleneck is
/// visible where it is, never inferred from one blended counter.
#[derive(Default, Clone, Copy)]
pub struct Rates {
    pub events: u64,
    pub decision_opportunities: u64,
    pub superseded_snapshots: u64,
    pub decisions: u64,
    pub proposals: u64,
    pub compute_deadlines: u64,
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
            fsyncs: (0, 0),
            flushed_fsyncs: (0, 0),
            rates: Rates::default(),
        }
    }
    /// Adds this window's operational counts.
    pub fn record_rates(&mut self, delta: Rates) {
        let r = &mut self.rates;
        r.events = r.events.saturating_add(delta.events);
        r.decision_opportunities = r.decision_opportunities.saturating_add(delta.decision_opportunities);
        r.superseded_snapshots = r.superseded_snapshots.saturating_add(delta.superseded_snapshots);
        r.decisions = r.decisions.saturating_add(delta.decisions);
        r.proposals = r.proposals.saturating_add(delta.proposals);
        r.compute_deadlines = r.compute_deadlines.saturating_add(delta.compute_deadlines);
        r.sends = r.sends.saturating_add(delta.sends);
        r.fills = r.fills.saturating_add(delta.fills);
    }
    /// The WALs' batch fsync totals so far (`Journal::fsyncs`).
    pub fn record_fsyncs(&mut self, core: u64, evidence: u64) {
        self.fsyncs = (core, evidence);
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
                        self.fsyncs.0.saturating_sub(self.flushed_fsyncs.0),
                    )
                    .value(
                        "evidence_fsyncs",
                        self.fsyncs.1.saturating_sub(self.flushed_fsyncs.1),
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
                .value("decision_opportunities", r.decision_opportunities)
                .value("superseded_snapshots", r.superseded_snapshots)
                .value("decisions", r.decisions)
                .value("proposals", r.proposals)
                .value("compute_deadlines", r.compute_deadlines)
                .value("sends", r.sends)
                .value("fills", r.fills)
                .value("events_per_s_milli", (per(r.events) * 1e3) as u64)
                .value("decisions_per_s_milli", (per(r.decisions) * 1e3) as u64)
                .value("proposals_per_s_milli", (per(r.proposals) * 1e3) as u64)
                .value("sends_per_s_milli", (per(r.sends) * 1e3) as u64)
                .value("fills_per_s_milli", (per(r.fills) * 1e3) as u64),
        );
        self.started = Instant::now();
    }
}

/// Diffs committed engine state into change records: halts (Trip), book
/// validity, per-feed health, the first quoting blocker and recovery reports.
/// Requests an incident on a new halt or a reconciliation mismatch.
#[derive(Default)]
pub struct Watch {
    started: bool,
    sequence: u64,
    last_check: Option<Instant>,
    halted: std::collections::BTreeSet<String>,
    book_invalid: Option<String>,
    feeds: [Option<mm_core::health::FeedStatus>; 6],
    gate: Option<Reason>,
    action_readiness_ns: Option<u64>,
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
        .continuous
        .as_ref()
        .is_none_or(|a| a.expires_ns <= now_ns)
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
                let mut event = Event::new(Category::Trip, reason).wal_seq(seq);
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
                        .wal_seq(seq)
                        .detail(halt),
                );
            }
            self.halted = state.halted.clone();
            if let Some((reason, halt)) = incident {
                log.incident(reason, Some(&halt), Summary::of(state));
            }
        }
        if state.book.invalid != self.book_invalid {
            let event = match &state.book.invalid {
                Some(r) => Event::new(Category::Book, Reason::BookInvalid).detail(r),
                None => Event::new(Category::Book, Reason::BookRestored),
            };
            log.emit(event.wal_seq(seq));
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
                    let mut event = Event::new(Category::Feed, reason).source(name).wal_seq(seq);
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
            let mut event = Event::new(Category::Gate, gate).wal_seq(seq);
            if let Some(why) = why {
                event = event.detail(why);
            }
            log.emit(event);
            self.gate = Some(gate);
        }
        if let Some(proposal) = &state.last_action_assessment
            && self.action_readiness_ns != Some(proposal.readiness.checked_ns)
        {
            use mm_core::joint::qvi_runtime::ReadinessDisposition as D;
            let disposition = proposal.readiness_disposition();
            let reason = match disposition {
                D::Ready => None,
                D::EconomicWait => Some(Reason::ActionEconomicWait),
                D::ModelUnavailable => Some(Reason::ActionModelUnavailable),
                D::ModelUpgradeUnavailable => Some(Reason::ActionModelUnavailable),
                D::OutOfDomain => Some(Reason::ActionOutOfDomain),
                D::AuthorizationDenied => Some(Reason::ActionAuthorizationDenied),
                D::ProtectiveActionRequired => Some(Reason::ActionProtectiveRequired),
            };
            if let Some(reason) = reason {
                let refusal = proposal.readiness.refusal();
                let detail = if refusal.is_empty() {
                    format!("{:?}", disposition)
                } else {
                    refusal
                };
                log.emit(
                    Event::new(Category::Model, reason)
                        .wal_seq(seq)
                        .hash(&proposal.artifact_hash)
                        .detail(&detail)
                        .diagnostic(serde_json::json!({
                            "disposition": disposition,
                            "choice": format!("{:?}", proposal.decision.choice),
                            "readiness": proposal.readiness,
                        })),
                );
            }
            self.action_readiness_ns = Some(proposal.readiness.checked_ns);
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
                        .wal_seq(seq)
                        .value("issues", r.issues.len() as u64)
                        .detail(detail),
                );
                if !first {
                    log.incident(Reason::RecoveryMismatch, Some(detail), Summary::of(state));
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
    let meta = Meta {
        version: env!("CARGO_PKG_VERSION"),
        config_hash: config_hash.to_owned(),
        pid: std::process::id(),
    };
    match start(config, origin, base_ns, meta) {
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

/// Records the exit cause, writes an incident unless the stop was clean, and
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
        .wal_seq(state.sequence)
        .value("dropped_total", log.dropped());
    if let Some(detail) = detail {
        event = event.detail(detail);
    }
    log.emit(event);
    if reason != Reason::ProcessExitClean {
        log.incident(reason, detail, Summary::of(state));
    }
    if let Some(guard) = guard {
        if guard.finish(Duration::from_secs(2)).is_none() {
            eprintln!("run log final flush is unverified; incident evidence is incomplete");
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

/// Logs a dispatched command that ended rejected or unknown.
pub fn note_step(log: &RunLog, step: &crate::session::Step, state: &mm_core::engine::State) {
    use mm_core::engine::CommandStatus as S;
    let crate::session::Step::Sent(outcome) = step else {
        return;
    };
    let Some(intent) = state.commands.get(&outcome.command_id) else {
        return;
    };
    let reason = match intent.status {
        S::Rejected => Reason::CommandRejected,
        S::Unknown => Reason::CommandUnknown,
        _ => return,
    };
    let mut event = Event::new(Category::Command, reason)
        .command(outcome.command_id)
        .wal_seq(state.sequence)
        .value("sent", u8::from(outcome.sent));
    if let Some(why) = &outcome.uncertainty {
        event = event.detail(why);
    }
    log.emit(event);
}
