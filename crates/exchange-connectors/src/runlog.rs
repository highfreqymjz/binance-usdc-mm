//! Bounded diagnostics for process, trading and recovery events.
//!
//! Answers "why did it reconnect / not quote / stop". The WALs remain the
//! source for accounting and recovery. Discardable debug emitters only
//! try_send into a bounded queue; file I/O runs on a separate writer.
//! Write failures are surfaced through a diagnostic counter.
//!
//! Two retention classes share the byte budget (`maximum_total_bytes`).
//! Debug records (connections, feeds, gates, commands, per-stage latency,
//! decisions) expire after `debug_window_ms`. Summary records (`retained`:
//! process start and exit, halts, faults, recovery, WAL resume and the
//! operating windows of #408) go to their own `runlog-summary-*` segments,
//! which never expire by age: the oldest segment is deleted only when the
//! directory would pass the budget.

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
    pub maximum_file_bytes: u64,
    pub maximum_file_age_ms: u64,
    /// Retention for event and fault diagnostics.
    pub debug_window_ms: u64,
    pub maximum_total_bytes: u64,
    pub queue_capacity: usize,
    pub latency_window_ms: u64,
}
impl Config {
    pub fn validate(&self) -> crate::Result<()> {
        if self.directory.as_os_str().is_empty()
            // Oversized diagnostics are dropped rather than exceeding this cap.
            || self.maximum_file_bytes < 1024
            || self.maximum_total_bytes.saturating_sub(self.maximum_file_bytes) < 2 * 1024
            || self.maximum_file_age_ms == 0
            || self.debug_window_ms < self.maximum_file_age_ms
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
    /// One record per window of the operating measurements (#408).
    Operating,
}
/// Whether a record outlives the debug window (the summary class).
fn retained(category: Category, reason: Reason) -> bool {
    match category {
        Category::Process
        | Category::Trip
        | Category::Emergency
        | Category::Fault
        | Category::Recovery
        | Category::Operating => true,
        // The periodic checkpoint record is as frequent as the debug class.
        Category::Wal => reason != Reason::CoreCheckpoint,
        _ => false,
    }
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
    /// The ordinary command connection (ws-fapi): an epoch began sending,
    /// one ended, its key was revoked, a setup request was refused.
    CommandConnectionReady,
    CommandConnectionEnded,
    CommandAuthRevoked,
    CommandSetupRefused,
    /// An answer that came after its command's wait ended (the command is
    /// already unknown; reconciliation books it).
    CommandLateAnswer,
    /// The answer to the connection's own session.logon (its counts booked).
    CommandSessionAnswered,
    /// No ordinary command connection: its key or its start failed.
    CommandConnectionUnavailable,
    /// An identity check's answer the Core did not book (the command stays
    /// for reconciliation).
    CommandIdentityUnbooked,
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
    /// A driver step refused by the shared request budget before anything
    /// was recorded or sent; the next turn tries again.
    DriverStepDeferred,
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
    HaltMarginCoverageInsufficient,
    GateBlockedModelUnavailable,
    /// A transition of the automatic model lifecycle (`model_lifecycle`).
    ModelLifecycle,
    WsComplianceRefused,
    WsThrottled,
    EgressRefused,
    // Added with the ingress overload policy and the reduce-refusal backoff.
    ReconnectIngressOverload,
    PrivateIngressOverload,
    HaltReduceRefusedRepeatedly,
    // Added with the core WAL reserve stop of public observation.
    PublicStoppedWalReserve,
    // Added with ingress queue and WAL commit observability.
    LatencyWalCommit,
    IngressBatch,
    // Added with core checkpoints and WAL retention.
    CoreCheckpoint,
    CoreCheckpointFailed,
    ResumeCheckpoint,
    /// A decision record committed at a cut (chosen, baseline or Unknown).
    DecisionTaken,
    /// A decision evaluation refused before a record was committed.
    DecisionRefused,
    // Added with the emergency exit before a fatal stop.
    StopExitSettled,
    StopExitTimedOut,
    StopExitFailed,
    // Added with checkpoint hygiene.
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
    // Added with the full-chain stage marks (final design §6.3 receive→commit→decide→Attempt→send→ACK).
    LatencyReceiveToDecode,
    LatencyReceiveToBook,
    LatencyReceiveToObserve,
    LatencyReceiveToDecide,
    LatencyReceiveToPlan,
    LatencyReceiveToAdmit,
    LatencyReceiveToPrivate,
    LatencyReceiveToReconciled,
    // Added with the separated operational rates (#111).
    OperationalRates,
    // Added with the operating measurements (#408). The command chain is
    // timed per command on the service clock (`execution::SendTrace`): the
    // order write runs on its own thread, so no per-turn mark reaches it.
    /// Review first seen due → its record or refusal applied (search queue,
    /// search and the wait for the event thread included).
    LatencyDecisionDueToProposal,
    /// The evaluated cut → its record or refusal applied.
    LatencyDecisionCutToProposal,
    /// The search itself, on its worker.
    LatencyDecisionCompute,
    /// Command prepared by its decision → its Attempt event.
    LatencyDecisionToAttempt,
    LatencyDecisionCommitToSend,
    /// Attempt event → its durable watermark seen by the event thread (the
    /// journal's fsync wakes the service loop; the wake is inside the wait).
    LatencyAttemptToDurable,
    /// Attempt event → the socket handoff.
    LatencyAttemptToSend,
    /// Evaluated decision cut → the socket handoff of its certified command.
    LatencyDecisionCutToSend,
    LatencyIngressToAppliedDecision,
    LatencyIngressToSend,
    LatencyLifecycleTick,
    /// The session's application of a record less its queue filter
    /// expansion (the session records it: total − filter units × measured ns/unit).
    LatencyApplyBesidesQueueFilter,
    /// Socket handoff → the response read (a receipt, not venue effect).
    LatencySendToAckWs,
    LatencySendToAckRest,
    /// Socket handoff of a Post or Amendment → its exchange-proven effect
    /// (the private order event's effect time on the local clock through
    /// the server clock proof): lower and upper bound, one sample each.
    LatencySendToEffectLower,
    LatencySendToEffectUpper,
    /// A private user-data event's exchange event time (`E`) → its local
    /// receipt, the exchange time placed on the local clock through the
    /// server clock proof: lower and upper bound (the offset itself is the
    /// operating window's `server_clock_offset_*_ms`).
    LatencyPrivateEventToReceiveLower,
    LatencyPrivateEventToReceiveUpper,
    LatencyDecisionCutToDiff,
    /// Socket handoff of a post → its order's first fill seen, its full
    /// fill, or its end without a full fill (cancelled or expired).
    LatencySendToFirstFill,
    LatencySendToFilled,
    LatencySendToCancelled,
    /// A side's confirmed order gone → the next decision record the engine
    /// applied (it binds the orders as they then are).
    LatencyRefillToValuation,
    /// … → the socket handoff of that side's next post.
    LatencyRefillToSend,
    /// … → that side's next order confirmed resting.
    LatencyRefillToResting,
    LatencyFillToPost,
    LatencyFillToResting,
    LatencyRestingSpell,
    /// Start of one driver tick → start of the next.
    LatencyDriverGap,
    /// The ingress queue first left undrained by a turn → first drained again.
    LatencyBacklogRecovery,
    /// A change of the orders, commands or market and account facts a
    /// decision binds → the applied record that valued the changed state.
    LatencyChangeToRevaluation,
    /// The writer lease left when it was renewed (lease end − clock upper
    /// bound): how close the writer came to losing its authority.
    LeaseMarginAtRenewal,
    /// Opening of inventory lots → their closing, first in first out; one
    /// sample per closed run of lots, not per lot.
    HoldingTime,
    /// The operating measurements of one window.
    OperatingWindow,
    CommandForecast,
    ObservedTouch,
    QuoteState,
    CommandTiming,
    FillBooking,
    InstalledMarket,
    FeatureCalibration,
    MarketEvidence,
    /// Overflow pages of a decision, with the same WAL and state sequences.
    DecisionCandidates,
}
impl Reason {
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
            "compliance_halt" => Self::HaltComplianceHalt,
            mm_core::engine::MARGIN_COVERAGE_HALT => Self::HaltMarginCoverageInsufficient,
            h if h == mm_core::engine::WAL_BUDGET_HALT => Self::HaltWalBudget,
            h if h == mm_core::engine::REDUCE_REFUSED_HALT => Self::HaltReduceRefusedRepeatedly,
            h if h == crate::clock_check::SERVER_CLOCK_HALT => Self::HaltServerClockOffset,
            h if h == crate::outcome::ACCOUNT_RESTRICTED_HALT => Self::HaltComplianceHalt,
            _ => Self::HaltOther,
        }
    }
}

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
pub struct Entry<D = serde_json::Value> {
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
    /// decision trace and for the request budget of an operating window
    /// (its dimensions are named by the venue); arbitrary log detail
    /// remains redacted and short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<D>,
}

/// Builder for an event; `detail` is always redacted.
pub struct Event {
    category: Category,
    reason: Reason,
    stream: Option<&'static str>,
    epoch: Option<u64>,
    command: Option<u64>,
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
        if (self.category == Category::Model
            && matches!(
                self.reason,
                Reason::DecisionTaken | Reason::DecisionRefused | Reason::DecisionCandidates
            ))
            || (self.category == Category::Operating && matches!(self.reason, Reason::OperatingWindow | Reason::CommandForecast | Reason::ObservedTouch | Reason::QuoteState | Reason::CommandTiming | Reason::FillBooking
                | Reason::InstalledMarket | Reason::FeatureCalibration | Reason::MarketEvidence))
        {
            self.diagnostic = Some(value);
        }
        self
    }
}

// Keep only the bounded wire representation in the queue, never the
// original tree (which can own arbitrarily large spare capacities).
type QueuedEntry = Entry<Box<serde_json::value::RawValue>>;

fn encode_diagnostic(value: &serde_json::Value) -> Option<Box<serde_json::value::RawValue>> {
    let mut bytes = Vec::new();
    let writer = crate::model_lifecycle::LimitedWriter::new(&mut bytes, 16 * 1024);
    if serde_json::to_writer(writer, &value).is_ok()
        && let Ok(json) = String::from_utf8(bytes)
        && let Ok(raw) = serde_json::value::RawValue::from_string(json)
    {
        return Some(raw);
    }
    None
}

/// Only an over-limit decision needs pages. Move (never clone) the
/// variable-length arrays. Offsets and the manifest allow a reader to
/// detect missing pages even if the nonblocking log queue drops a record.
fn decision_pages(header: &mut serde_json::Value) -> Vec<serde_json::Value> {
    use serde_json::{Value, json};
    let Some(scan) = header.get_mut("live_scan").and_then(Value::as_object_mut) else {
        return Vec::new();
    };
    let mut pages = Vec::new();
    let mut manifest = serde_json::Map::new();
    // On wire a plan contains five i64s (<=107 bytes), a value two,
    // and candidate audits also include interaction, occupancy and FIFO service.
    for (field, per_page) in [("positive_audits", 4), ("opening_nonpositive", 4), ("candidates", 128), ("candidate_values_pico", 128)] {
        let Some(Value::Array(rows)) = scan.get_mut(field) else { continue };
        if rows.is_empty() { continue; }
        let count = rows.len();
        manifest.insert(field.into(), json!(count));
        let mut iter = std::mem::take(rows).into_iter();
        for offset in (0..count).step_by(per_page) {
            let mut page = json!({"field": field, "offset": offset, "count": count});
            page["rows"] = Value::Array(iter.by_ref().take(per_page).collect());
            pages.push(page);
        }
    }
    if !manifest.is_empty() { scan.insert("candidate_pages".into(), Value::Object(manifest)); }
    pages
}

fn bounded_diagnostic(mut value: serde_json::Value, shared: &Shared, event: &Event, pages: &mut Vec<serde_json::Value>)
    -> Option<Box<serde_json::value::RawValue>>
{
    if let Some(raw) = encode_diagnostic(&value) { return Some(raw); }
    if event.reason == Reason::DecisionTaken {
        *pages = decision_pages(&mut value);
        if !pages.is_empty() && let Some(raw) = encode_diagnostic(&value) { return Some(raw); }
    }
    let (state, wal) = (event.state_sequence, event.wal_seq);
    shared.truncated_diagnostics.fetch_add(1, Ordering::Relaxed);
    serde_json::value::to_raw_value(&serde_json::json!({
        "state_sequence": state, "wal_seq": wal, "diagnostic_oversize": true,
    })).ok()
}

#[test]
fn large_decision_pages_round_trip_without_losing_the_verdict() {
    use serde_json::{json, Value};
    let mut scan = json!({"verdict":"eligible"});
    for (field, width) in [("positive_audits", 64), ("opening_nonpositive", 64), ("candidates", 5), ("candidate_values_pico", 2)] {
        let rows: Vec<_> = (0..147).map(|i| {
            let mut row = vec![i64::MIN; width];
            row[0] = i;
            row
        }).collect();
        scan[field] = json!(rows);
    }
    let mut header = json!({"live_scan":scan});
    assert!(encode_diagnostic(&header).is_none());
    let pages = decision_pages(&mut header);
    assert!(encode_diagnostic(&header).is_some());
    assert_eq!(header["live_scan"]["verdict"], "eligible");
    let manifest = header["live_scan"].as_object_mut().unwrap().remove("candidate_pages").unwrap();
    for mut page in pages {
        assert!(encode_diagnostic(&page).is_some());
        let field = page["field"].as_str().unwrap().to_owned();
        let rows = header["live_scan"][&field].as_array_mut().unwrap();
        assert_eq!(manifest[&field], page["count"]);
        assert_eq!(page["offset"], rows.len());
        let Value::Array(mut tail) = page["rows"].take() else { panic!() };
        rows.append(&mut tail);
    }
    assert_eq!(header["live_scan"], scan);
}

enum Message {
    Entry(Box<QueuedEntry>),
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
    /// The latest resource counters of the writer thread's sampling; None
    /// while disabled or before the first sample.
    pub fn resources(&self) -> Option<ResourceSample> {
        self.inner.as_ref().and_then(|_| crate::model_lifecycle::resource_pressure::sample())
    }
    /// The largest resident size sampled since the last call.
    pub fn take_rss_window_peak(&self) -> Option<u64> {
        self.inner.as_ref().and_then(|_| crate::model_lifecycle::resource_pressure::take_rss_window_peak())
    }
    /// Never blocks and never fails; a full queue counts a drop.
    pub fn emit(&self, mut event: Event) {
        let Some((tx, shared)) = &self.inner else {
            return;
        };
        let mut pages = Vec::new();
        let diagnostic = event.diagnostic.take().and_then(|value|
            bounded_diagnostic(value, shared, &event, &mut pages));
        let entry = Entry {
            seq: shared.seq.fetch_add(1, Ordering::Relaxed),
            mono_ns: shared.mono_ns(),
            wall_ms: wall_ms(),
            category: event.category,
            reason: event.reason,
            stream: event.stream.map(str::to_owned),
            epoch: event.epoch,
            command: event.command,
            wal_seq: event.wal_seq,
            state_sequence: event.state_sequence,
            values: event
                .values
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            detail: event.detail,
            hash: event.hash,
            diagnostic,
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
        for page in pages {
            let mut fragment = Event::new(Category::Model, Reason::DecisionCandidates);
            fragment.state_sequence = event.state_sequence;
            fragment.wal_seq = event.wal_seq;
            self.emit(fragment.diagnostic(page));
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
/// `finish` waits a bounded time for the writer to close its files.
pub struct Guard {
    shared: Arc<Shared>,
    tx: SyncSender<Message>,
    done: mpsc::Receiver<Stats>,
    flush_window: Duration,
}
impl Guard {
    /// Closes the log after queued records. Bounded: a stuck disk cannot hold
    /// up process exit; the writer thread is then detached.
    pub fn finish(self) -> Option<Stats> {
        // One publication window to drain the queue, another to close the files.
        let deadline = Instant::now().checked_add(self.flush_window)?.checked_add(self.flush_window)?;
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
    std::thread::Builder::new()
        .name("runlog".into())
        .spawn(move || {
            crate::model_lifecycle::placement::leave_event_core();
            writer.run(rx);
            let stats = writer.stats.clone();
            drop(writer);
            let _ = done_tx.send(stats);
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
            flush_window: Duration::from_millis(config.maximum_file_age_ms),
        },
    ))
}

/// An open summary segment: the file, its path, its size and the UTC day
/// (days since the epoch) of its records.
struct SummarySegment {
    file: std::io::BufWriter<std::fs::File>,
    path: PathBuf,
    bytes: u64,
    day: u64,
}
const SUMMARY_PREFIX: &str = "runlog-summary-";
const DAY_MS: u64 = 86_400_000;

struct Writer {
    config: Config,
    file: Option<(std::io::BufWriter<std::fs::File>, PathBuf, u64, Instant)>,
    file_index: u64,
    summary: Option<SummarySegment>,
    summary_index: u64,
    last_dropped: u64,
    pending_debug: u64,
    pending_summary: u64,
    pending_notice: bool,
    stats: Stats,
    prefix: String,
    summary_prefix: String,
    shared: Arc<Shared>,
    debug_failed: bool,
    summary_failed: bool,
    last_maintenance: Instant,
}
impl Writer {
    fn new(config: Config, shared: Arc<Shared>) -> Self {
        let started = wall_ms();
        let prefix = format!("runlog-{:013}-{}-", started, std::process::id());
        let summary_prefix = format!("{SUMMARY_PREFIX}{:013}-{}-", started, std::process::id());
        Self {
            config,
            file: None,
            file_index: 0,
            summary: None,
            summary_index: 0,
            last_dropped: 0,
            pending_debug: 0,
            pending_summary: 0,
            pending_notice: false,
            stats: Stats::default(),
            prefix,
            summary_prefix,
            shared,
            debug_failed: false,
            summary_failed: false,
            last_maintenance: Instant::now(),
        }
    }
    /// Bytes the directory may hold besides the debug segment being written.
    fn reserve_floor(&self) -> u64 {
        self.config.maximum_total_bytes - self.config.maximum_file_bytes
    }
    /// Keep room for two summary segments alongside a full debug file.
    fn summary_segment_bytes(&self) -> u64 {
        self.config.maximum_file_bytes.min(self.reserve_floor() / 2)
    }
    fn run(&mut self, rx: mpsc::Receiver<Message>) {
        drop(self.prune(0));
        let age = Duration::from_millis(self.config.maximum_file_age_ms);
        let mut open = true;
        while open {
            let until_maintenance = age.saturating_sub(self.last_maintenance.elapsed());
            let first = match rx.recv_timeout(until_maintenance) {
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
                    Message::Close => open = false,
                }
                if !open {
                    break;
                }
            }
            self.note_drops();
            self.flush();
            if !open || self.last_maintenance.elapsed() >= age {
                self.last_maintenance = Instant::now();
                self.debug_failed = false;
                self.summary_failed = false;
                if self
                    .file
                    .as_ref()
                    .is_some_and(|(_, _, _, opened)| opened.elapsed() >= age)
                {
                    self.file = None;
                }
                drop(self.prune(0));
            }
        }
    }
    fn note_drops(&mut self) {
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        if !self.debug_failed && dropped > self.last_dropped {
            let entry = Entry {
                seq: self.shared.seq.fetch_add(1, Ordering::Relaxed),
                mono_ns: self.shared.mono_ns(),
                wall_ms: wall_ms(),
                category: Category::Runlog,
                reason: Reason::RunlogDropped,
                stream: None,
                epoch: None,
                command: None,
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
            self.write_entry(&entry);
            if self.pending_notice {
                self.flush();
                if !self.debug_failed {
                    self.last_dropped = dropped;
                }
            }
        }
    }
    fn drop_entry(&self, entry: &QueuedEntry) {
        if entry.reason != Reason::RunlogDropped {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn write_entry(&mut self, entry: &QueuedEntry) {
        let Ok(line) = serde_json::to_string(entry) else {
            self.drop_entry(entry);
            self.write_failure();
            return;
        };
        let bytes = line.len() as u64 + 1;
        if retained(entry.category, entry.reason) {
            self.write_summary(entry, &line, bytes);
            return;
        }
        if bytes > self.config.maximum_file_bytes {
            self.drop_entry(entry);
            return;
        }
        let rotate = self.file.as_ref().is_some_and(|(_, _, size, opened)| {
            size.saturating_add(bytes) > self.config.maximum_file_bytes
                || opened.elapsed()
                    >= Duration::from_millis(self.config.maximum_file_age_ms)
        });
        if rotate {
            self.flush();
            self.file = None;
        }
        // A full or unavailable directory must not trigger a directory
        // scan for every queued line. Retry each class at maintenance.
        if self.file.is_none() && !self.debug_failed {
            self.open();
            self.debug_failed = self.file.is_none();
        }
        let Some((file, _, size, _)) = &mut self.file else {
            self.drop_entry(entry);
            return;
        };
        if file.write_all(line.as_bytes()).is_ok() && file.write_all(b"\n").is_ok() {
            *size = size.saturating_add(bytes);
            self.pending_debug += 1;
            self.pending_notice |= entry.reason == Reason::RunlogDropped;
        } else {
            self.drop_entry(entry);
            self.fail_segment(false);
        }
    }
    /// A record of the summary class, into the current summary segment.
    fn write_summary(&mut self, entry: &QueuedEntry, line: &str, bytes: u64) {
        let limit = self.summary_segment_bytes();
        if bytes > limit {
            self.drop_entry(entry);
            if entry.category == Category::Fault {
                self.write_failure();
            }
            return;
        }
        let day = entry.wall_ms / DAY_MS;
        if self.summary.as_ref().is_some_and(|segment| {
            segment.day != day || segment.bytes.saturating_add(bytes) > limit
        }) {
            self.flush();
            self.summary = None;
        }
        if self.summary.is_none() && !self.summary_failed {
            self.open_summary(day);
            self.summary_failed = self.summary.is_none();
        }
        let Some(segment) = &mut self.summary else {
            self.drop_entry(entry);
            return;
        };
        if segment.file.write_all(line.as_bytes()).is_ok() && segment.file.write_all(b"\n").is_ok() {
            segment.bytes = segment.bytes.saturating_add(bytes);
            self.pending_summary += 1;
        } else {
            self.drop_entry(entry);
            self.fail_segment(true);
        }
    }
    fn create(&mut self, path: &std::path::Path) -> Option<std::io::BufWriter<std::fs::File>> {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) if file.try_lock().is_ok() => {
                self.stats.files += 1;
                Some(std::io::BufWriter::new(file))
            }
            _ => None,
        }
    }
    fn open(&mut self) {
        let Some(_directory) = self.prune(self.config.maximum_file_bytes) else { return };
        let path = self
            .config
            .directory
            .join(format!("{}{:020}-cap{}.ndjson", self.prefix, self.file_index, self.config.maximum_file_bytes));
        self.file_index += 1;
        if let Some(file) = self.create(&path) {
            self.file = Some((file, path, 0, Instant::now()));
        } else {
            self.write_failure();
        }
    }
    fn open_summary(&mut self, day: u64) {
        let Some(_directory) = self.prune(self.summary_segment_bytes()) else { return };
        let path = self
            .config
            .directory
            .join(format!("{}{:020}-cap{}.ndjson", self.summary_prefix, self.summary_index, self.summary_segment_bytes()));
        self.summary_index += 1;
        if let Some(file) = self.create(&path) {
            self.summary = Some(SummarySegment { file, path, bytes: 0, day });
        } else {
            self.write_failure();
        }
    }
    // A successful write into BufWriter does not confirm that its batch
    // reached the file. Count unconfirmed rows on either write or flush
    // failure, excluding the retryable loss notice itself.
    fn fail_segment(&mut self, summary: bool) {
        let lost = if summary {
            self.summary_failed = true;
            self.summary = None;
            std::mem::take(&mut self.pending_summary)
        } else {
            self.debug_failed = true;
            self.file = None;
            std::mem::take(&mut self.pending_debug) - u64::from(std::mem::take(&mut self.pending_notice))
        };
        self.shared.dropped.fetch_add(lost, Ordering::Relaxed);
        self.write_failure();
    }

    fn flush(&mut self) {
        if let Some((file, _, _, _)) = &mut self.file {
            if file.flush().is_err() {
                self.fail_segment(false);
            } else {
                self.stats.written += std::mem::take(&mut self.pending_debug);
                self.pending_notice = false;
            }
        }
        if let Some(segment) = &mut self.summary {
            if segment.file.flush().is_err() {
                self.fail_segment(true);
            } else {
                self.stats.written += std::mem::take(&mut self.pending_summary);
            }
        }
    }
    /// Serialize directory accounting through creation and acquisition
    /// of the segment lock. Only the writer thread waits here. Existing
    /// writers can continue appending up to the cap in their filenames.
    fn prune(&mut self, opening: u64) -> Option<std::fs::File> {
        self.flush();
        let directory = std::fs::File::open(&self.config.directory)
            .and_then(|dir| { dir.lock()?; Ok(dir) })
            .inspect_err(|_| self.write_failure()).ok()?;
        let current = self.file.as_ref().map(|(_, p, _, _)| p.clone());
        let current_summary = self.summary.as_ref().map(|segment| segment.path.clone());
        let Ok(dir) = std::fs::read_dir(&self.config.directory) else {
            self.write_failure();
            return None;
        };
        let reserve_floor = self.config.maximum_total_bytes.checked_sub(opening)?;
        let mut incomplete = false;
        // name, path, bytes, summary, removable, expired
        let mut files: Vec<(String, PathBuf, u64, bool, bool, bool)> = dir
            .filter_map(|e| {
                let e = e.inspect_err(|_| incomplete = true).ok()?;
                let name = e.file_name().into_string().ok()?;
                if !name.starts_with("runlog-") || !name.ends_with(".ndjson") {
                    return None;
                }
                let meta = match e.metadata() {
                    Ok(meta) if meta.is_file() => meta,
                    Ok(_) => return None,
                    Err(error) => {
                        if error.kind() != std::io::ErrorKind::NotFound { incomplete = true; }
                        return None;
                    }
                };
                let path = e.path();
                let summary = name.starts_with(SUMMARY_PREFIX);
                let own = current_summary.as_ref() == Some(&path) || current.as_ref() == Some(&path);
                let cap = if summary { self.summary_segment_bytes() } else { self.config.maximum_file_bytes };
                if own { return Some((name, path, cap.max(meta.len()), summary, false, false)); }
                let mut len = meta.len();
                // A different process may have buffered bytes or may
                // close between stat and the lock probe. Re-read the
                // closed size under the lock in the latter case.
                if len == 0 || (opening != 0 && !name.starts_with(&self.prefix) && !name.starts_with(&self.summary_prefix)) {
                    use std::os::unix::fs::OpenOptionsExt;
                    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW)
                        .open(&path).inspect_err(|_| incomplete = true).ok()?;
                    match file.try_lock() {
                        Ok(()) => {
                            len = file.metadata().inspect_err(|_| incomplete = true).ok()?.len();
                            // Abandoned empty segments never consume the byte quota.
                            if len == 0 {
                                if std::fs::remove_file(&path).is_err() { incomplete = true; }
                                return None;
                            }
                        }
                        Err(std::fs::TryLockError::WouldBlock) => {
                            let other_cap = name.strip_suffix(".ndjson")?.rsplit_once("-cap")
                                .and_then(|(_, value)| value.parse::<u64>().ok()).unwrap_or(cap);
                            return Some((name, path, len.max(other_cap), summary, false, false));
                        }
                        Err(_) => { incomplete = true; return None; }
                    }
                }
                let expired = !summary && meta.modified().ok().and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age >= Duration::from_millis(self.config.debug_window_ms));
                Some((name, path, len, summary, true, expired))
            })
            .collect();
        // Names order each class by start time and segment index.
        files.sort();
        if incomplete { self.write_failure(); return None; }
        // If active segments alone exclude the opening, pruning
        // historical summaries cannot make it possible.
        let active = files.iter().filter(|f| !f.4).fold(0u64, |sum, f| sum.saturating_add(f.2));
        if active > reserve_floor { self.write_failure(); return None; }
        let mut total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.2));
        let passes: [fn(bool, bool) -> bool; 3] = [
            |summary, expired| !summary && expired,
            |summary, _| summary,
            |summary, _| !summary,
        ];
        for (pass, selects) in passes.iter().enumerate() {
            for (_, path, len, summary, removable, expired) in &mut files {
                if !*removable || !selects(*summary, *expired) || (pass > 0 && total <= reserve_floor) {
                    continue;
                }
                // A second writer can share this directory. Hold the
                // lease through unlink, even for an old summary segment.
                let removed = std::fs::File::open(&*path).and_then(|file| {
                    match file.try_lock() {
                        Ok(()) => std::fs::remove_file(&*path).map(|_| true),
                        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                        Err(std::fs::TryLockError::Error(error)) => Err(error),
                    }
                });
                match removed {
                    Ok(false) => continue,
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        self.write_failure();
                        continue;
                    }
                    _ => {
                        total = total.saturating_sub(*len);
                        *removable = false;
                        *len = 0;
                    }
                }
            }
        }
        if total > reserve_floor && opening > 0 { self.write_failure(); }
        (total <= reserve_floor).then_some(directory)
    }
    fn write_failure(&mut self) {
        self.stats.write_errors += 1;
        self.shared.persistence_errors.fetch_add(1, Ordering::Relaxed);
    }
}

/// Latency histogram, flushed as one record per stage per window. Eight
/// buckets per power of two: a reported quantile is the upper bound of its
/// bucket, at most 12.5% above the true value.
#[derive(Clone)]
struct Histogram {
    buckets: [u64; Histogram::BUCKETS],
    count: u64,
    sum: u128,
    max: u64,
}
impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: [0; Self::BUCKETS],
            count: 0,
            sum: 0,
            max: 0,
        }
    }
}
impl Histogram {
    /// Values below 8 one each, then 8 per power of two up to 2^64.
    const BUCKETS: usize = 8 + 61 * 8;
    fn bucket(ns: u64) -> usize {
        if ns < 8 {
            return ns as usize;
        }
        let exponent = 63 - ns.leading_zeros() as usize;
        8 + (exponent - 3) * 8 + ((ns >> (exponent - 3)) & 7) as usize
    }
    fn upper(bucket: usize) -> u64 {
        if bucket < 8 {
            return bucket as u64;
        }
        let exponent = (bucket - 8) / 8 + 3;
        let step = ((bucket - 8) % 8) as u128;
        u64::try_from(((9 + step) << (exponent - 3)) - 1).unwrap_or(u64::MAX)
    }
    fn record(&mut self, ns: u64) {
        let bucket = Self::bucket(ns);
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
                return Self::upper(i).min(self.max);
            }
        }
        self.max
    }
}

/// A segment the operating window reports (#408) and its field names there.
struct Segment {
    name: &'static str,
    count: &'static str,
    p50: &'static str,
    p99: &'static str,
    p999: &'static str,
    max: &'static str,
}
macro_rules! segment {
    ($name:literal) => {
        Some(Segment {
            name: $name,
            count: concat!($name, "_n"),
            p50: concat!($name, "_p50_ns"),
            p99: concat!($name, "_p99_ns"),
            p999: concat!($name, "_p999_ns"),
            max: concat!($name, "_max_ns"),
        })
    };
}
// Enum order is the histogram index and the reporting order.
macro_rules! latency_stages {
    ($($(#[$attr:meta])* $stage:ident => $reason:ident, $segment:expr,)+) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Stage {
            $($(#[$attr])* $stage,)+
        }
        const STAGES: &[(Stage, Reason, Option<Segment>)] = &[
            $((Stage::$stage, Reason::$reason, $segment),)+
        ];
    };
}
latency_stages! {
    /// Receive → the record decoded and about to be applied: the wait in
    /// the ingress queue and its one typed decode.
    IngressLag => LatencyIngressLag, segment!("receive_to_apply"),
    /// The session's application of a decoded record (no decoding).
    SessionApply => LatencySessionApply, segment!("apply"),
    DriverTick => LatencyDriverTick, segment!("driver_tick"),
    /// One write and fsync of the Core journal by its durability worker.
    WalCommit => LatencyWalCommit, segment!("wal_commit"),
    /// Receive → each full-chain mark (`stage_marks::Mark`).
    ReceiveToDecode => LatencyReceiveToDecode, None,
    ReceiveToBook => LatencyReceiveToBook, segment!("receive_to_commit"),
    ReceiveToObserve => LatencyReceiveToObserve, None,
    ReceiveToDecide => LatencyReceiveToDecide, segment!("receive_to_decision"),
    ReceiveToPlan => LatencyReceiveToPlan, None,
    ReceiveToAdmit => LatencyReceiveToAdmit, None,
    ReceiveToPrivate => LatencyReceiveToPrivate, None,
    ReceiveToReconciled => LatencyReceiveToReconciled, None,
    /// The decision and command chain, an order's life and the refill
    /// (`Reason::Latency*` of the same names), timed per decision, command,
    /// order and refill.
    DecisionDueToProposal => LatencyDecisionDueToProposal, segment!("decision_due_to_proposal"),
    DecisionCutToProposal => LatencyDecisionCutToProposal, segment!("decision_cut_to_proposal"),
    DecisionCompute => LatencyDecisionCompute, segment!("decision_compute"),
    DecisionCommitToSend => LatencyDecisionCommitToSend, segment!("decision_commit_to_send"),
    DecisionToAttempt => LatencyDecisionToAttempt, segment!("decision_to_attempt"),
    AttemptToDurable => LatencyAttemptToDurable, segment!("attempt_to_durable"),
    AttemptToSend => LatencyAttemptToSend, segment!("attempt_to_send"),
    /// Send to answer of a ws-fapi write (the ordinary command connection).
    SendToAckWs => LatencySendToAckWs, segment!("send_to_ack_ws"),
    SendToFirstFill => LatencySendToFirstFill, segment!("send_to_first_fill"),
    SendToFilled => LatencySendToFilled, segment!("send_to_filled"),
    SendToCancelled => LatencySendToCancelled, segment!("send_to_cancelled"),
    RefillToValuation => LatencyRefillToValuation, segment!("refill_to_valuation"),
    RefillToSend => LatencyRefillToSend, segment!("refill_to_send"),
    RefillToResting => LatencyRefillToResting, segment!("refill_to_resting"),
    FillToPost => LatencyFillToPost, segment!("fill_to_post_send"),
    FillToResting => LatencyFillToResting, segment!("fill_to_resting"),
    RestingSpell => LatencyRestingSpell, segment!("confirmed_resting_spell"),
    DriverGap => LatencyDriverGap, segment!("driver_gap"),
    BacklogRecovery => LatencyBacklogRecovery, segment!("backlog_recovery"),
    Holding => HoldingTime, segment!("holding"),
    ChangeToRevaluation => LatencyChangeToRevaluation, segment!("change_to_revaluation"),
    LeaseMargin => LeaseMarginAtRenewal, segment!("lease_margin"),
    DecisionCutToSend => LatencyDecisionCutToSend, segment!("decision_cut_to_send"),
    IngressToAppliedDecision => LatencyIngressToAppliedDecision, segment!("ingress_to_applied_decision"),
    IngressToSend => LatencyIngressToSend, segment!("ingress_to_send"),
    /// One model lifecycle tick on the event thread (installation,
    /// publication intake, status), every tick.
    LifecycleTick => LatencyLifecycleTick, segment!("lifecycle_tick"),
    /// Applying one record less its queue filter expansion (the rest of the
    /// event that shares the application budget with it; #819 QueueFilterBudget).
    ApplyBesidesQueueFilter => LatencyApplyBesidesQueueFilter, segment!("apply_besides_queue_filter"),
    /// Send to answer of a REST write (protection, disposal).
    SendToAckRest => LatencySendToAckRest, segment!("send_to_ack_rest"),
    /// Send → exchange-proven effect of a Post or Amendment (bounds).
    SendToEffectLower => LatencySendToEffectLower, segment!("send_to_effect_lower"),
    SendToEffectUpper => LatencySendToEffectUpper, segment!("send_to_effect_upper"),
    /// Exchange event time of a private record → its local receipt (bounds).
    PrivateEventToReceiveLower => LatencyPrivateEventToReceiveLower, segment!("private_event_to_receive_lower"),
    PrivateEventToReceiveUpper => LatencyPrivateEventToReceiveUpper, segment!("private_event_to_receive_upper"),
    DecisionCutToDiff => LatencyDecisionCutToDiff, segment!("decision_cut_to_diff"),
}
impl Stage {
    /// The latency window of a full-chain mark.
    pub fn of_mark(mark: crate::stage_marks::Mark) -> Self {
        match mark {
            crate::stage_marks::Mark::Decode => Stage::ReceiveToDecode,
            crate::stage_marks::Mark::Book => Stage::ReceiveToBook,
            crate::stage_marks::Mark::Observe => Stage::ReceiveToObserve,
            crate::stage_marks::Mark::Decide => Stage::ReceiveToDecide,
            crate::stage_marks::Mark::Plan => Stage::ReceiveToPlan,
            crate::stage_marks::Mark::Admit => Stage::ReceiveToAdmit,
            crate::stage_marks::Mark::Private => Stage::ReceiveToPrivate,
            crate::stage_marks::Mark::Reconciled => Stage::ReceiveToReconciled,
        }
    }
}

/// Mean wall time available per applied record in the last active
/// window. Count all applied records, even before FIFO CPU calibration.
static APPLICATION_INTERVAL_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn application_interval_ns() -> Option<u64> {
    APPLICATION_INTERVAL_NS.load(std::sync::atomic::Ordering::Acquire).checked_sub(1)
}

/// The P99 (ns) of `Stage::ApplyBesidesQueueFilter` in the last closed
/// window that recorded it, plus one; 0 while none did. Read by the Learner
/// for the queue filter budget's share of the application budget.
static APPLY_BESIDES_QUEUE_FILTER_P99: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `APPLY_BESIDES_QUEUE_FILTER_P99`: None until a window measured it.
pub(crate) fn apply_besides_queue_filter_p99_ns() -> Option<u64> {
    APPLY_BESIDES_QUEUE_FILTER_P99.load(std::sync::atomic::Ordering::Acquire).checked_sub(1)
}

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
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // getrusage initializes the complete record on successful return.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let peak = u64::try_from(unsafe { usage.assume_init() }.ru_maxrss).ok()?;
    peak.checked_mul(1024)
}

/// One reading of the resource counters, cumulative, made by the host
/// observer (`model_lifecycle::resource_pressure`, the one reader of
/// `/proc`). A source the host does not offer (no `/proc`, no pressure
/// files) is absent from `sources` and reads 0.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceSample {
    pub samples: u64,
    /// Host CPU time of `/proc/stat` (all CPUs, clock ticks): total, the
    /// part stolen by the hypervisor, and idle including I/O wait.
    pub cpu_total_ticks: u64,
    pub cpu_steal_ticks: u64,
    pub cpu_idle_ticks: u64,
    /// User and system CPU time of this process, all threads.
    pub process_cpu_ns: u64,
    pub rss_bytes: u64,
    pub memory_available_bytes: u64,
    /// `Dirty` + `Writeback` of `/proc/meminfo`: counted available, not
    /// reclaimable before its I/O (read with MEMORY_AVAILABLE).
    pub unreclaimable_cache_bytes: u64,
    /// Largest per-interval resident growth outside solver admission so far.
    pub unadmitted_growth_peak_bytes: u64,
    pub solver_live_bytes: u64,
    pub solver_peak_live_bytes: u64,
    pub solver_memory_refusals: u64,
    /// Public then private. Leases include the head and record being processed.
    pub ingress_bytes: [u64;2],
    pub ingress_peak_bytes: [u64;2],
    pub ingress_refusals: [u64;2],
    /// Pressure stall totals of `/proc/pressure/*` (microseconds).
    pub psi_cpu_some_us: u64,
    pub psi_memory_some_us: u64,
    pub psi_memory_full_us: u64,
    pub psi_io_some_us: u64,
    pub psi_io_full_us: u64,
    pub sources: u64,
}
impl ResourceSample {
    pub const HOST_CPU: u64 = 1;
    pub const PROCESS_CPU: u64 = 2;
    pub const RSS: u64 = 4;
    pub const MEMORY_AVAILABLE: u64 = 8;
    pub const PSI_CPU: u64 = 16;
    pub const PSI_MEMORY: u64 = 32;
    pub const PSI_IO: u64 = 64;
    pub fn has(&self, source: u64) -> bool {
        self.sources & source != 0
    }
}
/// Caller-side stage timing. Allocation-free on record; one record per
/// non-empty stage per window.
pub struct Latency {
    window: Duration,
    started: Instant,
    stages: [Histogram; STAGES.len()],
    batches: Batches,
    /// The Core batch fsync total and the total at the last window's end.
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
/// Count and quantiles of one operating-window segment so far.
#[derive(Debug, Clone, Serialize)]
pub struct SegmentQuantiles {
    pub segment: &'static str,
    pub count: u64,
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
}
impl Latency {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window: Duration::from_millis(window_ms.max(1)),
            started: Instant::now(),
            stages: std::array::from_fn(|_| Histogram::default()),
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
        let i = stage as usize;
        self.stages[i].record(ns);
    }
    pub fn record_since(&mut self, stage: Stage, since: Instant) {
        self.record(
            stage,
            u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
    }
    pub fn due(&self) -> bool {
        self.started.elapsed() >= self.window
    }
    /// The operating-window segments of the current window so far.
    pub fn segments(&self) -> Vec<SegmentQuantiles> {
        STAGES
            .iter()
            .enumerate()
            .filter_map(|(i, (_, _, segment))| {
                let h = &self.stages[i];
                segment.as_ref().filter(|_| h.count != 0).map(|segment| SegmentQuantiles {
                    segment: segment.name,
                    count: h.count,
                    p50_ns: h.quantile(500),
                    p99_ns: h.quantile(990),
                    p999_ns: h.quantile(999),
                    max_ns: h.max,
                })
            })
            .collect()
    }
    /// Ends the window: one record per non-empty stage, the batch and rate
    /// records, and `operating` (the window record of the operating
    /// measurements, #408) completed with the window's segments and counts.
    pub fn flush(&mut self, log: &RunLog, operating: Option<Event>) {
        let mut operating = operating;
        let applied = self.stages[Stage::SessionApply as usize].count;
        if applied != 0 {
            let interval = self.started.elapsed().as_nanos() / u128::from(applied);
            APPLICATION_INTERVAL_NS.store(u64::try_from(interval).unwrap_or(u64::MAX).saturating_add(1),
                std::sync::atomic::Ordering::Release);
        }
        for (i, (stage, reason, segment)) in STAGES.iter().enumerate() {
            let h = std::mem::take(&mut self.stages[i]);
            if h.count == 0 {
                continue;
            }
            if matches!(stage, Stage::ApplyBesidesQueueFilter) {
                APPLY_BESIDES_QUEUE_FILTER_P99.store(h.quantile(990).saturating_add(1), std::sync::atomic::Ordering::Release);
            }
            if let (Some(segment), Some(event)) = (segment, operating.as_mut()) {
                event.values.extend([
                    (segment.count, i128::from(h.count)),
                    (segment.p50, i128::from(h.quantile(500))),
                    (segment.p99, i128::from(h.quantile(990))),
                    (segment.p999, i128::from(h.quantile(999))),
                    (segment.max, i128::from(h.max)),
                ]);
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
        // Each window reports the fsyncs since the previous window once.
        let fsyncs = self.fsyncs.saturating_sub(self.flushed_fsyncs);
        self.flushed_fsyncs = self.fsyncs;
        if b.batches > 0 {
            log.emit(
                Event::new(Category::Latency, Reason::IngressBatch)
                    .value("batches", b.batches)
                    .value("records", b.records)
                    .value("max", b.max)
                    .value("core_fsyncs", fsyncs),
            );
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
        if let Some(event) = operating {
            log.emit(
                event
                    .value("events", r.events)
                    .value("ingress_batches", b.batches)
                    .value("ingress_batch_max", b.max)
                    .value("core_fsyncs", fsyncs),
            );
        }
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
    if state.model.is_none() || state.control.is_none()
    {
        return (Reason::GateBlockedNoStrategy, None);
    }
    if state.requests.budget.blocked_until_ms > wall_ms() {
        return (Reason::GateBlockedRequestCooldown, None);
    }
    (Reason::GateOpen, None)
}
impl Watch {
    pub fn observe(&mut self, log: &RunLog, state: &mm_core::engine::State, now_ns: u64, interval: Duration) {
        if !log.enabled() {
            return;
        }
        // Event-driven, plus a slow re-check for time-based expiry.
        let due = self
            .last_check
            .is_none_or(|t| t.elapsed() >= interval);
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
    config: &Config,
    origin: Instant,
    base_ns: u64,
    config_hash: &str,
    values: &[(&'static str, i128)],
) -> (RunLog, Option<Guard>) {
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
        if guard.finish().is_none() {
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
        let private = record.body.private();
        let slot = usize::from(private);
        if let crate::stream::Body::Ended { reason, .. } = &record.body {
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
                    .detail(record.body.kind()),
            );
            self.epochs[slot] = Some(record.connection);
        }
    }
}

/// Logs completed transport outcomes and rejected or unknown commands.
pub(crate) fn note_dispatch(log: &RunLog, outcome: &crate::execution::DispatchOutcome, state: &mm_core::engine::State) {
    use mm_core::engine::CommandStatus as S;
    let intent = state.commands.get(&outcome.command_id);
    let ack = outcome.response_hash.as_deref().is_some_and(|hash| {
        intent.and_then(|intent| intent.receipt.as_ref()).is_some_and(|receipt| {
            receipt.outcome.confirms_command() && receipt.evidence == hash
        })
    });
    log.emit(Event::new(Category::Command, Reason::CommandDispatchFinished)
        .command(outcome.command_id)
        .state_sequence(state.sequence)
        .value("transport_started", u8::from(outcome.sent))
        .value("exchange_ack", u8::from(ack))
        .diagnostic(serde_json::json!({
            "origin": intent.map(|i|i.origin),
            "decision_sequence": intent.and_then(|i|i.decision_sequence),
            "decision_sha256": intent.and_then(|i|i.decision_certificate.as_ref()).map(|c|&c.decision_sha256),
            "action": intent.map(|i|&i.command.action),
            "prepared_ns": intent.map(|i|i.created_ns),
            "attempt_ns": intent.and_then(|i|i.attempted_ns),
            "sent_ns": intent.and_then(|i|i.sent_ns),
        })));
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
