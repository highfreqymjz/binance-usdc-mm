Warning: truncated output (original token count: 56392)
Total output lines: 5313

//! Single-writer, exchange-neutral control/FSM/ledger/WAL transaction boundary.
//! Adapters consume durable commands and return evidence; this module never
//! authenticates, opens sockets, or derives facts from model predictions.
use crate::{
    Result,
    contracts::Contract,
    joint::control::{Action, Command, Delivered, Plan},
    journal::{Class, Format, Journal, TailPolicy, TornTail},
    ledger::{Ledger, Trade},
    orders::{Order, Pending},
    risk::RiskMandate,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Halt latched when the core journal passes its soft byte watermark.
pub const WAL_BUDGET_HALT: &str = "wal_budget";
/// Structure version of the serialized `State`, stored in every checkpoint.
/// Bump it with any change to what `State` serializes (a field added,
/// removed, renamed or retyped, anywhere inside it): a checkpoint of
/// another version is refused as incompatible instead of failing its
/// round-trip check. Pinned by `tests/fixtures/state-v<N>.ckpt`.
///
/// - 1: the state as first checkpointed.
/// - 2: `joint::qvi::Decision` carries `advantage` and `epsilon_a`.
/// - 3: `request_budget::RequestBudget` carries `throttle` and `throttle_streak`.
/// - 4: `Config` carries `price_band_gate`; `Contract` may carry `price_band`.
/// - 5: `ledger::Trade` may carry `fee_residual` (the exact rounding of a fee
///   reported finer than the money unit).
/// - 6: `safety::Safety` carries `confirmed`; `safety::Policy` may carry
///   `renewal_interval_ms`.
/// - 7: `ledger::Ledger` may carry `cash_residuals` (the exact rounding of a
///   cash event reported finer than the money unit).
/// - 8: `ledger::Ledger` may carry `capital_events` (the cash events that are
///   transfers, conversions or bonuses, left out of the loss limit); a
///   delivered time is matched to the clock in integer nanoseconds
///   (`same_instant`), and `Event::ContinuousEvidence` may carry `now_ns`;
///   the fee gate admits a quote that only reduces inventory on its own leg;
///   `AccountHealth` may carry `position_equity` (an isolated position's own
///   equity, held against maintenance plus the exit reserve).
/// - 8: the same structure, three changes in what existing events do when
///   applied, so a version 7 state replayed with this source could differ:
///   the loss limit, consumed loss and admission wealth check use the exact
///   cash (booked cash less the accumulated rounding residuals);
///   `Event::Ticker`, `Event::PublicTrade` and `Event::OfficialMark` no
///   longer clear the account health, and an official mark re-marks it
///   (margin and loss judged at the latest mark, the safety interlock's
///   view re-derived, consumed loss ratcheted); and reconciliation no
///   longer reports a prepared placement never sent as
///   `missing_known_order`.
/// - 9: `qvi::ErrorBudget` carries an `event_tail` term and every term is an
///   `ErrorTerm` with its source (no bare number); the continuous
///   `Artifact` names its `baseline_action`, and a continuous decision is
///   gated on the paired advantage over it; `State` carries
///   `continuous_batch_time`, and `ContinuousEvidence` on a scheduled flow
///   counts labelled batches from it within the law's declared receipt
///   jitter (side evidence does not step the law). The continuous
///   `Artifact`'s parametric `Execution` may carry a mode `catalog`; after
///   an intervention `ContinuousEvidence` is conditioned on the baseline
///   flow only; `State` carries `continuous_likelihood` and the journal
///   record of `ContinuousEvidence` its audit `log_likelihood`.
///   `Config::fee_gate` may carry an `adverse_selection` admission table
///   and the continuous `Artifact` an `adverse_selection_sha256` (audit
///   C3; the same batch, so the version stays 9).
/// - 10: the continuous `Artifact` may carry a receding-horizon `clock`
///   (decisions at a fixed value time, reviews mapped back onto the kernel
///   clock); `qvi_runtime::Feature` has `QuoteEdge`; an execution catalog
///   names the side of every unresolved command and has a `post-waiting`
///   side state, so catalog mode signatures differ from version 9's.
/// - 10: `qvi::ErrorBudget` carries an `online_step` term (source
///   `OnlineStepHalving`) for the online hold step; the continuous
///   `Artifact` may carry a `restricted_value` (the no-new-risk value the
///   decision gate compares risk-increasing actions with), and
///   `qvi::Decision::advantage`/`epsilon_a` are taken against it.
/// - 11: the continuous `Artifact` may carry a `gated_value` (the gated
///   value Û with the gate bound it was solved for, `qvi::Gated`): the
///   continuation the online decision ranks every candidate with; without
///   it no new risk is admitted.
/// - 12: the gated value Û is solved with eroded admissions (a risk action
///   counts at a node only where every node sharing a cell with it admits
///   it, at the adjacent slice times too) on a time grid containing every
///   slice time of the released value, and the online gate also requires
///   the admission at every interpolation stencil node; a Û of version 11
///   would count on admissions the online gate now refuses. In the same
///   version (same branch): the gated value carries its own error budget;
///   `belief_qvi::Model` may carry `truncated_axes` (derived from the
///   binding's feature types) and a `TruncationExtension` error source an
///   `exit` bound; a value solved before keeps dropping moves beyond a
///   truncated end instead of valuing them as exits. Fifth solver review
///   (same branch, still 12): the erosion also requires the admission at
///   the centre of every cell around a node (`qvi::Gated`), so a Û solved
///   before counts on admissions the online margin test refuses inside a
///   cell.
pub const STATE_VERSION: u32 = 12;
/// Longest operator note of an operator event (`Event::ClearRequestCooldown`).
pub const MAXIMUM_OPERATOR_NOTE_CHARS: usize = 1000;
/// Halts an operator may release offline (`Event::ClearOperatorHalt`):
/// Binance `ALGO_UPDATE`-family events (orders this system never places
/// and the open-order reads cannot see) and `MARGIN_CALL`. No other halt.
pub const OPERATOR_CLEARED_HALTS: [&str; 2] = ["external_algo_order", "margin_call"];
fn check_operator_note(note: &str, what: &str) -> Result<()> {
    if note.trim().is_empty()
        || note.chars().count() > MAXIMUM_OPERATOR_NOTE_CHARS
        || note.chars().any(char::is_control)
    {
        return Err(format!(
            "{what} needs an operator note of 1 to {MAXIMUM_OPERATOR_NOTE_CHARS} printable \
             characters"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub contract: Contract,
    pub mandate: RiskMandate,
    pub initial_cash: i128,
    /// Concurrent nonterminal orders; resolved evidence is retained for replay.
    pub maximum_orders: usize,
    pub maximum_book_levels: usize,
    pub maximum_frame_facts: usize,
    pub maximum_sources: usize,
    /// Concurrent unresolved intents, not lifetime turnover.
    pub maximum_commands: usize,
    pub requests: crate::request_budget::ManagedRequests,
    pub safety_policy: crate::safety::Policy,
    /// Static fee gate on quote admission (#61).
    #[serde(default)]
    pub fee_gate: FeeGate,
    /// Venue price band check on quote admission (`Contract::price_band`).
    #[serde(default)]
    pub price_band_gate: PriceBandGate,
}
/// With a contract price band (Binance `PERCENT_PRICE`), a post or amend is
/// admitted, and sent, only while its price lies inside the band around the
/// official mark, narrowed by `safety_margin_bp`, and that mark was received
/// at most `maximum_mark_age_ms` before. Otherwise it is withheld like a
/// quote that fails the fee gate: it waits and lapses unsent, or, prepared,
/// is withdrawn. Cancels and reduces are never gated; a contract without a
/// band is not gated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PriceBandGate {
    /// Narrows the band on the side it binds, in bp (10 = 0.1 %).
    pub safety_margin_bp: u32,
    /// Oldest official mark the band is computed from.
    pub maximum_mark_age_ms: u64,
}
impl Default for PriceBandGate {
    fn default() -> Self {
        Self {
            safety_margin_bp: 10,
            maximum_mark_age_ms: 3_000,
        }
    }
}
impl PriceBandGate {
    pub fn validate(&self) -> Result<()> {
        if self.safety_margin_bp >= 10_000
            || self.maximum_mark_age_ms == 0
            || self.maximum_mark_age_ms.checked_mul(1_000_000).is_none()
        {
            return Err("invalid price band gate".into());
        }
        Ok(())
    }
}
/// A risk-increasing post or amend needs spread capture plus the conservative
/// post-fill displacement to exceed its maker fee and margin. A versioned
/// adverse-selection table is required for such a quote; missing cells withhold it.
/// A quote that can only reduce inventory preserves the single-leg comparison
/// against taking the opposite touch, including taker fees. The model separately
/// prices adverse selection and holding inventory for that reducing decision.
/// Cancels and emergency reduces remain available independently of this gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FeeGate {
    pub enabled: bool,
    /// Added to the maker fee rate, in 1/1000 bp (100 = 0.1 bp).
    pub safety_margin_millibp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adverse_selection: Option<crate::joint::adverse_selection::GateTable>,
}
impl Default for FeeGate {
    fn default() -> Self {
        Self {
            enabled: true,
            safety_margin_millibp: 100,
            adverse_selection: None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountHealth {
    pub observed_ns: u64,
    pub valid_until_ns: u64,
    pub mark_price: i64,
    pub equity: i128,
    pub free_margin: i128,
    /// The bound position's own equity when the venue margins it in
    /// isolation (Binance ISOLATED: the position's `isolatedWallet` plus
    /// `unRealizedProfit`), in money atoms: what the venue liquidates on.
    /// It must cover maintenance plus the exit reserve
    /// (`Contract::maintenance_and_exit`). None when the account's `equity`
    /// margins the position (cross margin). Left out when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_equity: Option<i128>,
    pub reconciled_position: i64,
    pub facts_version: u64,
    pub public_valid_until_ns: u64,
    pub private_valid_until_ns: u64,
    pub strategy_valid_until_ns: u64,
    pub transport_valid_until_ns: u64,
    pub book_epoch: u64,
    pub book_sequence: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandStatus {
    Waiting,
    Prepared,
    Attempted,
    Unknown,
    Confirmed,
    DefinitivelyRejected,
    Reconciled,
    Rejected,
    Abandoned,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Intent {
    pub command: Command,
    pub status: CommandStatus,
    pub created_ns: u64,
    pub expires_ns: u64,
    pub rule_version: u64,
    pub account_version: u64,
    pub resolved_evidence: Option<String>,
    pub receipt: Option<Receipt>,
    pub request_serial: Option<u64>,
    pub previous_price: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedOrder {
    pub order: Order,
    pub generation: u64,
    pub price: i64,
    pub reduce_only: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub command_id: u64,
    pub accepted: bool,
    /// Authoritative cumulative order evidence in quantity atoms.
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub evidence: String,
}
/// How far a latched emergency may go. Cancelling and refusing new risk is
/// always allowed; sending a reduce-only order needs an explicit risk trigger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ExitTier {
    #[default]
    CancelOnly,
    Reduce,
}
impl ExitTier {
    /// Built-in reasons that require inventory to be reduced: loss/margin
    /// limits, the end of the model session and a watchdog takeover. Every
    /// other reason (model faults, stale inputs, private-stream or driver
    /// faults, shutdown, unknown operator reasons) only cancels and stops new
    /// risk; an operator flattens with `TripReduce`.
    pub fn of(reason: &str) -> Self {
        match reason {
            "mark_loss_limit"
            | "risk_budget_exceeded"
            | "session_expired"
            | "watchdog_takeover" => Self::Reduce,
            _ => Self::CancelOnly,
        }
    }
}
/// The emergency the kernel derived, with the reasons that selected its tier
/// and whatever inventory the accompanying plan leaves in place.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafeExit {
    pub tier: ExitTier,
    pub reasons: Vec<String>,
    /// Signed ledger inventory not covered by the plan's reduce command.
    pub residual_position: i64,
    /// Why the residual is not being reduced now; None when it is zero.
    pub residual_reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    OfficialMark(crate::facts::OfficialMark),
    ReferencePrice(crate::facts::OfficialMark),
    PublicTrade(crate::facts::PublicTrade),
    Ticker(crate::facts::Ticker),
    ReplaceObservedModel {
        artifact: Box<crate::joint::qvi_runtime::Artifact>,
        initial: Box<crate::joint::qvi::State>,
        received: Box<Delivered>,
        previous_artifact_hash: String,
        evidence_hash: String,
        expected_sequence: u64,
        now_ns: u64,
    },

    /// Causal local queue/execution prior. Its evidence identity is persisted;
    /// it cannot reset an active filter or replenish session risk resources.
    ObservedPrior {
        initial: Box<crate::joint::qvi::State>,
        received: Box<Delivered>,
        model_hash: String,
        evidence_hash: String,
        now_ns: u64,
    },

    ServiceRenewed {
        id: u64,
        now_ns: u64,
        countdown_ms: u64,
        evidence_hash: String,
    },
    ServiceAttempt(crate::service::Attempt),
    ServiceResponse {
        id: u64,
        raw: String,
    },
    RequestExclusiveWindows {
        time: crate::request_budget::TimeRange,
        exclusive_since_ms: u64,
        proof_hash: String,
    },
    RetireRequests {
        time: crate::request_budget::TimeRange,
    },
    ServiceResult {
        id: u64,
        evidence_hash: Option<String>,
    },
    Initialize(Box<Config>),
    /// Opaque adapter/environment/deployment identity, immutable for this WAL.
    BindAdapter {
        fingerprint: String,
    },
    ContractChanged {
        contract: Box<Contract>,
    },
    RequestPolicyChanged {
        version: u64,
        limits: BTreeMap<String, crate::request_budget::Limit>,
        command_costs: BTreeMap<String, crate::request_budget::Costs>,
    },
    Reconciliation(Box<crate::recovery::Snapshot>),
    ClearTrip {
        reason: String,
        reconciliation_hash: String,
    },
    TransportEvidence {
        command_id: u64,
        evidence_hash: String,
    },
    EvidenceFrame(Box<crate::input::Frame>),
    /// Network receive time remains inside the frame; only apply time advances
    /// the single-writer clock. A delayed cross-source record is not fresh data.
    EvidenceApplied {
        frame: Box<crate::input::Frame>,
        applied_ns: u64,
        /// The frame arrived on the public connection and proves it alive at
        /// its receive time; the kernel then refreshes derived feed health.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        public_transport: bool,
    },
    ModelFault {
        reason: String,
    },
    /// Recoverable loss of model support: drops the posterior and every unsent
    /// risk-increasing intent. It does not halt; the session rewarms from the
    /// release under its declared bound.
    ModelUnavailable {
        reason: String,
        now_ns: u64,
    },
    BookSnapshot(crate::facts::Snapshot),
    BookDelta(crate::facts::Delta),
    BookInvalid {
        reason: String,
    },
    InstallContinuous {
        artifact: Box<crate::joint::qvi_runtime::Artifact>,
        risk_resources: Vec<f64>,
    },
    ContinuousEvidence {
        flow_id: String,
        label: Option<String>,
        received: Delivered,
        options: crate::joint::belief_qvi::Propagation,
        /// The kernel clock of `received`, in integer nanoseconds; its
        /// `time` must be this instant (`same_instant`). Journals written
        /// before it was recorded leave it out and the clock is recovered
        /// from `time` (`seconds_ns`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        now_ns: Option<u64>,
        /// Audit only, never an input: the log-likelihood of this batch as
        /// the kernel computed it when it applied the event, written into
        /// the journal record (`Engine::apply` fills it in). Replay
        /// recomputes it into `State::continuous_likelihood` and ignores
        /// this value. Callers pass None.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        log_likelihood: Option<f64>,
    },
    ContinuousDecision {
        proposal: Box<crate::joint::qvi_runtime::Proposal>,
        delivered: Delivered,
    },
    DeadmanRequested {
        now_ns: u64,
    },
    DeadmanConfirmed {
        now_ns: u64,
        generation: u64,
        countdown_ms: u64,
    },
    ChargeExperiment {
        id: String,
        loss: i128,
    },
    Health(AccountHealth),
    HealthSystem {
        health: crate::health::SystemHealth,
        receive_ns: u64,
    },
    Prepare {
        plan: Plan,
        now_ns: u64,
        expires_ns: u64,
    },
    Attempt {
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    },
    RequestCounters {
        time: crate::request_budget::TimeRange,
        counters: Vec<crate::request_budget::CounterSnapshot>,
    },
    /// Venue usage counters reported on one response, by budget dimension.
    RequestObserved {
        time: crate::request_budget::TimeRange,
        used: std::collections::BTreeMap<String, u64>,
    },
    ProtectRequests {
        costs: crate::request_budget::Costs,
    },
    RequestCooldown {
        until_server_ms: u64,
    },
    /// A rate-limited response produced no later than `upper_server_ms`
    /// (`ban`: an IP ban, HTTP 418). The cooldown follows
    /// `request_budget::ThrottlePolicy`; a `Retry-After` is honoured as given.
    RequestThrottled {
        upper_server_ms: u64,
        retry_after_ms: Option<u64>,
        ban: bool,
    },
    /// The first successful response after a throttle cooldown ended,
    /// produced no earlier than `lower_server_ms`: the next throttle's
    /// cooldown starts from the first step again.
    RequestThrottleSettled {
        lower_server_ms: u64,
    },
    /// Operator release of the persisted request cooldown that ends at
    /// `blocked_until_ms` (as read by the operator), with the operator's
    /// note on why the venue limit is known to be lifted. Refused when no
    /// cooldown, or another one, is recorded.
    ClearRequestCooldown {
        blocked_until_ms: u64,
        note: String,
    },
    /// Offline operator release of a halt that no reconciliation clears and
    /// only an operator may (`OPERATOR_CLEARED_HALTS`), after checking the
    /// account at the venue, with the operator's note. Refused for any
    /// other halt and when `reason` is not latched. The account is locked
    /// again (`reconciliation_required`): a complete reconciliation must
    /// follow before any new risk.
    ClearOperatorHalt {
        reason: String,
        note: String,
    },
    CompleteSession,
    ExpireUnsent {
        now_ns: u64,
    },
    /// A prepared post or amend whose half spread no longer covers the maker
    /// fee and margin (`State::fee_gate`, checked again at the send) is
    /// withdrawn unsent. Refused while the quote still passes the gate.
    WithdrawUnsent {
        command_id: u64,
        now_ns: u64,
    },
    Timeout {
        command_id: u64,
    },
    Receipt(Receipt),
    /// Venue evidence that an order with no command pending reached a final
    /// state: a deadman cancel, liquidation, administrative cancel, expiry,
    /// or a side effect of a command already resolved as rejected. Its
    /// cumulative quantities must be the kernel's: executions are booked
    /// first, from their own records. Evidence is an order update/history or
    /// an individual order status read after acceptance, never the absence
    /// of an order from an active-order snapshot.
    OrderClosed {
        order_id: u64,
        generation: u64,
        total: i64,
        filled: i64,
        evidence: String,
    },
    /// The venue refused a reduce-only order because it would not reduce its
    /// venue and ledger disagree about inventory. Follows the refusal receipt.
    ReduceRefused {
        command_id: u64,
        now_ns: u64,
    },
    Fill {
        order_id: u64,
        trade: Trade,
    },
    Cash {
        id: String,
        delta: i128,
        /// The amount as the venue reported it minus `delta`, exactly, in
        /// `10^-18` money units, when it has more decimals than the money
        /// unit (`crate::rounded_atoms`); see `Ledger::cash_event`.
        /// Left out when zero.
        #[serde(default, skip_serializing_if = "crate::ledger::is_zero")]
        residual: i128,
        /// A transfer, conversion or bonus: booked as cash, but no trading
        /// gain or loss, so left out of the loss limit and protected floor
        /// (`Ledger::trading_wealth`). Left out when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        capital: bool,
    },
    Trip {
        reason: String,
    },
    /// A halt whose declared disposition is to reduce inventory, e.g. an
    /// operator request to flatten. `Trip` alone never escalates an unknown
    /// reason beyond cancelling.
    TripReduce {
        reason: String,
    },
    /// Kernel-derived emergency plan together with its tier and reasons. The
    /// event is rejected unless it equals what this state derives itself.
    SafeExit {
        exit: SafeExit,
        plan: Plan,
        now_ns: u64,
        expires_ns: u64,
    },
    Restart,
    /// After a `Restart`: the previous run of a service without account
    /// access stopped cleanly (its evidence WAL ends with a clean stop
    /// record, `evidence_sequence`), so its `shutdown_requested` halt is not
    /// an incident. Refused unless that halt is latched and the kernel holds
    /// no exposure at all: flat, every order terminal, no command waiting,
    /// prepared, attempted or unknown. A service with account access clears
    /// it only through a complete reconciliation (`ClearTrip`).
    ClearCleanShutdown {
        evidence_sequence: u64,
    },
    /// The service's monotonic clock and the wall clock diverged (the host
    /// slept, or the process was suspended or stalled): time passed that
    /// the kernel clock did not see. Derived health is dropped, the position
    /// is no longer confirmed, and a confirmed deadman renewal is treated as
    /// possibly expired at the venue, so nothing is posted before it is
    /// renewed. A renewal still unconfirmed stays to be reconciled.
    ClockDiscontinuity {
        mono_gap_ns: u64,
        wall_gap_ns: i64,
    },
}
/// Halt latched when the service is asked to stop.
pub const SHUTDOWN_HALT: &str = "shutdown_requested";
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub reference_price: Option<crate::facts::OfficialMark>,
    #[serde(default)]
    pub official_mark: Option<crate::facts::OfficialMark>,
    #[serde(default)]
    pub last_service_id: u64,
    #[serde(default)]
    pub model_fault: Option<String>,
    /// Why the posterior is absent and must be rewarmed; never a halt.
    #[serde(default)]
    pub model_unavailable: Option<String>,
    /// Durable count of available -> unavailable transitions in this WAL.
    #[serde(default)]
    pub model_outages: u64,
    /// Clock of the prior the current posterior started from.
    #[serde(default)]
    pub continuous_since_ns: Option<u64>,
    #[serde(default)]
    pub services: BTreeMap<u64, crate::service::Record>,
    #[serde(default)]
    pub adapter_binding: Option<String>,
    pub config: Config,
    pub ledger: Ledger,
    pub book: crate::facts::Book,
    pub orders: imbl::OrdMap<u64, ManagedOrder>,
    pub commands: imbl::OrdMap<u64, Intent>,
    pub health: Option<AccountHealth>,
    #[serde(default)]
    pub system_health: Option<crate::health::SystemHealth>,
    pub continuous: Option<crate::joint::qvi_runtime::Artifact>,
    pub last_continuous: Option<crate::joint::qvi_runtime::Proposal>,
    pub continuous_resources: Vec<f64>,
    pub continuous_state: Option<crate::joint::qvi::State>,
    pub continuous_time: Option<f64>,
    /// Receive time of the last labelled model batch (or of the prior): the
    /// clock a scheduled batch law counts its batches from. Unlike
    /// `continuous_time`, side evidence and decisions do not move it.
    pub continuous_batch_time: Option<f64>,
    /// Log-likelihood record of the last continuous evidence and the
    /// running total over this journal (audit and online misfit monitor;
    /// no decision reads it).
    #[serde(default)]
    pub continuous_likelihood: Option<LikelihoodRecord>,
    pub safety: crate::safety::Safety,
    pub halted: BTreeSet<String>,
    pub sequence: u64,
    pub clock_ns: u64,
    pub source_sequences: BTreeMap<String, (u64, String)>,
    #[serde(default)]
    pub source_receive_ns: BTreeMap<String, u64>,
    pub recovery: Option<crate::recovery::Report>,
    pub transport_evidence: BTreeMap<u64, String>,
    pub requests: crate::request_budget::ManagedRequests,
    pub last_public_trade: Option<crate::facts::PublicTrade>,
    pub last_ticker: Option<crate::facts::Ticker>,
    /// The ledger position agreed with a complete account snapshot and no
    /// trip, timeout, restart or rule change has cast doubt on it since.
    /// Own fills keep it true: they move ledger and account together.
    #[serde(default)]
    pub position_confirmed: bool,
    /// Active halts declared with `TripReduce`.
    #[serde(default)]
    pub reduce_halts: BTreeSet<String>,
    /// Consecutive `ReduceRefused` since the last accepted reduce.
    #[serde(default)]
    pub reduce_refusals: u32,
    /// No reduce is planned before this instant after a refusal.
    #[serde(default)]
    pub reduce_retry_ns: u64,
}
/// Log-likelihood the released model gave the received evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LikelihoodRecord {
    /// Receive time of the last evidence (model seconds).
    pub time: f64,
    pub flow_id: String,
    pub label: Option<String>,
    /// Log-likelihood of the last evidence: the no-event survival over the
    /// gap plus the log intensity of its label, or the log probability of a
    /// scheduled batch; 0 for side evidence on a scheduled law.
    pub log_likelihood: f64,
    /// Evidence events counted in this journal.
    pub batches: u64,
    /// Sum of `log_likelihood` over them.
    pub cumulative: f64,
}
/// Halt latched once `MAXIMUM_REDUCE_REFUSALS` reduces have been refused as
/// not reducing: cancel-only from then on, inventory left to an operator.
pub const REDUCE_REFUSED_HALT: &str = "reduce_refused_repeatedly";
pub const MAXIMUM_REDUCE_REFUSALS: u32 = 3;
/// Backoff after the first refusal, doubled for each further one.
pub const REDUCE_REFUSAL_BACKOFF_NS: u64 = 1_000_000_000;
impl State {
    pub fn new(config: Config) -> Result<Self> {
        config.contract.validate()?;
        config.mandate.validate()?;
        config.price_band_gate.validate()?;
        if let Some(table) = &config.fee_gate.adverse_selection {
            table.validate()?;
        }
        if config.maximum_orders == 0
            || config.maximum_commands == 0
            || config.maximum_frame_facts == 0
            || config.maximum_sources == 0
            || config.initial_cash < 0
        {
            return Err("invalid core resource bounds".into());
        }
        let ledger = Ledger::with_contract(&config.contract, config.initial_cash)?;
        let requests = config.requests.clone();
        let safety = crate::safety::Safety::new(config.safety_policy.clone())?;
        let book = crate::facts::Book::new(*config.contract.units(), config.maximum_book_levels)?;
        Ok(Self {
            official_mark: None,
            reference_price: None,
            model_fault: None,
            model_unavailable: None,
            model_outages: 0,
            continuous_since_ns: None,
            last_service_id: 0,
            services: BTreeMap::new(),
            adapter_binding: None,
            config,
            ledger,
            book,
            orders: imbl::OrdMap::new(),
            commands: imbl::OrdMap::new(),
            health: None,
            system_health: None,
            continuous: None,
            last_continuous: None,
            continuous_resources: Vec::new(),
            continuous_state: None,
            continuous_time: None,
            continuous_batch_time: None,
            continuous_likelihood: None,
            safety,
            halted: BTreeSet::from(["reconciliation_required".into()]),
            sequence: 0,
            clock_ns: 0,
            source_sequences: BTreeMap::new(),
            source_receive_ns: BTreeMap::new(),
            recovery: None,
            transport_evidence: BTreeMap::new(),
            requests,
            last_public_trade: None,
            last_ticker: None,
            position_confirmed: false,
            reduce_halts: BTreeSet::new(),
            reduce_refusals: 0,
            reduce_retry_ns: 0,
        })
    }
    fn clock(&mut self, now: u64) -> Result<()> {
        if now < self.clock_ns {
            return Err("core monotonic clock regression".into());
        }
        self.clock_ns = now;
        Ok(())
    }
    fn reconciled(&self, now: u64) -> Result<&AccountHealth> {
        let health = self
            .health
            .as_ref()
            .ok_or("missing reconciled account facts")?;
        if now < health.observed_ns
            || now >= health.valid_until_ns
            || self.ledger.missing_fees() != 0
            || health.reconciled_position != self.ledger.position
            || self.halted.contains("reconciliation_required")
        {
            return Err("stale or unresolved core facts".into());
        }
        Ok(health)
    }
    fn healthy(&self, now: u64) -> Result<&AccountHealth> {
        if !self.halted.is_empty() {
            return Err("core risk halt active".into());
        }
        if let Some(h) = &self.system_health
            && !h.risk_usable(now)
        {
            return Err("risk feeds not usable".into());
        }
        self.reconciled(now)
    }
    fn check_delivered(&self, delivered: &Delivered, now: u64) -> Result<()> {
        let lot = self.config.contract.units().lot;
        let money_scale = 10_f64.powi(i32::from(self.config.contract.money_decimals));
        if !same_instant(delivered.time, now)
            || self.ledger.position % lot != 0
            || delivered.inventory != self.ledger.position / lot
            || !delivered.cash.is_finite()
            || delivered.cash != self.ledger.cash_product_atoms as f64 / money_scale
        {
            return Err(
                "controller observations disagree with authoritative ledger or clock".into(),
            );
        }
        if !delivered.reference.is_finite()
            || delivered.reference <= 0.0
            || !delivered.market_source_time.is_finite()
            || delivered.market_source_time > delivered.time
        {
            return Err("invalid causal public observation".into());
        }
        for (observed, canonical) in [
            (&delivered.bids, &self.book.bids),
            (&delivered.asks, &self.book.asks),
        ] {
            for (price, quantity) in observed {
                let price = price
                    .checked_mul(self.config.contract.units().tick)
                    .ok_or("observed price overflow")?;
                let quantity = quantity
                    .checked_mul(lot)
                    .ok_or("observed quantity overflow")?;
                if quantity <= 0 || canonical.get(&price) != Some(&quantity) {
                    return Err("model depth differs from canonical public evidence".into());
                }
            }
        }
        for (id, order) in &self.orders {
            // An unacknowledged placement is reachable exposure, not a
            // delivered live order. Pending amendments retain confirmed totals.
            let remaining = if order.order.terminal
                || matches!(order.order.pending, Pending::Place | Pending::UnknownPlace)
            {
                0
            } else {
                order.order.total - order.order.filled
            };
            if remaining % lot != 0
                || delivered.remaining.get(id).copied().unwrap_or(0) != remaining / lot
            {
                return Err("controller order facts disagree with FSM".into());
            }
        }
        if delivered
            .remaining
            .iter()
            .any(|(id, quantity)| *quantity != 0 && !self.orders.contains_key(id))
        {
            return Err("controller contains an unregistered live order".into());
        }
        Ok(())
    }
    fn units(&self, price: i64, lots: i64) -> Result<(i64, i64)> {
        Ok((
            price
                .checked_mul(self.config.contract.units().tick)
                .ok_or("price overflow")?,
            lots.checked_mul(self.config.contract.units().lot)
                .ok_or("quantity overflow")?,
        ))
    }
    /// The latest mark: the official mark when it was received after the
    /// account health, else the health's own.
    fn latest_mark(&self) -> Option<i64> {
        match (&self.health, &self.official_mark) {
            (Some(h), Some(m)) if m.receive_ns > h.observed_ns => Some(m.price_atoms),
            (Some(h), _) => Some(h.mark_price),
            (None, m) => m.as_ref().map(|m| m.price_atoms),
        }
    }
    /// The account health judged at the latest mark (`latest_mark`): the
    /// mark-to-market loss since the health's mark is taken from its equity
    /// and free margin, and so is any rise in the held position's margin;
    /// a gain is never credited. A market frame thus never clears the
    /// account health (FINAL_SYSTEM_DESIGN 15.6.1), and nothing that
    /// depends on the mark is judged at an older one.
    fn marked(&self, h: &AccountHealth) -> Result<AccountHealth> {
        let mark = self.latest_mark().unwrap_or(h.mark_price);
        let mut updated = h.clone();
        if mark == h.mark_price {
            return Ok(updated);
        }
        let decimals = self.config.contract.money_decimals;
        let loss = self
            .ledger
            .trading_wealth(mark, decimals)?
            .checked_sub(self.ledger.trading_wealth(h.mark_price, decimals)?)
            .ok_or("mark change overflow")?
            .min(0);
        let held = self
            .ledger
            .position
            .checked_abs()
            .ok_or("position overflow")?;
        let margin = |price| -> Result<i128> {
            self.config
                .contract
                .required_margin(self.config.contract.notional(price, held)?)
        };
        let rise = margin(mark)?
            .checked_sub(margin(h.mark_price)?)
            .ok_or("margin change overflow")?
            .max(0);
        updated.mark_price = mark;
        updated.equity = h.equity.checked_add(loss).ok_or("equity overflow")?;
        updated.free_margin = h
            .free_margin
            .checked_add(loss)
            .and_then(|m| m.checked_sub(rise))
            .ok_or("free margin overflow")?;
        updated.position_equity = h
            .position_equity
            .map(|own| own.checked_add(loss).ok_or("position equity overflow"))
            .transpose()?;
        Ok(updated)
    }
    /// The safety interlock's view of the account health at the latest mark.
    fn safety_health(&self, h: &AccountHealth) -> Result<crate::safety::Health> {
        let marked = self.marked(h)?;
        let notional = self.config.contract.notional(
            marked.mark_price,
            self.ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?,
        )?;
        let (isolated_equity, maintenance_and_exit) = self.position_margin(&marked, notional)?;
        Ok(crate::safety::Health {
            observed_at_ms: h.observed_ns / 1_000_000,
            public_valid_until_ms: h.public_valid_until_ns / 1_000_000,
            private_valid_until_ms: h.private_valid_until_ns / 1_000_000,
            strategy_valid_until_ms: h.strategy_valid_until_ns / 1_000_000,
            account_valid_until_ms: h.valid_until_ns / 1_000_000,
            transport_valid_until_ms: h.transport_valid_until_ns / 1_000_000,
            book_epoch: h.book_epoch,
            book_sequence: h.book_sequence,
            mark: marked.mark_price,
            rules_version: self.config.contract.identity.rules_version,
            isolated_equity,
            maintenance_and_exit,
            free_margin: marked.free_margin,
        })
    }
    /// Loss already consumed at `mark`: it ratchets up and is never
    /// replenished (`Safety::consumed_loss`).
    fn consume_loss_at(&mut self, mark: i64) -> Result<()> {
        let loss = self
            .config
            .initial_cash
            .checked_sub(
                self.ledger
                    .trading_wealth(mark, self.config.contract.money_decimals)?,
            )
            .ok_or("loss overflow")?
            .max(0);
        self.safety.consumed_loss = self.safety.consumed_loss.max(loss);
        Ok(())
    }
    fn check_risk(&self, now: u64) -> Result<()> {
        let h = self.marked(self.healthy(now)?)?;
        let active: Vec<_> = self.orders.values().filter(|o| !o.order.terminal).collect();
        if active.len() > self.config.maximum_orders {
            return Err("active order capacity exceeded".into());
        }
        let (low, high) =
            crate::orders::exposure_of(self.ledger.position, active.iter().map(|o| &o.order))?;
        self.config.mandate.exposure(low, high)?;
        let quantity = low
            .checked_abs()
            .ok_or("exposure overflow")?
            .max(high.checked_abs().ok_or("exposure overflow")?);
        let price = active.iter().map(|o| o.price).fold(h.mark_price, i64::max);
        let notional = self.config.contract.notional(price, quantity)?;
        let margin = self.config.contract.required_margin(notional)?;
        let position_notional = self.config.contract.notional(
            h.mark_price,
            self.ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?,
        )?;
        let existing_margin = self.config.contract.required_margin(position_notional)?;
        if margin > h.equity || margin.saturating_sub(existing_margin) > h.free_margin {
            return Err("reachable prefix violates account margin".into());
        }
        let (own, needed) = self.position_margin(&h, position_notional)?;
        if own < needed {
            return Err("position equity below its margin requirement".into());
        }
        // Trading wealth: transfers in or out neither widen nor use up the
        // mandate (`Ledger::trading_wealth`).
        let wealth = self
            .ledger
            .trading_wealth(h.mark_price, self.config.contract.money_decimals)?;
        let loss = self
            .config
            .initial_cash
            .checked_sub(wealth)
            .ok_or("wealth overflow")?
            .max(0);
        if wealth < self.config.mandate.protected_product_atoms
            || loss > self.config.mandate.maximum_loss_product_atoms
        {
            return Err("wealth loss mandate exceeded".into());
        }
        Ok(())
    }
    /// The equity that margins the open position and what it must cover:
    /// an isolated position's own equity against maintenance plus the exit
    /// reserve, or (cross margin) the account equity against the required
    /// margin.
    fn position_margin(&self, h: &AccountHealth, notional: i128) -> Result<(i128, i128)> {
        Ok(match h.position_equity {
            Some(own) => (own, self.config.contract.maintenance_and_exit(notional)?),
            None => (h.equity, self.config.contract.required_margin(notional)?),
        })
    }
    /// Side-effect-free FSM/prefix compilation for the controller. Does not
    /// admit a send, consume a request token or mutate the authoritative state.
    pub fn preview_plan(&self, plan: &Plan, now_ns: u64, expires_ns: u64) -> Result<Self> {
        let mut next = self.clone();
        next.prepare(plan, now_ns, expires_ns)?;
        Ok(next)
    }
    fn prepare(&mut self, plan: &Plan, now: u64, expires: u64) -> Result<()> {
        self.clock(now)?;
        if expires <= now {
            return Err("expired core intent".into());
        }
        // Only identities referenced by this bounded candidate matter to its
        // DAG. Retained turnover history need not be copied for each preview.
        let prior = plan
            .commands
            .iter()
            .flat_map(|c| std::iter::once(c.id).chain(c.after_ack.iter().copied()))
            .filter(|id| self.commands.contains_key(id))
            .collect();
        plan.validate_after(&prior)?;
        if self
            .commands
            .values()
            .filter(|intent| {
                matches!(
                    intent.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
            })
            .count()
            .checked_add(plan.commands.len())
            .ok_or("command capacity overflow")?
            > self.config.maximum_commands
        {
            return Err("pending command capacity exceeded".into());
        }
        for command in &plan.commands {
            if self.commands.contains_key(&command.id) {
                return Err("duplicate core command identity".into());
            }
            let cancel = matches!(command.action, Action::Cancel { .. });
            let version = if cancel {
                self.health.as_ref().map_or(0, |h| h.facts_version)
            } else if matches!(command.action, Action::Reduce { .. }) {
                // Reducing needs a confirmed position, not fresh health, fees
                // or a clean order reconciliation: those only gate new risk.
                if !self.position_confirmed {
                    return Err("reduce requires a reconciled position".into());
                }
                self.health.as_ref().map_or(0, |h| h.facts_version)
            } else {
                self.healthy(now)?.facts_version
            };
            if command.after_ack.iter().any(|id| {
                self.commands.get(id).is_some_and(|i| {
                    matches!(i.status, CommandStatus::Rejected | CommandStatus::Abandoned)
                })
            }) {
                return Err("dependency definitively failed".into());
            }
            self.commands.insert(
                command.id,
                Intent {
                    command: command.clone(),
                    status: CommandStatus::Waiting,
                    created_ns: now,
                    expires_ns: expires,
                    rule_version: self.config.contract.identity.rules_version,
                    account_version: version,
                    resolved_evidence: None,
                    receipt: None,
                    request_serial: None,
                    previous_price: None,
                },
            );
        }
        self.activate_ready(now)?;
        if plan.commands.iter().any(|c| {
            self.commands
                .get(&c.id)
                .is_some_and(|i| i.status == CommandStatus::Abandoned)
        }) {
            return Err("control plan contains an illegal execution prefix".into());
        }
        Ok(())
    }
    fn activate_ready(&mut self, now: u64) -> Result<()> {
        let ids: Vec<_> = self.commands.keys().copied().collect();
        for id in ids {
            let intent = self.commands[&id].clone();
            if intent.status != CommandStatus::Waiting {
                continue;
            }
            if intent.command.after_ack.iter().any(|d| {
                self.commands.get(d).is_some_and(|i| {
                    matches!(i.status, CommandStatus::Rejected | CommandStatus::Abandoned)
                })
            }) {
                self.commands.get_mut(&id).ok_or("missing intent")?.status =
                    CommandStatus::Abandoned;
                continue;
            }
            if !intent.command.after_ack.iter().all(|d| {
                self.commands
                    .get(d)
                    .is_some_and(|i| i.status == CommandStatus::Confirmed)
            }) {
                continue;
            }
            if (matches!(
                intent.command.action,
                Action::Post { .. } | Action::Amend { .. }
            ) && (self.healthy(now).is_err()
                || self.quote_gate(&intent.command.action, now).is_err()))
                || (matches!(intent.command.action, Action::Reduce { .. })
                    && !self.position_confirmed)
            {
                continue;
            }
            // A fact event must never be rejected because a subsequent command
            // is now illegal. Activation failures abandon only the unsent child.
            let mut trial = self.clone();
            match trial.activate(&intent, now) {
                Ok(()) => {
                    trial.commands.get_mut(&id).ok_or("missing intent")?.status =
                        CommandStatus::Prepared;
                    *self = trial;
                }
                Err(reason) => {
                    let item = self.commands.get_mut(&id).ok_or("missing intent")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason);
                }
            }
        }
        Ok(())
    }
    /// A model that books adverse selection must book the estimate the fee
    /// gate admits quotes with: otherwise the decision and the admission
    /// would disagree about the same fills.
    fn check_adverse_selection_estimate(
        &self,
        artifact: &crate::joint::qvi_runtime::Artifact,
    ) -> Result<()> {
        let Some(estimate) = &artifact.adverse_selection_sha256 else {
            return Ok(());
        };
        let gate = self
            .config
            .fee_gate
            .adverse_selection
            .as_ref()
            .map(|t| &t.estimate_sha256);
        if gate != Some(estimate) {
            return Err(
                "model release and fee gate name different adverse selection estimates".into(),
            );
        }
        Ok(())
    }
    /// Both quote admission gates (`fee_gate`, `price_band_gate`) for a
    /// post or amend at `now_ns`: checked when it is activated, when it is
    /// sent and by the scheduler, which withdraws a prepared quote that
    /// fails either.
    pub fn quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        self.fee_gate(action)?;
        self.price_band_gate(action, now_ns)
    }
    /// Side (positive buys) and price in ticks of a post or amend; `None`
    /// for cancels and reduces.
    fn quote_side_price(&self, action: &Action) -> Result<Option<(i64, i64)>> {
        Ok(match action {
            Action::Post { side, price, .. } => Some((i64::from(*side), *price)),
            Action::Amend { key, price, .. } => Some((
                self.orders
                    .get(&key.id)
                    .ok_or("unknown amend order")?
                    .order
                    .side,
                *price,
            )),
            Action::Cancel { .. } | Action::Reduce { .. } => None,
        })
    }
    /// The venue price band (`PriceBandGate`) for a post or amend at its
    /// price, against the official mark as of `now_ns`.
    pub fn price_band_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        let Some(band) = &self.config.contract.price_band else {
            return Ok(());
        };
        let Some((side, price)) = self.quote_side_price(action)? else {
            return Ok(());
        };
        let gate = &self.config.price_band_gate;
        let mark = self
            .official_mark
            .as_ref()
            .ok_or("no official mark for the price band: new quotes withheld")?;
        let maximum_age_ns = gate
            .maximum_mark_age_ms
            .checked_mul(1_000_000)
            .ok_or("price band mark age overflow")?;
        if now_ns.saturating_sub(mark.receive_ns) > maximum_age_ns {
            return Err("official mark too old for the price band: new quotes withheld".into());
        }
        let price = price
            .checked_mul(self.config.contract.units().tick)
            .ok_or("price overflow")?;
        if !band.admits(side, price, mark.price_atoms, gate.safety_margin_bp)? {
            return Err("quote outside the venue price band around the official mark".into());
        }
        Ok(())
    }
    /// The static fee gate (`FeeGate`) for a post or amend at its price.
    pub fn fee_gate(&self, action: &Action) -> Result<()> {
        let gate = &self.config.fee_gate;
        if !gate.enabled {
            return Ok(());
        }
        let Some((side, price)) = self.quote_side_price(action)? else {
            return Ok(());
        };
        let schedule = self
            .config
            .contract
            .fee_schedule
            .as_ref()
            .filter(|f| f.eligible)
            .ok_or("no eligible fee schedule: new quotes withheld")?;
        let tick = self.config.contract.units().tick;
        let price = i128::from(price)
            .checked_mul(i128::from(tick))
            .ok_or("price overflow")?;
        let bid = i128::from(
            *self
                .book
                .bids
                .last_key_value()
                .ok_or("missing canonical bid")?
                .0,
        );
        let ask = i128::from(
            *self
                .book
                .asks
                .first_key_value()
                .ok_or("missing canonical ask")?
                .0,
        );
        // Twice the distance from the mid, in price atoms.
        let twice_edge = i128::from(side) * (bid + ask - 2 * price);
        let fee = schedule
            .maker_fee_millibp
            .checked_add(gate.safety_margin_millibp)
            .ok_or("fee gate margin overflow")?;
        if self.quote_only_reduces(action, i128::from(side))? {
            // The leg that opened the inventory is already paid; this one
            // pays one maker fee. It is admitted while it is passive and
            // worth more than exiting now, crossing the half spread and
            // paying the taker fee at the touch it would take:
            // 2*side*(mid - p) - 2*fee*p > -(ask - bid) - 2*taker*touch,
            // in fee-rate units. Whether it is worth more than holding
            // (the inventory's marginal value) is the model's to decide.
            let passive = if side > 0 { price < ask } else { price > bid };
            if !passive {
                return Err("reducing quote at or through the opposite touch".into());
            }
            let denominator = crate::contracts::FEE_RATE_DENOMINATOR;
            let touch = if side > 0 { ask } else { bid };
            let value = twice_edge
                .checked_mul(denominator)
                .and_then(|v| v.checked_sub(2 * i128::from(fee) * price))
                .ok_or("fee gate overflow")?;
            let exit = (ask - bid)
                .checked_mul(denominator)
                .and_then(|v| v.checked_add(2 * i128::from(schedule.taker_fee_millibp) * touch))
                .ok_or("fee gate overflow")?;
            if value > -exit {
                return Ok(());
            }
            return Err("reducing quote worth less than exiting at the touch".into());
        }
        let quantity = |level: Option<(&i64, &i64)>| level.map_or(0, |(_, q)| i128::from(*q));
        crate::joint::adverse_selection::admit_passive_quote(
            schedule.maker_fee_millibp,
            gate.safety_margin_millibp,
            gate.adverse_selection.as_ref(),
            side,
            price,
            i128::from(tick),
            (bid, quantity(self.book.bids.last_key_value())),
            (ask, quantity(self.book.asks.first_key_value())),
        )
    }
    /// Whether a post or amend on `side` can only reduce the inventory:
    /// it is against the position, and with every other live order on its
    /// side fully filled the position does not reach past zero.
    fn quote_only_reduces(&self, action: &Action, side: i128) -> Result<bool> {
        let position = i128::from(self.ledger.position);
        if side * position >= 0 {
            return Ok(false);
        }
        let lot = i128::from(self.config.contract.units().lot);
        let (own, quantity) = match action {
            Action::Post { key, lots, .. } => (key.id, i128::from(*lots) * lot),
            Action::Amend {
                key, total_lots, ..
            } => {
                let order = &self.orders.get(&key.id).ok_or("unknown amend order")?.order;
                (
                    key.id,
                    i128::from(*total_lots) * lot - i128::from(order.filled),
                )
            }
            Action::Cancel { .. } | Action::Reduce { .. } => return Ok(false),
        };
        let others: i128 = self
            .orders
            .iter()
            .filter(|(id, o)| **id != own && i128::from(o.order.side) == side)
            .map(|(_, o)| i128::from(o.order.remaining_bound()))
            .sum();
        Ok(quantity > 0 && quantity + others <= position.abs())
    }
    fn activate(&mut self, intent: &Intent, now: u64) -> Result<()> {
        if now >= intent.expires_ns {
            return Err("unsent command expired".into());
        }
        let caps = &self.config.contract.capabilities;
        match &intent.command.action {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                if !caps.post_only
                    || self.orders.values().filter(|o| !o.order.terminal).count()
                        >= self.config.maximum_orders
                    || self.orders.contains_key(&key.id)
                {
                    return Err("unsupported post or reused order identity".into());
                }
                let (price, quantity) = self.units(*price, *lots)?;
                self.config.contract.limits.check(price, quantity, false)?;
                let bid = *self
                    .book
                    .bids
                    .last_key_value()
                    .ok_or("missing canonical bid")?
                    .0;
                let ask = *self
                    .book
                    .asks
                    .first_key_value()
                    .ok_or("missing canonical ask")?
                    .0;
                if (*side == 1 && price >= ask) || (*side == -1 && price <= bid) {
                    return Err("post-only command crosses canonical book".into());
                }
                self.orders.insert(
                    key.id,
                    ManagedOrder {
                        order: Order::new(i64::from(*side), quantity)?,
                        generation: key.generation,
                        price,
                        reduce_only: false,
                    },
                );
                self.check_risk(now)?;
            }
            Action::Cancel { key } => {
                if !caps.cancel {
                    return Err("cancel capability absent".into());
                }
                let order = self.orders.get_mut(&key.id).ok_or("unknown cancel order")?;
                if order.generation != key.generation {
                    return Err("stale cancel generation".into());
                }
                order.order.begin(Pending::Cancel)?;
            }
            Action::Amend {
                key,
                new_generation,
                price,
                total_lots,
            } => {
                if !caps.amend_loses_priority {
                    return Err("unsupported amendment semantics".into());
                }
                let (price, quantity) = self.units(*price, *total_lots)?;
                self.config.contract.limits.check(price, quantity, false)?;
                let order = self.orders.get_mut(&key.id).ok_or("unknown amend order")?;
                if order.generation != key.generation || *new_generation <= key.generation {
                    return Err("stale amend generation".into());
                }
                self.commands
                    .get_mut(&intent.command.id)
                    .ok_or("missing amendment intent")?
                    .previous_price = Some(order.price);
                order.order.begin(Pending::Amend {
                    new_total: quantity,
                })?;
                // Reserve both old and prospective price until definitive outcome.
                order.price = order.price.max(price);
                self.check_risk(now)?;
            }
            Action::Reduce { side, lots, limit } => {
                if self.orders.contains_key(&intent.command.id) {
                    return Err("reduce identity reused".into());
                }
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                self.check_reduce(intent.command.id, *side, quantity)?;
                // Bookkeeping price of a market order; never sent to the venue.
                let mark = self.latest_mark().unwrap_or(0);
                let price = if let Some(limit) = limit {
                    if !caps.reduce_only_limit {
                        return Err("reduce-only limit unsupported".into());
                    }
                    let price = limit
                        .checked_mul(self.config.contract.units().tick)
                        .ok_or("reduce price overflow")?;
                    self.config.contract.limits.check(price, quantity, true)?;
                    price
                } else {
                    if !…26392 tokens truncated…fied: Vec::new(),
            since,
        }
    }
    pub fn create(path: &Path, config: Config, max_record: usize) -> Result<Self> {
        let state = State::new(config.clone())?;
        let mut journal = Journal::create(path, max_record)?;
        journal.append(&Event::Initialize(Box::new(config)))?;
        Ok(Self::assemble(state, journal, path))
    }
    /// Offline: checkpoint the journal at `path` after record `through`, by
    /// a read-only replay (see `write_checkpoint_offline_report`).
    pub fn write_checkpoint_offline(
        path: &Path,
        max_record: usize,
        through: u64,
    ) -> Result<PathBuf> {
        Self::write_checkpoint_offline_report(path, max_record, Some(through)).map(|r| r.path)
    }
    /// Offline: checkpoint the journal at `path` after record `through`
    /// (None: its last record), by a read-only replay from the newest
    /// checkpoint that continues the chain up to there, or from record 1.
    /// The journal is not modified and may be in use (the temporary file is
    /// locked while it is written); a resume verifies the checkpoint against
    /// the chain like any other. Lets an existing (V1) journal, or one whose
    /// segments were put back after an upgrade, be checkpointed and archived.
    pub fn write_checkpoint_offline_report(
        path: &Path,
        max_record: usize,
        through: Option<u64>,
    ) -> Result<OfflineCheckpoint> {
        let format = Journal::reader(path, max_record)?.format();
        let mut skipped = Vec::new();
        for (sequence, candidate) in crate::checkpoint::list(path)? {
            if through.is_some_and(|t| sequence > t) {
                continue;
            }
            let checkpoint = match crate::checkpoint::load_checked(&candidate) {
                Ok(checkpoint) => checkpoint,
                Err(refusal) => {
                    skipped.push(format!("{}: {refusal}", candidate.display()));
                    continue;
                }
            };
            let mut replay = Replay::from(format, checkpoint)?;
            match replay_through(path, max_record, &mut replay, through) {
                Ok((state, at, hash)) => {
                    let replayed = replay.replayed;
                    return write_offline(
                        path,
                        (state, at, hash),
                        Some(sequence),
                        replayed,
                        skipped,
                    );
                }
                Err(reason) if replay.mismatch.is_some() => {
                    skipped.push(format!("{}: {reason}", candidate.display()));
                }
                Err(reason) => return Err(reason),
            }
        }
        if let Some(gap) = crate::journal::gap(path)? {
            return Err(format!(
                "no usable checkpoint at or before the requested record ({}); {}",
                if skipped.is_empty() {
                    "none exists".into()
                } else {
                    skipped.join("; ")
                },
                gap.describe(path)
            ));
        }
        let mut replay = Replay::scratch(format);
        let at = replay_through(path, max_record, &mut replay, through)?;
        let replayed = replay.replayed;
        write_offline(path, at, None, replayed, skipped)
    }
    /// Offline and read-only: verify the chain of the journal at `path` and
    /// every checkpoint beside it. Each checkpoint that decodes is replayed
    /// to the chain head; with `full_replay` (and every segment in place)
    /// the journal is also replayed from record 1 and compared with each
    /// checkpoint at its own record and at the head.
    pub fn verify_offline(
        path: &Path,
        max_record: usize,
        full_replay: bool,
    ) -> Result<ChainReport> {
        let format =
            Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?.format();
        let gap = crate::journal::gap(path)?;
        let mut report = ChainReport {
            format: format!("{format:?}"),
            state_version: STATE_VERSION,
            instrument: None,
            head_sequence: 0,
            torn_tail: None,
            gap: gap.clone(),
            checkpoints: Vec::new(),
            quarantined: crate::checkpoint::quarantined(path)?
                .into_iter()
                .map(|(p, _)| p)
                .collect(),
            temporaries: crate::checkpoint::temporaries(path)?,
            full_replay: None,
            resumable: false,
            consistent: true,
        };
        type At<'a> = Option<&'a mut dyn FnMut(u64, &State) -> Result<()>>;
        let pass = |replay: &mut Replay,
                    mut at: At<'_>|
         -> Result<(u64, [u8; 32], Option<TornTail>)> {
            let mut reader = Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?;
            for row in reader.by_ref() {
                let row = row?;
                replay.visit(&row)?;
                if let (Some(at), Some(state)) = (at.as_mut(), replay.state.as_ref()) {
                    at(row.sequence, state)?;
                }
            }
            let (next, hash) = reader.head();
            Ok((next, hash, reader.torn().cloned()))
        };
        for (sequence, candidate) in crate::checkpoint::list(path)? {
            let mut check = CheckpointCheck {
                sequence,
                path: candidate.clone(),
                status: CheckStatus::Verified,
                reason: None,
                digest: None,
                replayed: None,
                head_digest: None,
                full_replay_digest: None,
            };
            match crate::checkpoint::load_checked(&candidate) {
                Err(refusal) => {
                    check.status = match refusal {
                        crate::checkpoint::Refusal::Incompatible { .. } => {
                            CheckStatus::Incompatible
                        }
                        crate::checkpoint::Refusal::Invalid(_) => CheckStatus::Invalid,
                    };
                    check.reason = Some(refusal.to_string());
                }
                Ok(checkpoint) => {
                    check.digest = Some(crate::checkpoint::digest(&checkpoint.state)?);
                    report.instrument.get_or_insert_with(|| {
                        checkpoint.state.config.contract.identity.instrument.clone()
                    });
                    let mut replay = Replay::from(format, checkpoint)?;
                    let outcome = pass(&mut replay, None)
                        .and_then(|(next, hash, _)| replay.finish((next, hash)));
                    match outcome {
                        Ok((state, origin)) => {
                            check.replayed = Some(origin.replayed);
                            check.head_digest = Some(crate::checkpoint::digest(&state)?);
                        }
                        Err(reason) if replay.mismatch.is_some() => {
                            check.status = CheckStatus::NotInChain;
                            check.reason = Some(reason);
                        }
                        Err(reason) => return Err(reason),
                    }
                }
            }
            report.checkpoints.push(check);
        }
        if full_replay && gap.is_none() {
            let wanted: Vec<u64> = report
                .checkpoints
                .iter()
                .filter(|c| c.digest.is_some())
                .map(|c| c.sequence)
                .collect();
            let mut found = BTreeMap::new();
            let mut replay = Replay::scratch(format);
            let mut at = |sequence: u64, state: &State| -> Result<()> {
                if wanted.contains(&sequence) {
                    found.insert(sequence, crate::checkpoint::digest(state)?);
                }
                Ok(())
            };
            let (next, hash, torn) = pass(&mut replay, Some(&mut at))?;
            let (state, _) = replay.finish((next, hash))?;
            report.head_sequence = next - 1;
            report.torn_tail = torn;
            report
                .instrument
                .get_or_insert_with(|| state.config.contract.identity.instrument.clone());
            report.full_replay = Some(crate::checkpoint::digest(&state)?);
            for check in &mut report.checkpoints {
                check.full_replay_digest = found.get(&check.sequence).cloned();
            }
        } else {
            let mut reader = Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?;
            for row in reader.by_ref() {
                row?;
            }
            report.head_sequence = reader.head().0 - 1;
            report.torn_tail = reader.torn().cloned();
        }
        let heads: std::collections::BTreeSet<_> = report
            .checkpoints
            .iter()
            .filter_map(|c| c.head_digest.clone())
            .chain(report.full_replay.clone())
            .collect();
        report.consistent = heads.len() <= 1
            && report
                .checkpoints
                .iter()
                .all(|c| c.full_replay_digest.is_none() || c.full_replay_digest == c.digest);
        report.resumable = gap.is_none()
            || report
                .checkpoints
                .iter()
                .any(|c| c.status == CheckStatus::Verified);
        Ok(report)
    }
    /// Write kernel checkpoints under `policy` (None: never).
    pub fn set_checkpoint_policy(&mut self, policy: Option<CheckpointPolicy>) -> Result<()> {
        if let Some(policy) = &policy {
            policy.validate()?;
        }
        self.checkpoints = policy;
        Ok(())
    }
    /// A checkpoint interval has passed.
    pub fn checkpoint_due(&self) -> bool {
        self.checkpoints.is_some_and(|policy| {
            let (next, _) = self.journal.head();
            next.saturating_sub(self.since.0) >= policy.every_records
                || self.journal.appended_bytes().saturating_sub(self.since.1) >= policy.every_bytes
        })
    }
    /// Make every accepted record durable, write a checkpoint of the state at
    /// the chain head, drop checkpoints beyond the retained ones and archive
    /// the core journal segments the oldest retained checkpoint covers.
    /// Without a checkpoint policy only the checkpoint is written.
    pub fn checkpoint(&mut self) -> Result<CheckpointReport> {
        self.checkpoint_with(&mut |_| Ok(()))
    }
    /// As `checkpoint`; `step` runs after each step and an error from it
    /// stops there, as a crash would (fault injection).
    pub fn checkpoint_with(
        &mut self,
        step: &mut dyn FnMut(crate::checkpoint::Step) -> Result<()>,
    ) -> Result<CheckpointReport> {
        use crate::checkpoint::{self, Step};
        let retained = self.checkpoints.map(|p| p.retained);
        self.journal.commit()?;
        let (next, hash) = self.journal.head();
        // A failed attempt waits one interval before the next.
        self.since = (next, self.journal.appended_bytes());
        let sequence = next.checked_sub(1).ok_or("empty core journal")?;
        let bytes = checkpoint::encode(&self.state, sequence, hash)?;
        if let Some(policy) = self.checkpoints
            && bytes.len() as u64 > policy.maximum_bytes
        {
            return Err(format!(
                "checkpoint of {} bytes exceeds its bound of {} bytes",
                bytes.len(),
                policy.maximum_bytes
            ));
        }
        // This engine holds the writer lock: no checkpoint of its own is in
        // progress, and an offline writer's temporary file is locked.
        let removed_temporaries = checkpoint::remove_stale_temporaries(&self.path)?;
        let written = checkpoint::write_with(&self.path, sequence, &bytes, step);
        self.update_companion_bytes()?;
        let path = written?;
        self.verified.retain(|v| v.0 != sequence);
        self.verified.push((sequence, path.clone()));
        // Without a policy (a manual call) nothing is retired: only a
        // configured retention may end the full-replay path.
        let Some(retained) = retained else {
            step(Step::Pruned)?;
            step(Step::Archived)?;
            return Ok(CheckpointReport {
                sequence,
                path,
                bytes: bytes.len() as u64,
                removed: Vec::new(),
                archived: Vec::new(),
                archive_notes: Vec::new(),
                removed_temporaries,
            });
        };
        let keep = self.verified.len().saturating_sub(retained);
        self.verified.drain(..keep);
        let oldest = self.verified[0].0;
        let removed: Vec<PathBuf> = checkpoint::list(&self.path)?
            .into_iter()
            .filter(|(s, _)| *s < oldest)
            .map(|(_, p)| p)
            .collect();
        checkpoint::remove(&removed)?;
        self.update_companion_bytes()?;
        step(Step::Pruned)?;
        let archived = if self.verified.len() >= retained {
            self.journal.archive_through(oldest)
        } else {
            Ok(Vec::new())
        };
        let archive_notes = self.journal.take_archive_notes();
        let archived = archived?;
        step(Step::Archived)?;
        Ok(CheckpointReport {
            sequence,
            path,
            bytes: bytes.len() as u64,
            removed,
            archived,
            archive_notes,
            removed_temporaries,
        })
    }
    /// Delete the oldest archived core segments beyond `limit`, but only
    /// while at least the retained number of checkpoints this engine has
    /// verified against its chain, each covering every archived record,
    /// are on disk and still load. Deleting archived segments ends the
    /// full-replay path, so recovery then rests on those checkpoints alone.
    /// Ok(Err(reason)): nothing deleted, and why.
    pub fn prune_archive(
        &self,
        limit: crate::journal::ArchiveLimit,
    ) -> Result<std::result::Result<Vec<crate::journal::Pruned>, String>> {
        let Some(policy) = self.checkpoints else {
            return Ok(Err(
                "no checkpoint policy: archived segments are kept".into()
            ));
        };
        let covered = self.journal.first_retained_sequence().saturating_sub(1);
        let valid = self
            .verified
            .iter()
            .filter(|(sequence, path)| {
                *sequence >= covered
                    && crate::checkpoint::load(path).is_ok_and(|c| c.header.sequence == *sequence)
            })
            .count();
        if valid < policy.retained {
            return Ok(Err(format!(
                "{valid} of {} retained checkpoints covering record {covered} are on disk and \
                 valid: archived segments are kept",
                policy.retained
            )));
        }
        crate::journal::prune_archive(&self.path, limit).map(Ok)
    }
    /// Count this journal's checkpoint files against its byte budget.
    fn update_companion_bytes(&mut self) -> Result<()> {
        let bytes = crate::checkpoint::companion_bytes(&self.path)?;
        self.journal.set_companion_bytes(bytes);
        Ok(())
    }
    /// (Journal bytes, checkpoint bytes) the core byte budget counts.
    pub fn journal_budget_bytes(&self) -> (u64, u64) {
        (self.journal.bytes_written(), self.journal.companion_bytes())
    }
    /// See `Journal::set_segment_bytes`.
    pub fn set_journal_segment_bytes(&mut self, limit: Option<u64>) -> Result<()> {
        self.journal.set_segment_bytes(limit)
    }
    pub fn set_journal_maximum_bytes(&mut self, limit: u64) -> Result<()> {
        self.journal.set_maximum_bytes(limit)
    }
    /// See `Journal::set_reserves`. Near the soft watermark the engine latches
    /// `WAL_BUDGET_HALT`, so the scheduler turns to cancel/reduce work while the
    /// remaining bytes can still record it.
    pub fn set_journal_reserves(&mut self, soft: u64, reserved: u64) -> Result<()> {
        self.journal.set_reserves(soft, reserved)
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    /// Enable (Some) or disable (None) group commit. While enabled, the
    /// records `deferrable` admits are not fsynced one by one; they become
    /// durable with the next durable record, `commit_pending`, or a bound in `group`.
    /// Off by default: every record is durable when `apply` returns.
    pub fn set_group_commit(&mut self, group: Option<crate::journal::GroupCommit>) -> Result<()> {
        if let Some(group) = group {
            self.journal.set_group_commit(group)?;
        } else {
            self.journal.commit()?;
        }
        self.group = group.is_some();
        Ok(())
    }
    /// Runs before every core fsync; see `Journal::set_barrier`.
    pub fn set_journal_barrier(&mut self, barrier: crate::journal::Barrier) {
        self.journal.set_barrier(barrier);
    }
    /// Make every accepted record durable.
    pub fn commit_pending(&mut self) -> Result<()> {
        self.journal.commit()
    }
    pub fn commit_due(&self) -> bool {
        self.journal.commit_due()
    }
    /// See `Journal::routine_headroom_exhausted`: public market records may
    /// soon be refused by the core WAL's safety reserve.
    pub fn routine_headroom_exhausted(&self) -> bool {
        self.journal.routine_headroom_exhausted()
    }
    pub fn pending_records(&self) -> usize {
        self.journal.pending_records()
    }
    /// Batch fsyncs of the core journal since it was opened (`Journal::fsyncs`).
    pub fn journal_fsyncs(&self) -> u64 {
        self.journal.fsyncs()
    }
    /// Whether `event` may be group-committed. Only observations qualify:
    /// public market evidence, derived feed health and posterior updates.
    /// None of them is an external effect, and every external effect is
    /// preceded by a durable record (`Attempt`, `ServiceAttempt`, ...) whose
    /// fsync covers all records before it. Halts, plans, sends, responses,
    /// account evidence and model faults stay durable at once.
    pub fn deferrable(&self, event: &Event) -> bool {
        self.group
            && match event {
                Event::EvidenceFrame(_) | Event::EvidenceApplied { .. } => {
                    self.journal_class(event) == Class::Routine
                }
                Event::OfficialMark(_)
                | Event::ReferencePrice(_)
                | Event::PublicTrade(_)
                | Event::Ticker(_)
                | Event::BookSnapshot(_)
                | Event::BookDelta(_)
                | Event::HealthSystem { .. }
                | Event::ContinuousEvidence { .. } => true,
                // Account-query bookkeeping (recovery reads): reads cannot
                // change venue state, a restarted budget is not ready until
                // its windows roll over (`RequestBudget::after_restart`), and
                // a query worker is started only after its attempt is
                // durable (`service::AsyncReads::launch`). Every later send's
                // durable attempt, and every reconciliation, commits them
                // first. Throttles and deadman records stay durable at once.
                Event::ServiceAttempt(attempt) => attempt.kind == crate::service::Kind::Query,
                Event::ServiceResponse { id, .. } | Event::ServiceResult { id, .. } => self
                    .state
                    .services
                    .get(id)
                    .is_some_and(|r| r.attempt.kind == crate::service::Kind::Query),
                Event::RequestExclusiveWindows { .. } | Event::RequestObserved { .. } => true,
                _ => false,
            }
    }
    /// Byte-budget class of an event. Only records that can add or re-enable
    /// exposure are Risk; public market data is Routine; everything an exit,
    /// reconciliation or halt needs is Safety.
    pub fn journal_class(&self, event: &Event) -> Class {
        let public = |frame: &crate::input::Frame| {
            use crate::input::Fact;
            !frame.source.starts_with("private")
                && frame.facts.iter().all(|fact| {
                    matches!(
                        fact,
                        Fact::OfficialMark(_)
                            | Fact::ReferencePrice(_)
                            | Fact::PublicTrade(_)
                            | Fact::Ticker(_)
                            | Fact::BookSnapshot(_)
                            | Fact::BookDelta(_)
                    )
                })
        };
        match event {
            Event::Attempt { command_id, .. } => {
                match self
                    .state
                    .commands
                    .get(command_id)
                    .map(|i| &i.command.action)
                {
                    Some(Action::Cancel { .. } | Action::Reduce { .. }) => Class::Safety,
                    _ => Class::Risk,
                }
            }
            Event::ContinuousDecision { .. }
            | Event::InstallContinuous { .. }
            | Event::ReplaceObservedModel { .. }
            | Event::ObservedPrior { .. } => Class::Risk,
            Event::ClearTrip { reason, .. } if reason == WAL_BUDGET_HALT => Class::Risk,
            Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } if public(frame) => {
                Class::Routine
            }
            Event::OfficialMark(_)
            | Event::ReferencePrice(_)
            | Event::PublicTrade(_)
            | Event::Ticker(_)
            | Event::BookSnapshot(_)
            | Event::BookDelta(_)
            | Event::ContinuousEvidence { .. } => Class::Routine,
            _ => Class::Safety,
        }
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        // One maximum frame early, so the halt is durable before any Risk
        // record can be refused for budget.
        if self.journal.risk_headroom_exhausted() && !self.state.halted.contains(WAL_BUDGET_HALT) {
            self.commit(Event::Trip {
                reason: WAL_BUDGET_HALT.into(),
            })?;
        }
        self.commit(event)
    }
    fn commit(&mut self, event: Event) -> Result<u64> {
        let mut next = self.state.clone();
        next.apply_inner(&event)?;
        // The journal record of an evidence event carries the
        // log-likelihood the kernel just computed (audit, not an input).
        let event = match event {
            Event::ContinuousEvidence {
                flow_id,
                label,
                received,
                options,
                now_ns,
                ..
            } => Event::ContinuousEvidence {
                flow_id,
                label,
                received,
                options,
                now_ns,
                log_likelihood: next
                    .continuous_likelihood
                    .as_ref()
                    .map(|r| r.log_likelihood),
            },
            event => event,
        };
        let class = self.journal_class(&event);
        let payload = wire(Some(&self.state), self.journal.format(), &event)?;
        let sequence = if self.deferrable(&event) {
            self.journal.append_deferred(&payload, class)?
        } else {
            self.journal.append_class(&payload, class)?
        };
        self.state = next;
        Ok(sequence)
    }
    /// Returning a command is the durable handoff boundary. Failure after this
    /// point is UNKNOWN; no automatic retry or replay of external effects.
    pub fn take_command(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<Command> {
        self.apply(Event::Attempt {
            command_id,
            now_ns,
            accounting_time,
        })?;
        Ok(self.state.commands[&command_id].command.clone())
    }
    #[cfg(feature = "offline-model-tools")]
    pub fn compile_continuous(
        &mut self,
        program: &crate::joint::compile::Program,
        risk_resources: Vec<f64>,
    ) -> Result<crate::joint::compile::Compiled> {
        if !program
            .identity
            .same_market_rules(&self.state.config.contract.identity)
        {
            return Err("compiler program account/product identity mismatch".into());
        }
        let compiled = program.compile()?;
        self.install_continuous(compiled.artifact.clone(), risk_resources)?;
        Ok(compiled)
    }
    pub fn install_continuous(
        &mut self,
        artifact: crate::joint::qvi_runtime::Artifact,
        risk_resources: Vec<f64>,
    ) -> Result<u64> {
        self.apply(Event::InstallContinuous {
            artifact: Box::new(artifact),
            risk_resources,
        })
    }
    pub fn decide_continuous(
        &mut self,
        delivered: Delivered,
        now_ns: u64,
    ) -> Result<crate::joint::qvi_runtime::Proposal> {
        let state = self.state.clone();
        let artifact = self
            .state
            .continuous
            .as_mut()
            .ok_or("continuous value artifact missing")?;
        let proposal = artifact.propose(&state, &delivered, now_ns)?;
        self.apply(Event::ContinuousDecision {
            proposal: Box::new(proposal.clone()),
            delivered,
        })?;
        Ok(proposal)
    }
    /// Compute a released-policy proposal from the current public information
    /// state without applying an action or touching command/order state.
    /// The returned plan is diagnostic only and is never journaled as a send.
    pub fn observe_continuous(
        &mut self,
        delivered: Delivered,
        now_ns: u64,
    ) -> Result<crate::joint::qvi_runtime::Proposal> {
        let state = self.state.clone();
        self.state
            .continuous
            .as_mut()
            .ok_or("continuous value artifact missing")?
            .propose_observation(&state, &delivered, now_ns)
    }
    /// The command part of [`State::exit_plan`] at the kernel clock; empty
    /// when no emergency is latched or nothing can be sent yet.
    pub fn emergency_plan(&self, first_command_id: u64) -> Result<Plan> {
        Ok(self
            .state
            .exit_plan(self.state.clock_ns, first_command_id)?
            .map_or_else(
                || Plan {
                    commands: Vec::new(),
                },
                |(_, plan)| plan,
            ))
    }
    pub fn resume(path: &Path, max_record: usize) -> Result<Self> {
        Self::resume_with_policy(path, max_record, TailPolicy::Strict).map(|(engine, _)| engine)
    }
    /// Reconstruct the last verified state without taking a writer lock or
    /// changing the journal, checkpoints, or temporary files. Startup callers
    /// use this to check persisted identity before recovery is allowed to
    /// repair a tail or append the restart event.
    pub fn inspect_state(path: &Path, max_record: usize) -> Result<State> {
        let mut last_refusal = None;
        for (_, candidate) in crate::checkpoint::list(path)? {
            let checkpoint = match crate::checkpoint::load_checked(&candidate) {
                Ok(checkpoint) => checkpoint,
                Err(reason) => {
                    last_refusal = Some(reason.to_string());
                    continue;
                }
            };
            let mut reader = Journal::reader(path, max_record)?;
            let mut replay = Replay::from(reader.format(), checkpoint)?;
            let attempt: Result<()> = reader.try_for_each(|record| {
                let record = record?;
                replay.visit(&record)?;
                Ok(())
            });
            if let Err(reason) = attempt {
                last_refusal = Some(reason.to_string());
                continue;
            }
            match replay.finish(reader.head()) {
                Ok((state, _)) => return Ok(state),
                Err(reason) => last_refusal = Some(reason),
            }
        }

        let mut reader = Journal::reader(path, max_record)?;
        let mut replay = Replay::scratch(reader.format());
        let replayed: Result<()> = reader.try_for_each(|record| {
            let record = record?;
            replay.visit(&record)?;
            Ok(())
        });
        replayed?;
        replay
            .finish(reader.head())
            .map(|(state, _)| state)
            .map_err(|reason| {
                last_refusal.map_or(reason.clone(), |prior| format!("{prior}; {reason}"))
            })
    }
    /// As `resume`; under `TailPolicy::RepairTorn` an incomplete final record
    /// is quarantined and dropped before replay, and reported to the caller.
    pub fn resume_with_policy(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
    ) -> Result<(Self, Option<TornTail>)> {
        Self::resume_report(path, max_record, policy).map(|r| (r.engine, r.repaired))
    }
    /// Resume from the newest checkpoint that verifies and continues this
    /// chain, replaying only the records after it; a checkpoint that fails
    /// any check is reported and the next older one tried, then a full
    /// replay, which needs every record since the first. The state is never
    /// taken from a checkpoint the journal does not confirm.
    pub fn resume_report(path: &Path, max_record: usize, policy: TailPolicy) -> Result<Resumed> {
        let mut rejected = Vec::new();
        // Refused for good (damaged, foreign, not this chain): quarantined
        // once the resume holds the writer lock and has succeeded.
        let mut refused = Vec::new();
        let mut repaired = None;
        // Intact checkpoints of another state version: kept, and named in
        // the refusal when a full replay is impossible.
        let mut incompatible = Vec::new();
        for (_, candidate) in crate::checkpoint::list(path)? {
            let checkpoint = match crate::checkpoint::load_checked(&candidate) {
                Ok(checkpoint) => checkpoint,
                Err(refusal @ crate::checkpoint::Refusal::Incompatible { .. }) => {
                    rejected.push(format!("{}: {refusal}", candidate.display()));
                    incompatible.push(refusal.to_string());
                    continue;
                }
                Err(reason) => {
                    rejected.push(format!("{}: {reason}", candidate.display()));
                    refused.push(candidate);
                    continue;
                }
            };
            let sequence = checkpoint.header.sequence;
            // The format is the journal's own; a mismatch fails the replay.
            let format = Journal::reader(path, max_record)?.format();
            let mut replay = Replay::from(format, checkpoint)?;
            let attempt = Journal::resume_with_policy(path, max_record, policy, |record| {
                replay.visit(record).map(|_| ())
            });
            let outcome = attempt.map(|(journal, torn)| {
                repaired = repaired.take().or(torn);
                let head = journal.head();
                (journal, head)
            });
            match outcome {
                Ok((journal, head)) => match replay.finish(head) {
                    Ok((state, mut origin)) => {
                        origin.rejected = rejected;
                        let mut engine = Self::assemble(state, journal, path);
                        engine.verified.push((sequence, candidate));
                        engine.hygiene(&refused, &mut origin)?;
                        engine.apply(Event::Restart)?;
                        return Ok(Resumed {
                            engine,
                            repaired,
                            origin,
                        });
                    }
                    Err(reason) => {
                        rejected.push(format!("{}: {reason}", candidate.display()));
                        refused.push(candidate);
                    }
                },
                Err(reason) if replay.mismatch.is_some() => {
                    rejected.push(format!("{}: {reason}", candidate.display()));
                    refused.push(candidate);
                }
                Err(reason) => return Err(reason),
            }
        }
        // No checkpoint can be used: a full replay needs every record from
        // the first. Say which segments it lacks rather than fail on them.
        if let Some(gap) = crate::journal::gap(path)? {
            let why = match (incompatible.first(), rejected.is_empty()) {
                (Some(first), _) => format!("{first}. "),
                (None, true) => "no checkpoint of this journal exists. ".into(),
                (None, false) => {
                    format!("every checkpoint was refused ({}). ", rejected.join("; "))
                }
            };
            return Err(format!(
                "core journal records missing (archived without a usable checkpoint): {why}{}",
                gap.describe(path)
            ));
        }
        let format = Journal::reader(path, max_record)?.format();
        let mut replay = Replay::scratch(format);
        // Replay inside the visitor: a repair happens only after every complete
        // record has been accepted by the state machine.
        let (journal, torn) = Journal::resume_with_policy(path, max_record, policy, |record| {
            replay.visit(record).map(|_| ())
        })?;
        let (state, mut origin) = replay.finish(journal.head())?;
        origin.rejected = rejected;
        let mut engine = Self::assemble(state, journal, path);
        engine.hygiene(&refused, &mut origin)?;
        engine.apply(Event::Restart)?;
        Ok(Resumed {
            engine,
            repaired: repaired.or(torn),
            origin,
        })
    }
    /// After a successful resume, under the writer lock: quarantine the
    /// checkpoints it refused, delete stale temporary files, and count the
    /// checkpoint files against the byte budget.
    fn hygiene(&mut self, refused: &[PathBuf], origin: &mut ResumeOrigin) -> Result<()> {
        for path in refused {
            origin
                .quarantined
                .push(crate::checkpoint::quarantine(path)?);
        }
        origin.removed_temporaries = crate::checkpoint::remove_stale_temporaries(&self.path)?;
        self.update_companion_bytes()
    }
}

/// The controller's time, in seconds, of the kernel clock `ns`: the one
/// projection every delivered observation is built with
/// (`contracts::delivered`). Integer nanoseconds stay authoritative; the
/// seconds are derived from them, never the other way round when the
/// nanoseconds are known.
pub(crate) fn ns_seconds(ns: u64) -> f64 {
    ns as f64 / 1e9
}
/// `seconds` is the controller time of the kernel clock `ns`: its exact
/// projection, or (as journals were checked before) within a thousandth of
/// a nanosecond of it on the way back.
pub(crate) fn same_instant(seconds: f64, ns: u64) -> bool {
    seconds == ns_seconds(ns) || near_ns(seconds) == Some(ns)
}
/// The check every timestamp had to pass before: `seconds` times 10^9 is
/// within 10^-3 of an integer. Past 2^43 ns (about 2.44 h) the f64 spacing
/// is wider than that and an inexact product always fails it.
fn near_ns(seconds: f64) -> Option<u64> {
    let nanos = seconds * 1e9;
    (nanos.is_finite()
        && nanos >= 0.0
        && nanos < u64::MAX as f64
        && (nanos - nanos.round()).abs() <= 1e-3)
        .then(|| nanos.round() as u64)
}
/// The kernel clock whose projection (`ns_seconds`) is `seconds`, for a
/// record that carries only the seconds. Unique below about 97 days (2^53
/// ns / 2^30, where one f64 second still separates nanoseconds); past it,
/// two clocks may share one projection and the clock is refused unless the
/// old check names one.
fn seconds_ns(seconds: f64) -> Result<u64> {
    let nanos = seconds * 1e9;
    if !nanos.is_finite() || nanos < 0.0 || nanos >= u64::MAX as f64 {
        return Err("core timestamp cannot be represented in nanoseconds".into());
    }
    let guess = nanos.round() as u64;
    let mut found = None;
    for ns in guess.saturating_sub(4)..=guess.saturating_add(4) {
        if ns_seconds(ns) == seconds {
            if found.is_some() {
                found = None;
                break;
            }
            found = Some(ns);
        }
    }
    found
        .or_else(|| near_ns(seconds))
        .ok_or_else(|| "core timestamp cannot be represented in nanoseconds".into())
}
/// The first kernel clock at or after the controller time `seconds`: the
/// least `ns` with `ns_seconds(ns) >= seconds`, so that `now >= it` exactly
/// when `ns_seconds(now) >= seconds`.
fn first_ns_at(seconds: f64) -> Result<u64> {
    let nanos = (seconds * 1e9).ceil();
    if !nanos.is_finite() || nanos < 0.0 || nanos >= (u64::MAX - 8) as f64 {
        return Err("core timestamp cannot be represented in nanoseconds".into());
    }
    let mut ns = nanos as u64;
    while ns > 0 && ns_seconds(ns - 1) >= seconds {
        ns -= 1;
    }
    while ns_seconds(ns) < seconds {
        ns += 1;
    }
    Ok(ns)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Work {
    Reconcile,
    ExpireUnsent {
        at_ns: u64,
    },
    /// `Event::WithdrawUnsent` for this prepared quote.
    Withdraw {
        command_id: u64,
    },
    RefreshPublicBook,
    RefreshHealth,
    RenewDeadman,
    DecideContinuous {
        at_ns: u64,
    },
    Submit {
        command_id: u64,
    },
    Emergency {
        plan: Plan,
        #[serde(default)]
        exit: SafeExit,
    },
    FinishSession,
    WaitUntil {
        at_ns: u64,
    },
}
impl Engine {
    /// Scheduler is deliberately independent of network I/O. It emits work
    /// from durable facts and the QVI's timer; an adapter never chooses prices,
    /// quantities, TTL or recovery authority.
    pub fn next_work(&self, now_ns: u64, next_command_id: u64) -> Result<Work> {
        if now_ns < self.state.clock_ns {
            return Err("scheduler clock regression".into());
        }
        if self.state.commands.values().any(|c| {
            matches!(c.status, CommandStatus::Waiting | CommandStatus::Prepared)
                && now_ns >= c.expires_ns
        }) {
            return Ok(Work::ExpireUnsent { at_ns: now_ns });
        }
        // Safe exit first: cancels and reduce-only orders wait for neither
        // reconciliation, a public book refresh nor fresh health.
        let exit = self.state.exit_plan(now_ns, next_command_id)?;
        if let Some((exit, plan)) = &exit
            && !plan.commands.is_empty()
        {
            return Ok(Work::Emergency {
                plan: plan.clone(),
                exit: exit.clone(),
            });
        }
        let exit = exit.map(|(exit, _)| exit);
        // Latched emergency with nothing to send now: report the residual.
        let idle = |exit: Option<SafeExit>| Work::Emergency {
            plan: Plan {
                commands: Vec::new(),
            },
            exit: exit.unwrap_or_default(),
        };
        if self
            .state
            .commands
            .values()
            .any(|c| matches!(c.status, CommandStatus::Unknown))
        {
            return Ok(Work::Reconcile);
        }
        if self.state.book.invalid.is_some() {
            return Ok(Work::RefreshPublicBook);
        }
        if self.state.halted.contains("reconciliation_required")
            || exit
                .as_ref()
                .is_some_and(|e| e.residual_reason.as_deref() == Some("position_unconfirmed"))
        {
            return Ok(Work::Reconcile);
        }
        if !self.state.halted.is_empty() {
            return Ok(idle(exit));
        }
        let health = match &self.state.health {
            Some(h)
                if now_ns < h.valid_until_ns
                    && now_ns < h.public_valid_until_ns
                    && now_ns < h.private_valid_until_ns =>
            {
                h
            }
            _ => return Ok(Work::RefreshHealth),
        };
        if now_ns >= health.strategy_valid_until_ns {
            return Ok(idle(exit));
        }
        if self.state.session_expired(now_ns)? {
            return Ok(if self.state.session_settled() {
                Work::FinishSession
            } else {
                idle(exit)
            });
        }
        // No send is automatically replayed. Attempted commands need a response
        // or an explicit timeout event, even when a scheduler is called twice.
        for (id, command) in &self.state.commands {
            if command.status == CommandStatus::Prepared && now_ns < command.expires_ns {
                if matches!(
                    command.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                ) {
                    if self
                        .state
                        .quote_gate(&command.command.action, now_ns)
                        .is_err()
                    {
                        return Ok(Work::Withdraw { command_id: *id });
                    }
                    let mut safety = self.state.safety.clone();
                    safety.tick(now_ns / 1_000_000)?;
                    if !safety.armed() {
                        return renewal_work(&safety);
                    }
                }
                return Ok(Work::Submit { command_id: *id });
            }
        }
        // Renewed on its interval, armed or not, so that lost renewals are
        // retried while the venue's countdown still runs; never while one
        // is in flight.
        let mut safety = self.state.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if safety.renewal_due() || !safety.armed() {
            return renewal_work(&safety);
        }
        if let Some(artifact) = &self.state.continuous {
            // A decision holds until its review, unless the execution mode it
            // was taken for (after its own intervention) has since changed:
            // an acknowledgement, fill or cancel is decided on at once.
            let at_ns = match &self.state.last_continuous {
                Some(last)
                    if self.state.continuous_state.as_ref().map(|s| s.mode)
                        == Some(decided_mode(artifact, &last.decision)?) =>
                {
                    first_ns_at(last.decision.next_review)?
                }
                _ => now_ns,
            };
            return Ok(if now_ns >= at_ns {
                Work::DecideContinuous { at_ns: now_ns }
            } else {
                Work::WaitUntil { at_ns }
            });
        }
        Ok(Work::WaitUntil {
            at_ns: health.valid_until_ns,
        })
    }
}

/// Execution mode a continuous decision leaves the posterior in: its own
/// for a wait, the destination of its intervention.
fn decided_mode(
    artifact: &crate::joint::qvi_runtime::Artifact,
    decision: &crate::joint::qvi::Decision,
) -> Result<usize> {
    match &decision.choice {
        crate::joint::qvi::Choice::Intervene(id) => artifact
            .model
            .modes
            .get(decision.state.mode)
            .and_then(|m| m.interventions.iter().find(|i| &i.id == id))
            .map(|i| i.reset.mode)
            .ok_or_else(|| "decided intervention absent from the model".into()),
        _ => Ok(decision.state.mode),
    }
}
/// `RenewDeadman` when a renewal is due, else a wait until it is.
fn renewal_work(safety: &crate::safety::Safety) -> Result<Work> {
    if safety.renewal_due() {
        return Ok(Work::RenewDeadman);
    }
    Ok(Work::WaitUntil {
        at_ns: safety
            .renewal_due_at_ms()
            .checked_mul(1_000_000)
            .ok_or("deadman renewal time overflow")?,
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Processed {
    pub wal_sequence: u64,
    pub proposal: Option<crate::joint::qvi_runtime::Proposal>,
    pub next: Work,
}
impl Engine {
    /// Complete non-network reactor step: persist and apply received evidence,
    /// advance the joint information state, then run the one selected controller
    /// if due. Returning Submit is advisory until take_command durably admits it.
    pub fn process(
        &mut self,
        frame: crate::input::Frame,
        next_command_id: u64,
    ) -> Result<Processed> {
        let now = frame.receive_ns;
        let delivered = frame.delivered.clone();
        let repeated = self
            .state
            .source_sequences
            .get(&frame.source)
            .is_some_and(|(s, h)| *s == frame.sequence && *h == frame.evidence_hash);
        let sequence = self.apply(Event::EvidenceFrame(Box::new(frame)))?;
        let mut proposal = None;
        let work = self.next_work(now, next_command_id)?;
        if !repeated && matches!(work, Work::DecideContinuous { .. }) {
            let received =
                delivered.ok_or("scheduled QVI review requires current canonical observation")?;
            proposal = Some(self.decide_continuous(received, now)?);
        }
        let next = self.next_work(now, next_command_id)?;
        Ok(Processed {
            wal_sequence: sequence,
            proposal,
            next,
        })
    }
}

impl Engine {
    /// Fork a verified prefix into independent emergency storage after fencing
    /// the former writer. A torn source tail is an error, never silently dropped.
    pub fn fork_recovery(
        source: &Path,
        destination: &Path,
        max_record: usize,
        maximum_records: usize,
        progress: impl FnMut() -> Result<()>,
    ) -> Result<Self> {
        Self::fork_recovery_with_policy(
            source,
            destination,
            max_record,
            maximum_records,
            TailPolicy::Strict,
            progress,
        )
        .map(|(engine, _)| engine)
    }
    /// As `fork_recovery`; under `TailPolicy::RepairTorn` an incomplete final
    /// source record is left out of the fork and reported. The source file is
    /// read-only here and is never truncated.
    pub fn fork_recovery_with_policy(
        source: &Path,
        destination: &Path,
        max_record: usize,
        maximum_records: usize,
        policy: TailPolicy,
        mut progress: impl FnMut() -> Result<()>,
    ) -> Result<(Self, Option<TornTail>)> {
        if source == destination || maximum_records == 0 {
            return Err("invalid emergency journal bounds".into());
        }
        let format = Journal::reader_with_policy(source, max_record, policy)?.format();
        // Every source row read counts against the takeover bound.
        let mut pass = |replay: &mut Replay,
                        sink: &mut Option<Journal>|
         -> Result<(u64, [u8; 32], Option<TornTail>)> {
            let mut reader = Journal::reader_with_policy(source, max_record, policy)?;
            for (index, row) in reader.by_ref().enumerate() {
                if index >= maximum_records {
                    return Err("source journal exceeds takeover record bound".into());
                }
                progress()?;
                if let Some(wire) = replay.visit(&row?)?
                    && let Some(journal) = sink
                {
                    journal.append(&wire)?;
                }
            }
            let (next, hash) = reader.head();
            Ok((next, hash, reader.torn().cloned()))
        };
        // Newest checkpoint that verifies and continues the source chain.
        let mut chosen = None;
        for (_, candidate) in crate::checkpoint::list(source)? {
            let Ok(checkpoint) = crate::checkpoint::load(&candidate) else {
                continue;
            };
            let mut replay = Replay::from(format, checkpoint.clone())?;
            let verified = pass(&mut replay, &mut None)
                .and_then(|(next, hash, _)| replay.finish((next, hash)).map(|_| ()));
            match verified {
                Ok(()) => {
                    chosen = Some(checkpoint);
                    break;
                }
                Err(_) if replay.mismatch.is_some() => {}
                Err(reason) => return Err(reason),
            }
        }
        let (mut replay, journal) = match chosen {
            Some(checkpoint) => {
                // The fork continues the chain where the checkpoint stands.
                let sequence = checkpoint.header.sequence;
                let hash = checkpoint.chain_hash()?;
                let journal = Journal::create_at(destination, max_record, sequence + 1, hash)?;
                let bytes = crate::checkpoint::encode(&checkpoint.state, sequence, hash)?;
                crate::checkpoint::write_with(destination, sequence, &bytes, &mut |_| Ok(()))?;
                (Replay::from(format, checkpoint)?, journal)
            }
            None => (
                Replay::scratch(format),
                Journal::create(destination, max_record)?,
            ),
        };
        replay.target = Some(journal.format());
        let mut sink = Some(journal);
        let (next, hash, torn) = pass(&mut replay, &mut sink)?;
        let base = replay.base;
        let (state, _) = replay
            .finish((next, hash))
            .map_err(|e| format!("takeover source: {e}"))?;
        let journal = sink.ok_or("takeover journal missing")?;
        let mut engine = Self::assemble(state, journal, destination);
        if let Some((sequence, _)) = base {
            engine
                .verified
                .push((sequence, crate::checkpoint::path(destination, sequence)));
        }
        engine.apply(Event::Restart)?;
        engine.apply(Event::Trip {
            reason: "watchdog_takeover".into(),
        })?;
        Ok((engine, torn))
    }
}

#[cfg(feature = "fault-injection")]
impl Engine {
    /// Test seam: a journal that begins at an arbitrary state, so adapter tests
    /// can hold orders a synthetic model cannot produce. Not replayable.
    pub fn from_state(path: &Path, state: State, max_record: usize) -> Result<Self> {
        let mut journal = Journal::create(path, max_record)?;
        journal.append(&Event::Initialize(Box::new(state.config.clone())))?;
        Ok(Self::assemble(state, journal, path))
    }
}

#[cfg(test)]
mod journal_class_tests {
    use super::*;
    use crate::joint::market::OrderKey;

    fn intent(id: u64, action: Action) -> Intent {
        Intent {
            command: Command {
                id,
                after_ack: vec![],
                action,
            },
            status: CommandStatus::Prepared,
            created_ns: 0,
            expires_ns: 1,
            rule_version: 0,
            account_version: 0,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        }
    }

    #[test]
    fn only_exit_attempts_may_use_the_safety_reserve() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "journal-class-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut engine = Engine::create(&dir.join("core.wal"), config, 1 << 20).unwrap();
        let key = OrderKey {
            id: 1,
            generation: 1,
        };
        let actions = [
            (
                Action::Post {
                    key: key.clone(),
                    side: 1,
                    price: 99,
                    lots: 1,
                },
                Class::Risk,
            ),
            (
                Action::Amend {
                    key: key.clone(),
                    new_generation: 2,
                    price: 98,
                    total_lots: 1,
                },
                Class::Risk,
            ),
            (Action::Cancel { key }, Class::Safety),
            (
                Action::Reduce {
                    side: -1,
                    lots: 1,
                    limit: None,
                },
                Class::Safety,
            ),
        ];
        for (id, (action, class)) in (1..).zip(actions) {
            engine.state.commands.insert(id, intent(id, action));
            let attempt = Event::Attempt {
                command_id: id,
                now_ns: 0,
                accounting_time: crate::request_budget::TimeRange {
                    lower_ms: 0,
                    upper_ms: 1,
                },
            };
            assert_eq!(engine.journal_class(&attempt), class, "command {id}");
        }
        // An attempt the state cannot resolve is treated as risk.
        let unknown = Event::Attempt {
            command_id: 99,
            now_ns: 0,
            accounting_time: crate::request_budget::TimeRange {
                lower_ms: 0,
                upper_ms: 1,
            },
        };
        assert_eq!(engine.journal_class(&unknown), Class::Risk);
        drop(engine);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::{facts, input::Fact, input::Frame};

    fn state() -> State {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        State::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap()
    }
    fn frame(state: &State, wall: u64, fact_ns: u64) -> Frame {
        Frame {
            run_id: "run".into(),
            identity: state.config.contract.identity.clone(),
            source: "public_book".into(),
            sequence: 9,
            receive_ns: 1_000,
            wall_time_ns: wall,
            exchange_time_ns: None,
            evidence_hash: "a".repeat(64),
            facts: vec![
                Fact::BookDelta(facts::Delta {
                    epoch: 1,
                    parent_sequence: 4,
                    sequence: 5,
                    receive_ns: fact_ns,
                    bids: vec![facts::Level {
                        price: 10,
                        quantity: 2,
                    }],
                    asks: vec![],
                }),
                Fact::PublicTrade(facts::PublicTrade {
                    trade_id: 3,
                    side: 1,
                    price: 10,
                    quantity: 1,
                    receive_ns: 1_000,
                }),
                Fact::BookInvalid("gap".into()),
            ],
            delivered: None,
            continuous: None,
        }
    }
    fn applied(frame: Frame) -> Event {
        Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: 2_000,
            public_transport: true,
        }
    }
    fn same(a: &Event, b: &Event) -> bool {
        serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()
    }

    #[test]
    fn v2_frames_leave_out_what_the_state_or_frame_already_says() {
        let state = state();
        let event = applied(frame(&state, 1_000, 1_000));
        let compact = wire(Some(&state), Format::V2, &event).unwrap();
        let text = compact.to_string();
        for absent in [
            "identity",
            "wall_time_ns",
            "delivered",
            "continuous",
            "exchange_time_ns",
        ] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
        assert_eq!(text.matches("receive_ns").count(), 1, "{text}");
        assert!(text.len() + 200 < serde_json::to_string(&event).unwrap().len());
        let back = unwire(Some(&state), Format::V2, &compact).unwrap();
        assert!(same(&back, &event));
        // Values that differ are kept and come back as they were.
        let mut other = frame(&state, 7, 6);
        other.exchange_time_ns = Some(5);
        other.identity.account = "someone-else".into();
        let event = Event::EvidenceFrame(Box::new(other));
        let compact = wire(Some(&state), Format::V2, &event).unwrap();
        let text = compact.to_string();
        assert!(text.contains("identity") && text.contains("wall_time_ns"));
        assert_eq!(text.matches("receive_ns").count(), 2, "{text}");
        assert!(same(
            &unwire(Some(&state), Format::V2, &compact).unwrap(),
            &event
        ));
        // V1 journals keep the full form.
        let event = applied(frame(&state, 1_000, 1_000));
        let full = wire(Some(&state), Format::V1, &event).unwrap();
        assert_eq!(full, serde_json::to_value(&event).unwrap());
        assert!(same(
            &unwire(Some(&state), Format::V1, &full).unwrap(),
            &event
        ));
        // A full (V1-shaped) frame is also read as itself under V2.
        assert!(same(
            &unwire(Some(&state), Format::V2, &full).unwrap(),
            &event
        ));
        // Without a state there is no identity to restore.
        assert!(
            unwire(
                None,
                Format::V2,
                &wire(Some(&state), Format::V2, &event).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn a_v1_core_journal_resumes_checkpoints_and_stays_v1() {
        let dir = std::env::temp_dir().join(format!("engine-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("core.wal");
        let state = state();
        let mut evidence = frame(&state, 1_000, 1_000);
        evidence.facts.clear();
        let events = [
            Event::Initialize(Box::new(state.config.clone())),
            Event::EvidenceFrame(Box::new(evidence)),
            Event::Trip {
                reason: "operator".into(),
            },
        ];
        // As the V1 writer stored them: full frames, integer-array hashes.
        let payloads: Vec<_> = events
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect();
        crate::journal::format_tests::write_v1(&path, &payloads);
        let resumed = Engine::resume_report(&path, 1 << 20, TailPolicy::Strict).unwrap();
        assert_eq!(resumed.origin.replayed, 3);
        let mut engine = resumed.engine;
        assert_eq!(engine.journal.format(), Format::V1);
        assert!(engine.state().source_sequences.contains_key("public_book"));
        let report = engine.checkpoint().unwrap();
        assert_eq!(report.sequence, 4);
        drop(engine);
        let rows = crate::journal::Journal::read(&path, 1 << 20).unwrap();
        assert_eq!(rows.len(), 4);
        let again = Engine::resume_report(&path, 1 << 20, TailPolicy::Strict).unwrap();
        assert_eq!(again.origin.checkpoint, Some(4));
        assert_eq!(again.origin.replayed, 0);
        drop(again);
        // Appended records are V1 too: an older binary can still read them.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"BMMWAL01");
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(text.matches("\"previous_hash\":[").count(), 5);
        assert!(text.contains("\"identity\""));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
#[path = "engine_wealth_tests.rs"]
mod wealth_tests;
