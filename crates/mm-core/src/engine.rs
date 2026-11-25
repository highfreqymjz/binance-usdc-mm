//! Single-writer, exchange-neutral control/FSM/ledger/WAL transaction boundary.
//! Adapters consume durable commands and return evidence; this module never
//! authenticates, opens sockets, or derives facts from model predictions.
use crate::{
    Result,
    contracts::Contract,
    joint::control::{Action, Command, Delivered, Plan},
    journal::{Class, Journal, TailPolicy, TornTail},
    ledger::{Ledger, Trade},
    orders::{Order, Pending},
    risk::RiskMandate,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Halt latched when the core journal passes its soft byte watermark.
pub const WAL_BUDGET_HALT: &str = "wal_budget";
/// Current serialized State and replay-semantics identity. Older checkpoints
/// fail closed: v86 persists cancel protection on model outage.
pub const STATE_VERSION: u32 = 93;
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
#[serde(deny_unknown_fields)]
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
    /// Venue price band check on quote admission (`Contract::price_band`).
    #[serde(default)]
    pub price_band_gate: PriceBandGate,
}
/// With a contract price band (Binance `PERCENT_PRICE`), a post or amend is
/// admitted, and sent, only while its price lies inside the band around the
/// official mark, narrowed by `safety_margin_bp`, and that mark was received
/// at most `maximum_mark_age_ms` before. Otherwise it is withheld like a
/// quote that loses its official eligibility: it waits and lapses unsent, or, prepared,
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
/// The Core margin predicate against one marked account snapshot. The
/// venue funds an increase of the position from the account's free margin
/// (Binance `availableBalance`, already net of the open orders' margin);
/// what the held position has allocated (an isolated wallet) is the
/// position's own and is never treated as reusable for new exposure: a
/// theoretical requirement of the held quantity is not an amount the venue
/// would release. So every reachable quantity beyond the held one must have
/// its whole requirement covered by free margin, and the requirement of the
/// whole reachable quantity must stay within equity.
#[derive(Clone, Copy)]
pub(crate) struct AccountMargin {
    equity: i128,
    free_margin: i128,
    held_atoms: i64,
}

impl AccountMargin {
    fn at_position(health: &AccountHealth, held_atoms: i64, mandate: &RiskMandate) -> Self {
        let eligible = health.equity.min(mandate.capital_product_atoms)
            .saturating_sub(mandate.protected_product_atoms).max(0);
        Self {
            equity: eligible,
            free_margin: health.free_margin.min(eligible),
            held_atoms: held_atoms.saturating_abs(),
        }
    }

    pub(crate) fn reserve_fee(&mut self, fee: i128) -> Result<()> {
        self.equity = self.equity.checked_sub(fee).ok_or("fee reserve equity overflow")?;
        self.free_margin = self.free_margin.checked_sub(fee).ok_or("fee reserve margin overflow")?;
        Ok(())
    }

    /// `reachable_atoms`: the largest absolute position any execution
    /// prefix reaches, at `price` (the most expensive open price).
    pub(crate) fn check(&self, contract: &Contract, price: i64, reachable_atoms: i64) -> Result<()> {
        let reachable = reachable_atoms.saturating_abs();
        let margin = contract.required_margin(contract.notional(price, reachable)?)?;
        let added = reachable.saturating_sub(self.held_atoms);
        let added_margin = if added == 0 {
            0
        } else {
            contract.required_margin(contract.notional(price, added)?)?
        };
        if margin > self.equity || added_margin > self.free_margin {
            return Err("reachable prefix violates account margin".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// Originating immutable model/value and decision evidence. Required on
    /// the wire; protective commands explicitly carry None.
    #[serde(deserialize_with = "required_decision_certificate")]
    pub decision_certificate: Option<crate::joint::qvi_runtime::ReadinessCertificate>,
    pub command: Command,
    pub status: CommandStatus,
    pub created_ns: u64,
    /// Local monotonic time of the durable send attempt. Creation/preparation
    /// is not an attempt; query causality is checked against this timestamp.
    #[serde(deserialize_with = "required_attempted_ns")]
    pub attempted_ns: Option<u64>,
    pub expires_ns: u64,
    pub rule_version: u64,
    pub account_version: u64,
    pub resolved_evidence: Option<String>,
    pub receipt: Option<Receipt>,
    pub request_serial: Option<u64>,
    pub previous_price: Option<i64>,
}
fn required_attempted_ns<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(deserializer)
}
fn required_decision_certificate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<crate::joint::qvi_runtime::ReadinessCertificate>, D::Error> {
    Option::<crate::joint::qvi_runtime::ReadinessCertificate>::deserialize(deserializer)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedOrder {
    pub order: Order,
    pub generation: u64,
    pub price: i64,
    pub reduce_only: bool,
}
/// Authoritative command result; amendment cancellation preserves the old
/// order generation and price while confirming the command's terminal effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptOutcome {
    Accepted,
    Rejected,
    AmendCancelled,
}
impl ReceiptOutcome {
    pub fn confirms_command(self) -> bool {
        matches!(self, Self::Accepted | Self::AmendCancelled)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub command_id: u64,
    pub outcome: ReceiptOutcome,
    /// Authoritative cumulative order evidence in quantity atoms.
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub evidence: String,
}
/// An authoritative terminal may precede individual execution notifications.
/// This is a cumulative claim, never cash or a synthetic Fill. The ordinary
/// order/command remains unresolved until every reported execution is booked.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalReport {
    pub order: crate::joint::market::OrderKey,
    pub total: i64,
    pub filled: i64,
    pub status: String,
    #[serde(deserialize_with = "required_option")]
    pub receipt: Option<Receipt>,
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
            | LIQUIDATION_LOSS_HALT
            | "risk_budget_exceeded"
            | "session_expired"
            | "watchdog_takeover" => Self::Reduce,
            _ => Self::CancelOnly,
        }
    }
}
/// The exact approved g action and held continuation at this durable prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisposalBinding {
    pub kernel_version: String,
    pub policy_hash: String,
    pub action_id: String,
    /// Released g flow held after this action, including while commands wait.
    pub continuation_flow: String,
    pub deadline_ns: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposal: Option<DisposalBinding>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    FundingForecast(crate::facts::FundingForecast),
    AuthorityObservation(crate::input::AuthorityObservation),
    AuthorityUnavailable {
        endpoint: String,
        reason: String,
        now_ns: u64,
    },
    OfficialMark(crate::facts::OfficialMark),
    ReferencePrice(crate::facts::OfficialMark),
    PublicTrade(crate::facts::PublicTrade),
    /// Full late public trade evidence for statistical reconstruction only.
    HistoricalPublicTrade(crate::facts::PublicTrade),
    Ticker(crate::facts::Ticker),
    ReplaceObservedModel {
        #[serde(with = "crate::joint::qvi_runtime::wire::boxed")]
        artifact: Box<crate::joint::qvi_runtime::Artifact>,
        initial: Box<crate::joint::qvi::State>,
        received: Box<Delivered>,
        previous_artifact_hash: String,
        previous_posterior_hash: String,
        source_watermarks_hash: String,
        migration: BeliefMigration,
        evidence_hash: String,
        expected_sequence: u64,
        now_ns: u64,
        /// The new model's own filter of the recorded causal history,
        /// computed and checked by the kernel when the record was written
        /// (`Engine::replace_model_refiltered`); replay installs it as is.
        refiltered: Box<Refiltered>,
    },

    /// Causal local queue/execution prior. Its evidence identity is persisted;
    /// it cannot reset an active filter or replenish session risk resources.
    ObservedPrior {
        initial: Box<crate::joint::qvi::State>,
        flow_id: String,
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
    /// The venue confirmed a cancel-all (`algo`: of conditional orders) of
    /// service attempt `id`.
    VenueCancelled {
        id: u64,
        algo: bool,
        now_ns: u64,
        evidence_hash: String,
    },
    /// A reconciliation read `open` conditional (algo) orders of the symbol.
    AlgoOrdersObserved {
        open: u64,
        now_ns: u64,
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
    /// Complete transport evidence is committed before its counters or outcome
    /// can change canonical state. The kernel derives its identity from bytes.
    TransportResponse {
        command_id: u64,
        payload: Vec<u8>,
    },
    /// Exact authoritative order query bytes, distinct from the original
    /// command transport response and from a private notification arrival.
    OrderQueryResponse {
        command_id: u64,
        receive_ns: u64,
        payload: Vec<u8>,
    },
    EvidenceFrame(Box<crate::input::Frame>),
    /// Network receive time remains inside the frame; only apply time advances
    /// the single-writer clock. A delayed cross-source record is not fresh data.
    EvidenceApplied {
        frame: Box<crate::input::Frame>,
        applied_ns: u64,
        joint: Option<Box<crate::input::JointFrame>>,
        /// The frame arrived on the public connection and proves it alive at
        /// its receive time; the kernel then refreshes derived feed health.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        public_transport: bool,
    },
    /// Timer/received side evidence under the installed joint physical and
    /// delivery law. Expected hidden wealth never changes the real ledger.
    JointEvidence {
        observation: Box<crate::input::JointFrame>,
        now_ns: u64,
    },
    ModelFault {
        reason: String,
    },
    /// Loss of model support: freezes the conditional state, invalidates the
    /// proposal and abandons unsent new risk. Explicit compatible reconstruction
    /// is required; waiting or resetting to the release prior cannot recover it.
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
        #[serde(with = "crate::joint::qvi_runtime::wire::boxed")]
        artifact: Box<crate::joint::qvi_runtime::Artifact>,
        risk_resources: Vec<f64>,
    },
    /// Ends the installed model's epoch when its posterior can no longer be
    /// reconstructed (an identified observation gap, a model fault, a
    /// restart whose history cannot be refiltered). The artifact, its
    /// retained statistics and every proposal of it leave the state; the
    /// public sources take a new history origin; delegated risk resources
    /// become the ceiling of the next installation, never replenished. The
    /// next epoch needs its own installed model and observed prior. Refused
    /// while a posterior is active or an order or command is unresolved.
    RetireContinuous {
        reason: String,
        now_ns: u64,
    },
    /// Without an installed model there is no posterior a hole could
    /// invalidate: every public source whose stream resumed after a gap takes
    /// a new history origin (`PublicCursor::rebase_origin`), so the next
    /// model epoch is conditioned only on history after it. Refused while a
    /// model is installed; that epoch is ended by `RetireContinuous`.
    PublicHistoryOrigin {
        now_ns: u64,
    },
    /// Reactivate retained statistics only after the intervening Core history
    /// has been re-filtered under the same artifact and current execution
    /// state. The supplied watermarks must cover every committed fact.
    ReactivateContinuous {
        artifact_sha256: String,
        information: Box<crate::joint::qvi::State>,
        joint: Option<Box<crate::joint::belief_qvi::JointPosterior>>,
        model_time: f64,
        batch_time: Option<f64>,
        filtered_sources: Box<FilteredSources>,
        risk_resources: Vec<f64>,
        likelihood: Option<LikelihoodRecord>,
        active_flow: String,
        execution_signature: String,
        now_ns: u64,
    },
    ContinuousDecision {
        proposal: Box<crate::joint::qvi_runtime::Proposal>,
        delivered: Delivered,
    },
    /// A fully evaluated live-account candidate whose action certificate did
    /// not authorize submission. It changes no posterior, order or command;
    /// it only makes the latest refusal auditable in WAL/status/runlog.
    ContinuousAssessment {
        proposal: Box<crate::joint::qvi_runtime::Proposal>,
        delivered: Delivered,
    },
    /// A decision's solve reached frontier states of the installed
    /// generated kernel: compile them with the release's recipe
    /// (`Artifact::extend_frontier`). Replay compiles the same rows; the
    /// posterior, the release identity and every authorization are kept.
    ExtendContinuous {
        frontier: Vec<usize>,
    },
    /// Return compiled rows the live posterior does not occupy to frontier
    /// stubs (`Artifact::evict_rows`): a cache eviction when the compiled
    /// rows exceed the release's budget. Replay evicts the same rows; the
    /// states keep their addresses and are recompiled when reached again.
    EvictContinuous {
        states: Vec<usize>,
    },
    /// A live feedback computation exhausted its budget. Replay revokes the
    /// previous dispatch certificate and review timer before protection runs.
    ContinuousComputeDeadline {
        delivered: Delivered,
        now_ns: u64,
    },
    FeedbackProtectionConfigured {
        cancel_ttl_ns: u64,
        now_ns: u64,
    },
    ProtectiveCancelRequested {
        cancel_ttl_ns: u64,
        now_ns: u64,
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
    /// Withdraw an unsent Maker command whose originating feedback right has
    /// lapsed, or a prepared quote that no longer passes exchange eligibility.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeliefMigration {
    HistoricalRefilter,
}
/// A kernel-computed historical refilter (final design §7.6): the new
/// model's posterior after re-applying every continuous evidence record
/// since the current model's prior, and the journal range it covers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refiltered {
    pub information: crate::joint::qvi::State,
    #[serde(deserialize_with = "required_option")]
    pub joint: Option<crate::joint::belief_qvi::JointPosterior>,
    pub model_time: f64,
    pub flow: String,
    pub base_sequence: u64,
    pub last_sequence: u64,
    pub evidence_records: u64,
    pub received: Box<Delivered>,
    pub filtered_sources: FilteredSources,
    #[serde(deserialize_with = "required_option")]
    pub batch_time: Option<f64>,
    #[serde(deserialize_with = "required_option")]
    pub likelihood: Option<LikelihoodRecord>,
}
/// A migration consumes the complete committed WAL prefix, whose record
/// counter is deliberately independent of nested canonical State sequences.
fn check_refilter_boundary(event: &Event, next_wal_sequence: u64) -> Result<()> {
    if let Event::ReplaceObservedModel { refiltered, .. } = event {
        if refiltered.base_sequence == 0
            || refiltered.base_sequence > refiltered.last_sequence
            || refiltered.last_sequence.checked_add(1) != Some(next_wal_sequence)
        {
            return Err("model replacement does not cover the exact committed WAL prefix".into());
        }
    }
    Ok(())
}
/// Halt latched when the service is asked to stop.
pub const SHUTDOWN_HALT: &str = "shutdown_requested";
/// The position's margin buffer crossed zero (own equity below its
/// requirement): latched, cleared only by the operator after review.
pub const MARGIN_CROSSING_HALT: &str = "margin_buffer_crossed";
/// The mandate's directional exposure-time budget is used up.
pub const EXPOSURE_BUDGET_HALT: &str = "exposure_budget_exhausted";
/// Latched first crossing of the mandate's maximum loss by the marked loss
/// plus the exit reserve of the open position (A1–D2 review, D1).
pub const LIQUIDATION_LOSS_HALT: &str = "liquidation_loss_limit";
/// Real facts remain committed when a derived risk amount is unrepresentable.
pub const RISK_NUMERIC_HALT: &str = "risk_numeric_unavailable";
fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
/// Conditional (algo) orders of the symbol are open at the venue: no new
/// risk until a reconciliation sees none.
pub const CONDITIONAL_ORDERS_HALT: &str = "conditional_orders_open";
/// A watchdog's takeover of a failed primary (`watchdog`).
pub const WATCHDOG_TAKEOVER_HALT: &str = "watchdog_takeover";
/// Halts that start a venue sweep (§13.2, §15.3): a stop, and a watchdog's
/// takeover.
fn sweeps(halted: &BTreeSet<String>) -> bool {
    halted.contains(SHUTDOWN_HALT) || halted.contains(WATCHDOG_TAKEOVER_HALT)
}
/// See `State::venue_sweep`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenueSweep {
    /// When the venue confirmed the cancel-all of ordinary orders in this
    /// stop (None: not yet; reset when a stop begins).
    pub ordinary_ns: Option<u64>,
    /// When the venue confirmed the cancel-all of conditional orders.
    pub algo_ns: Option<u64>,
    /// Open conditional orders of the symbol at the last reconciliation,
    /// and when it was read.
    pub open_algo_orders: Option<u64>,
    pub algo_checked_ns: Option<u64>,
}
/// Learning evidence held between drains (`Engine::take_learning`).
const LEARNING_OUTBOX: usize = 65_536;
pub const LEARNING_EVIDENCE_HALT: &str = "learning_evidence_unavailable";
/// The exact canonical observation watermarks seen by the last successful
/// conditional update. Later raw facts may commit even if filtering fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilteredSources {
    pub core_sequence: u64,
    pub source_sequences: BTreeMap<String, (u64, String)>,
    pub public_sources: BTreeMap<String, crate::input::PublicCursor>,
}
/// Marginal of a retired epoch's joint posterior over its hypotheses, with
/// the identity of what produced it. It is the joint filter's own
/// conditioning on every own fill, no-fill survival and receipt of that
/// epoch; it is not a refit and grants nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPosterior {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub execution_coordinates: Vec<String>,
    pub artifact_sha256: String,
    /// Hypothesis ids, in the model's order.
    pub hypotheses: Vec<String>,
    pub probabilities: Vec<f64>,
    /// Own fills the ledger booked during the epoch.
    pub own_fills: u64,
    /// Core sequence of the posterior it was read from.
    pub core_sequence: u64,
}
fn hypothesis_marginal(
    posterior: &crate::joint::belief_qvi::JointPosterior,
    hypotheses: usize,
) -> Result<Vec<f64>> {
    let mut masses = vec![0.0f64; hypotheses];
    for branch in &posterior.branches {
        let theta = branch.theta.probabilities()?;
        if theta.len() != hypotheses || !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("retired posterior does not match its hypotheses".into());
        }
        for (mass, probability) in masses.iter_mut().zip(theta) {
            *mass += branch.mass * probability;
        }
    }
    let total: f64 = masses.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return Err("retired posterior has no mass".into());
    }
    Ok(masses.into_iter().map(|mass| mass / total).collect())
}
/// Statistical evidence retained at a process boundary. It is deliberately
/// separate from the active posterior: a restart is not proof of observation
/// continuity, compatible execution state, elapsed model time or permission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetainedContinuous {
    /// An unobserved source or process interval cannot be treated as silence.
    /// Only a complete causal history reconstruction may replace this state.
    pub observation_interrupted: bool,
    pub artifact_sha256: String,
    pub model_version: String,
    pub information: crate::joint::qvi::State,
    pub joint: Option<crate::joint::belief_qvi::JointPosterior>,
    pub model_time: f64,
    pub batch_time: Option<f64>,
    #[serde(default)]
    pub active_flow: Option<String>,
    pub initialized_ns: Option<u64>,
    pub core_sequence: u64,
    pub clock_ns: u64,
    /// Core observation watermarks, not a claim that a missing interval was
    /// empty or that every observation was already filtered by the model.
    pub source_sequences: BTreeMap<String, (u64, String)>,
    pub source_receive_ns: BTreeMap<String, u64>,
    pub public_sources: BTreeMap<String, crate::input::PublicCursor>,
    pub filtered_sources: Option<FilteredSources>,
    pub adapter_binding: Option<String>,
    pub execution_signature: Option<String>,
    pub execution_problem: Option<String>,
    pub risk_resources: Vec<f64>,
    pub likelihood: Option<LikelihoodRecord>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub source_epochs: BTreeMap<String, u64>,
    pub public_sources: BTreeMap<String, crate::input::PublicCursor>,
    #[serde(deserialize_with = "required_option")]
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    pub authority_sources: BTreeMap<String, crate::input::AuthorityObservation>,
    pub authority_faults: BTreeMap<String, String>,
    #[serde(deserialize_with = "required_option")]
    pub reference_price: Option<crate::facts::OfficialMark>,
    #[serde(deserialize_with = "required_option")]
    pub official_mark: Option<crate::facts::OfficialMark>,
    pub last_service_id: u64,
    #[serde(deserialize_with = "required_option")]
    pub model_fault: Option<String>,
    /// Why filtering/decisions are unavailable; no elapsed wait clears this.
    #[serde(deserialize_with = "required_option")]
    pub model_unavailable: Option<String>,
    /// Durable count of available -> unavailable transitions in this WAL.
    pub model_outages: u64,
    /// Clock of the prior the current posterior started from.
    #[serde(deserialize_with = "required_option")]
    pub continuous_since_ns: Option<u64>,
    pub services: BTreeMap<u64, crate::service::Record>,
    #[serde(deserialize_with = "required_option")]
    pub adapter_binding: Option<String>,
    /// Shared: Core copies its state for every transaction and the
    /// configuration changes only when the contract is replaced.
    pub config: Arc<Config>,
    pub ledger: Ledger,
    pub book: crate::facts::Book,
    pub orders: imbl::OrdMap<u64, ManagedOrder>,
    pub terminal_reports: BTreeMap<u64, TerminalReport>,
    pub commands: imbl::OrdMap<u64, Intent>,
    #[serde(deserialize_with = "required_option")]
    pub health: Option<AccountHealth>,
    #[serde(deserialize_with = "required_option")]
    pub system_health: Option<crate::health::SystemHealth>,
    #[serde(with = "crate::joint::qvi_runtime::wire::shared_option")]
    pub continuous: Option<Arc<crate::joint::qvi_runtime::Artifact>>,
    #[serde(deserialize_with = "required_option")]
    pub last_continuous: Option<crate::joint::qvi_runtime::Proposal>,
    /// Post-decision execution facts and source progress, retained with the WAL decision.
    #[serde(deserialize_with = "required_option")]
    pub last_continuous_execution_signature: Option<String>,
    /// Causal boundary after the root decision or its validated local attempts.
    #[serde(deserialize_with = "required_option")]
    pub last_continuous_dispatch_watermark_hash: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pub last_action_assessment: Option<crate::joint::qvi_runtime::Proposal>,
    /// Configured fallback policy lifetime, committed before evaluating actions.
    pub feedback_cancel_ttl_ns: u64,
    /// Durable cancel obligation retained across receipts and process restart.
    #[serde(deserialize_with = "required_option")]
    pub protective_cancel_ttl_ns: Option<u64>,
    pub continuous_resources: Vec<f64>,
    #[serde(deserialize_with = "required_option")]
    pub continuous_state: Option<crate::joint::qvi::State>,
    /// Sole probability law for hidden physical paths. `continuous_state` is
    /// its known-state projection whenever this field is present.
    #[serde(deserialize_with = "required_option")]
    pub continuous_joint: Option<crate::joint::belief_qvi::JointPosterior>,
    #[serde(deserialize_with = "required_option")]
    pub continuous_time: Option<f64>,
    /// Flow whose survival/arrival law advances the current posterior. This is
    /// statistical state, not an inference from an ephemeral Proposal.
    #[serde(deserialize_with = "required_option")]
    pub continuous_flow: Option<String>,
    /// Receive time of the last labelled model batch (or of the prior): the
    /// clock a scheduled batch law counts its batches from. Unlike
    /// `continuous_time`, side evidence and decisions do not move it.
    #[serde(deserialize_with = "required_option")]
    pub continuous_batch_time: Option<f64>,
    /// Inactive evidence from before a restart; never an input to a decision
    /// until a separately verified causal recovery has activated it.
    #[serde(deserialize_with = "required_option")]
    pub retained_continuous: Option<RetainedContinuous>,
    /// Log-likelihood record of the last continuous evidence and the
    /// running total over this journal (audit and online misfit monitor;
    /// no decision reads it).
    #[serde(deserialize_with = "required_option")]
    pub continuous_likelihood: Option<LikelihoodRecord>,
    /// Counts committed Canonical frames for the installed artifact.
    pub joint_frame_coverage: Option<JointFrameCoverage>,
    /// Model epochs installed on this journal (`InstallContinuous`).
    #[serde(default)]
    pub model_epoch: u64,
    /// Delegated risk resources left by the last retired epoch: the ceiling
    /// of the next installation's resources.
    #[serde(default)]
    pub retired_resources: Option<Vec<f64>>,
    /// Ledger trades booked when the installed epoch began.
    #[serde(default)]
    pub epoch_trade_origin: u64,
    /// What the last retired epoch's joint filter had learned about the
    /// hypotheses: the prior the next epoch's seed may start from.
    #[serde(default)]
    pub execution_posterior: Option<ExecutionPosterior>,
    #[serde(deserialize_with = "required_option")]
    pub continuous_sources: Option<FilteredSources>,
    pub safety: crate::safety::Safety,
    /// The venue sweep of the current stop (final design §13.2: freeze new
    /// risk, then cancel every ordinary and conditional order of the symbol
    /// at the venue, then query and reconcile), and the conditional orders
    /// the last reconciliation saw open.
    pub venue_sweep: VenueSweep,
    /// Since when (kernel clock) the confirmed position has been nonzero:
    /// the mandate's holding limit (§4.3).
    #[serde(deserialize_with = "required_option")]
    pub position_since_ns: Option<u64>,
    /// Directional exposure consumed: Σ |position| (quantity atoms) × ns
    /// held, never reset (the mandate's exposure-time budget).
    pub exposure_atom_ns: u128,
    pub halted: BTreeSet<String>,
    pub sequence: u64,
    pub clock_ns: u64,
    pub source_sequences: BTreeMap<String, (u64, String)>,
    pub source_receive_ns: BTreeMap<String, u64>,
    #[serde(deserialize_with = "required_option")]
    pub recovery: Option<crate::recovery::Report>,
    pub transport_evidence: BTreeMap<u64, String>,
    pub requests: crate::request_budget::ManagedRequests,
    #[serde(deserialize_with = "required_option")]
    pub last_public_trade: Option<crate::facts::PublicTrade>,
    #[serde(deserialize_with = "required_option")]
    pub last_ticker: Option<crate::facts::Ticker>,
    /// The ledger position agreed with a complete account snapshot and no
    /// trip, timeout, restart or rule change has cast doubt on it since.
    /// Own fills keep it true: they move ledger and account together.
    pub position_confirmed: bool,
    /// Active halts declared with `TripReduce`.
    pub reduce_halts: BTreeSet<String>,
    /// Consecutive `ReduceRefused` since the last accepted reduce.
    pub reduce_refusals: u32,
    /// No reduce is planned before this instant after a refusal.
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
    #[serde(deserialize_with = "required_option")]
    pub support_projection: Option<crate::joint::belief_qvi::JointSupportProjection>,
    /// Structured filtering/operator error. Missing bounds remain unknown.
    #[serde(default)]
    pub operator_error: crate::joint::belief_qvi::JointOperatorError,
}
/// Counters for committed Canonical frames, scoped to one artifact and kernel.
/// A frame without a joint input cannot be classified as an operator rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JointFrameCoverage {
    pub artifact_sha256: String,
    pub kernel_version: String,
    pub routes: BTreeMap<crate::joint::belief_qvi::PropagationRoute, u64>,
    pub completed_without_route: u64,
    pub no_new_likelihood: u64,
    pub rejected: u64,
    pub unavailable: u64,
    pub without_joint_input: u64,
}

impl JointFrameCoverage {
    fn new(artifact: &crate::joint::qvi_runtime::Artifact) -> Result<Self> {
        Ok(Self {
            artifact_sha256: artifact.identity()?.0,
            kernel_version: artifact.current_joint_kernel_version()?,
            routes: BTreeMap::new(),
            completed_without_route: 0,
            no_new_likelihood: 0,
            rejected: 0,
            unavailable: 0,
            without_joint_input: 0,
        })
    }
}

fn joint_evidence_already_consumed(
    prior: &crate::joint::belief_qvi::JointPosterior,
    observation: &crate::joint::belief_qvi::JointObservation,
    time_origin_ns: u64,
) -> Result<bool> {
    if let Some(identity) = observation.identity() {
        if let Some(consumed) = prior.consumed.iter().find(|old| {
            old.source == identity.source
                && old.epoch == identity.epoch
                && old.sequence == identity.sequence
        }) {
            if consumed != identity {
                return Err("conflicting duplicate joint observation identity".into());
            }
            return Ok(true);
        }
    } else if crate::joint::belief_qvi::model_time(time_origin_ns, observation.receive_ns())?
        == prior.time
    {
        return Ok(true);
    }
    Ok(false)
}
/// Halt latched once `MAXIMUM_REDUCE_REFUSALS` reduces have been refused as
/// not reducing: cancel-only from then on, inventory left to an operator.
pub const REDUCE_REFUSED_HALT: &str = "reduce_refused_repeatedly";
pub const MAXIMUM_REDUCE_REFUSALS: u32 = 3;
/// Backoff after the first refusal, doubled for each further one.
pub const REDUCE_REFUSAL_BACKOFF_NS: u64 = 1_000_000_000;
impl State {
    fn record_terminal_report(&mut self, report: TerminalReport, joint_frame: bool) -> Result<()> {
        let id = report.order.id;
        let managed = self.orders.get(&id).ok_or("terminal order unknown")?;
        if managed.generation != report.order.generation
            || report.evidence.trim().is_empty()
            || report.total <= 0
            || report.total != managed.order.total
                && !matches!(managed.order.pending,
                Pending::Amend { new_total } | Pending::UnknownAmend { new_total } if new_total == report.total)
            || report.filled < managed.order.filled
            || report.filled > report.total
            || !matches!(
                report.status.as_str(),
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            )
            || report.status == "FILLED" && report.filled != report.total
            || report.status == "REJECTED" && report.filled != 0
        {
            return Err("terminal evidence conflicts with managed order".into());
        }
        if let Some(receipt) = &report.receipt {
            let intent = self
                .commands
                .get(&receipt.command_id)
                .ok_or("terminal command unknown")?;
            let repeated_receipt = self.terminal_reports.get(&id).is_some_and(|old| {
                old.order == report.order
                    && old.total == report.total
                    && old.filled == report.filled
                    && old.status == report.status
                    && old.receipt.as_ref().is_some_and(|r| {
                        r.command_id == receipt.command_id && r.outcome == receipt.outcome
                    })
            }) && intent.receipt.as_ref().is_some_and(|r| {
                r.command_id == receipt.command_id
                    && r.outcome == receipt.outcome
                    && r.total == receipt.total
                    && r.filled == receipt.filled
                    && r.terminal == receipt.terminal
            });
            if receipt.total != report.total
                || receipt.filled != report.filled
                || !receipt.terminal
                || receipt.evidence != report.evidence
                || Self::target(&intent.command)? != id
                || !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) && !repeated_receipt
            {
                return Err("terminal receipt identity mismatch".into());
            }
            if receipt.outcome == ReceiptOutcome::AmendCancelled
                && (report.status != "CANCELED"
                    || !matches!(&intent.command.action, Action::Amend { key, .. }
                        if key == &report.order))
            {
                return Err(
                    "amendment cancellation must identify the original cancelled order".into(),
                );
            }
            let expected_total = match &intent.command.action {
                Action::Post { lots, .. } | Action::Reduce { lots, .. } => {
                    lots.checked_mul(self.config.contract.units().lot)
                }
                Action::Amend { total_lots, .. } if receipt.outcome == ReceiptOutcome::Accepted => {
                    total_lots.checked_mul(self.config.contract.units().lot)
                }
                _ => Some(managed.order.total),
            };
            if expected_total != Some(report.total)
                || receipt.outcome == ReceiptOutcome::Rejected
                    && !matches!(
                        intent.command.action,
                        Action::Amend { .. } | Action::Post { .. } | Action::Reduce { .. }
                    )
                || receipt.outcome == ReceiptOutcome::Rejected
                    && matches!(
                        intent.command.action,
                        Action::Post { .. } | Action::Reduce { .. }
                    )
                    && report.filled != 0
            {
                return Err("terminal receipt changes durable command".into());
            }
        }
        let has_missing_fills = managed.order.filled < report.filled;
        let supported_pending = joint_frame
            && managed.order.total == report.total
            && (managed.reduce_only
                || report
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.outcome == ReceiptOutcome::AmendCancelled))
            && self.continuous_joint.is_some();
        if let Some(previous) = self.terminal_reports.get_mut(&id) {
            if previous.order != report.order
                || previous.total != report.total
                || previous.filled != report.filled
                || previous.status != report.status
                || previous
                    .receipt
                    .as_ref()
                    .zip(report.receipt.as_ref())
                    .is_some_and(|(a, b)| a.command_id != b.command_id || a.outcome != b.outcome)
            {
                return Err("conflicting cumulative terminal evidence".into());
            }
            if previous.receipt.is_none() {
                previous.receipt = report.receipt;
            }
        } else {
            self.terminal_reports.insert(id, report);
        }
        if has_missing_fills {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
            // The joint notification law can condition on a supported early
            // IOC terminal while the canonical ledger waits for actual fills.
            // It cannot repair another unsupported execution law by assertion.
            if !supported_pending {
                let reason = "private terminal requires supported execution claims".to_owned();
                if self.continuous_state.is_some() {
                    self.apply_inner(&Event::ModelUnavailable {
                        reason,
                        now_ns: self.clock_ns,
                    })?;
                } else {
                    self.model_unavailable = Some(reason);
                }
            }
        }
        self.settle_terminal_after_fact(id, joint_frame)
    }

    fn settle_terminal_after_fact(&mut self, id: u64, joint_frame: bool) -> Result<()> {
        if let Err(reason) = self.settle_terminal_report(id, joint_frame) {
            // A delayed or ambiguous amendment can prevent matching a terminal
            // claim to the current generation. Keep authoritative executions
            // and receipts; reconciliation must resolve the conflict, never
            // roll those financial facts back to preserve a model projection.
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
            self.apply_inner(&Event::ModelFault {
                reason: format!("terminal settlement: {reason}"),
            })?;
        }
        Ok(())
    }

    fn settle_terminal_report(&mut self, id: u64, joint_frame: bool) -> Result<()> {
        let Some(report) = self.terminal_reports.get(&id).cloned() else {
            return Ok(());
        };
        let managed = self.orders.get(&id).ok_or("terminal order disappeared")?;
        if managed.generation != report.order.generation || managed.order.filled > report.filled {
            return Err("execution exceeds reported terminal identity or quantity".into());
        }
        if managed.order.filled < report.filled {
            return Ok(());
        }
        if managed.order.terminal
            && managed.order.pending == Pending::None
            && managed.order.total == report.total
        {
            return Ok(());
        }
        if let Some(receipt) = report.receipt {
            let intent = self
                .commands
                .get(&receipt.command_id)
                .ok_or("terminal command disappeared")?;
            if matches!(
                intent.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            ) {
                self.apply_scoped(&Event::Receipt(receipt), joint_frame)?;
            } else if intent.status == CommandStatus::Confirmed
                && receipt.outcome.confirms_command()
                && managed.order.pending == Pending::None
            {
                // A nonterminal ACK/query can confirm the command between
                // the terminal notification and its late executions. Keep
                // that command receipt, then close from the cumulative report.
                self.apply_scoped(
                    &Event::OrderClosed {
                        order_id: id,
                        generation: report.order.generation,
                        total: report.total,
                        filled: report.filled,
                        evidence: report.evidence,
                    },
                    joint_frame,
                )?;
            } else if !managed.order.terminal
                || managed.order.total != report.total
                || (intent.status == CommandStatus::Rejected) == receipt.outcome.confirms_command()
            {
                return Err("resolved command conflicts with terminal report".into());
            }
        } else if managed.order.pending == Pending::None {
            self.apply_scoped(
                &Event::OrderClosed {
                    order_id: id,
                    generation: report.order.generation,
                    total: report.total,
                    filled: report.filled,
                    evidence: report.evidence,
                },
                joint_frame,
            )?;
        } else {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
        }
        Ok(())
    }

    /// Runs `step` on the installed artifact; when it is refused because the
    /// posterior reached frontier states (`FRONTIER_SUPPORT`), compiles
    /// those rows with the release's own recipe and runs it again. The
    /// extension is a function of the state alone, so a journal replay
    /// compiles the same rows. Each round compiles at least one row and the
    /// catalog is bounded, so a compute deadline ends it.
    fn with_frontier_rows<T>(&mut self, mut step: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        loop {
            let reason = match step(self) {
                Err(reason) => reason,
                done => return done,
            };
            let Some(modes) = crate::joint::belief_qvi::frontier_demand(&reason) else {
                return Err(reason);
            };
            self.extend_continuous(&modes)?;
        }
    }
    /// Replace the installed artifact with its extension by `modes`
    /// (`Artifact::extend_frontier`); states no longer on the frontier are
    /// skipped. The extension keeps the release identity.
    fn extend_continuous(&mut self, modes: &[usize]) -> Result<()> {
        let artifact = self
            .continuous
            .clone()
            .ok_or("frontier extension without an installed artifact")?;
        let pending: Vec<usize> = modes
            .iter()
            .copied()
            .filter(|&m| artifact.joint.law.is_frontier(m))
            .collect();
        if pending.is_empty() {
            return Err("frontier extension names no frontier state".into());
        }
        self.continuous = Some(Arc::new(artifact.extend_frontier(&pending)?));
        Ok(())
    }
    pub fn apply_joint_evidence(
        &mut self,
        input: &crate::input::JointFrame,
        now_ns: u64,
    ) -> Result<()> {
        self.with_frontier_rows(|state| state.apply_joint_evidence_once(input, now_ns))
    }
    fn apply_joint_evidence_once(
        &mut self,
        input: &crate::input::JointFrame,
        now_ns: u64,
    ) -> Result<()> {
        use crate::joint::belief_qvi::JointObservation;
        self.check_model_available()?;
        if input.observation.receive_ns() != now_ns {
            return Err("joint evidence availability clock mismatch".into());
        }
        let artifact = self.continuous.clone().ok_or("joint artifact missing")?;
        if input.maximum_market_age_ns == 0 {
            return Err("joint evidence lacks bounded market freshness".into());
        }
        input
            .support
            .validate_release(&artifact, Some(&self.config.contract))?;
        let prior = self
            .continuous_joint
            .as_ref()
            .ok_or("joint posterior not initialized")?;
        if self.continuous_flow.as_deref() != Some(input.flow_id.as_str()) {
            return Err("joint evidence changes active action flow".into());
        }
        if let JointObservation::NoMessage {
            coverage_complete, ..
        } = &input.observation
        {
            if !coverage_complete
                || self
                    .public_sources
                    .values()
                    .any(|cursor| cursor.identified_gap())
            {
                return Err("unobserved source interval is not no-message evidence".into());
            }
        }
        // Identity deduplication must happen before continuous conditioning:
        // an idempotent point update cannot become a second feature likelihood
        // or a new scored sample. A zero-length timer observes no interval.
        if joint_evidence_already_consumed(prior, &input.observation, artifact.time_origin_ns)? {
            return Ok(());
        }
        if crate::joint::belief_qvi::private_notification_consumed(prior, &input.observation)? {
            // Preserve new fee metadata and source IDs without treating a
            // retransmission as another survival or continuous observation.
            let transition = artifact.condition_joint_observation(
                self,
                prior,
                &input.flow_id,
                &input.observation,
                prior.known_mode,
                &[],
            )?;
            let fee_disclosed = prior.received_fills != transition.posterior.received_fills
                || prior.confirmed_fills != transition.posterior.confirmed_fills;
            if let Some(record) = self.continuous_likelihood.as_mut() {
                if fee_disclosed {
                    // A first fee disclosure is authoritative metadata, but no
                    // ancillary measurement law makes it a certified no-op.
                    let unknown = crate::joint::belief_qvi::JointSupportProjection {
                        upper_odds: None,
                        public_count_ceiling: None,
                    };
                    record.support_projection = Some(unknown);
                    record.operator_error = crate::joint::belief_qvi::JointOperatorError::from_projection(Some(unknown))
                        .with_kernel_version(artifact.current_joint_kernel_version()?)
                        .with_unknown_reason("private echo disclosed fee metadata without a conditional measurement law");
                } else if let Some(proof) = &mut record.operator_error.filtered_fsp
                    && record.time == prior.time
                    && record.operator_error.kernel_version.as_deref()
                        == Some(&artifact.current_joint_kernel_version()?)
                    && proof.continuation_anchor.as_deref()
                        == Some(&crate::joint::controller::fingerprint(prior)?)
                {
                    // The validated replay branch has only recorded the new
                    // source watermark. Never repair an already stale anchor.
                    proof.continuation_anchor = Some(crate::joint::controller::fingerprint(
                        &transition.posterior,
                    )?);
                }
            } else if fee_disclosed {
                return Err("fee disclosure on a seeded fill lacks a measurement law".into());
            }
            self.continuous_joint = Some(transition.posterior);
            return Ok(());
        }
        let delivered = crate::contracts::delivered(
            self,
            artifact.time_origin_ns,
            now_ns,
            &input.support,
            input.maximum_market_age_ns,
        )?;
        let signature = artifact.execution_signature(self)?;
        let known_mode = artifact
            .binding
            .mode_signatures
            .iter()
            .position(|mode| mode == &signature)
            .ok_or("joint known execution outside released catalog")?;
        let observed = artifact.received_joint_coordinates(self, &delivered, &input.observation)?;
        let transition = artifact.condition_joint_observation(
            self,
            prior,
            &input.flow_id,
            &input.observation,
            known_mode,
            &observed,
        )?;
        let mut posterior = transition.posterior;
        let log_likelihood = transition.log_likelihood;
        let projection = artifact.joint_projection(self, &posterior, &delivered)?;
        artifact
            .model
            .set_known_projection(&mut posterior, &projection)?;
        let (batches, previous) = self
            .continuous_likelihood
            .as_ref()
            .map_or((0, 0.0), |r| (r.batches, r.cumulative));
        let cumulative = previous + log_likelihood;
        if !log_likelihood.is_finite() || !cumulative.is_finite() {
            return Err("nonfinite joint observation likelihood".into());
        }
        let label = match &input.observation {
            JointObservation::Public { label, .. } | JointObservation::Other { label, .. } => {
                Some(label.clone())
            }
            JointObservation::Private { .. } => Some("private-fill".into()),
            JointObservation::Reconciliation { .. } => Some("reconciled-execution".into()),
            JointObservation::NoMessage { .. } | JointObservation::Side { .. } => None,
        };
        let mut operator_error = transition
            .operator_error
            .with_kernel_version(artifact.current_joint_kernel_version()?);
        if let Some(proof) = &mut operator_error.filtered_fsp {
            proof.continuation_anchor = Some(crate::joint::controller::fingerprint(&posterior)?);
        }
        self.continuous_likelihood = Some(LikelihoodRecord {
            time: posterior.time,
            flow_id: input.flow_id.clone(),
            label: label.clone(),
            log_likelihood,
            cumulative,
            support_projection: transition.support_projection,
            operator_error,
            batches: batches
                .checked_add(1)
                .ok_or("joint observation counter overflow")?,
        });
        if label.is_some() {
            self.continuous_batch_time = Some(posterior.time);
        }
        self.continuous_time = Some(posterior.time);
        self.continuous_state = Some(projection);
        self.continuous_joint = Some(posterior);
        Ok(())
    }
    /// Apply an observable command to every hidden branch after preparation.
    fn apply_joint_choice(
        &mut self,
        choice: &crate::joint::qvi::Choice,
        delivered: Option<&crate::joint::control::Delivered>,
    ) -> Result<()> {
        self.with_frontier_rows(|state| state.apply_joint_choice_once(choice, delivered))
    }
    fn apply_joint_choice_once(
        &mut self,
        choice: &crate::joint::qvi::Choice,
        delivered: Option<&crate::joint::control::Delivered>,
    ) -> Result<()> {
        let Some(prior) = self.continuous_joint.as_ref() else {
            return Ok(());
        };
        let artifact = self
            .continuous
            .clone()
            .ok_or("joint action lacks artifact")?;
        let mut posterior = artifact.apply_prepared_choice(self, prior, choice)?;
        if let Some(delivered) = delivered {
            let projection = artifact.joint_projection(self, &posterior, delivered)?;
            artifact.model.set_known_projection(&mut posterior, &projection)?;
        }
        let likelihood = artifact.prepared_choice_likelihood(self, prior, &posterior, choice)?;
        self.continuous_likelihood = likelihood;
        self.continuous_joint = Some(posterior);
        Ok(())
    }
    fn interrupt_observation(&mut self, reason: &str) -> Result<()> {
        if self.continuous_state.is_some() && self.model_unavailable.is_none() {
            self.apply_inner(&Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: self.clock_ns,
            })?;
        }
        if let Some(retained) = &mut self.retained_continuous {
            retained.observation_interrupted = true;
        }
        Ok(())
    }
    pub fn new(config: Config) -> Result<Self> {
        config.contract.validate()?;
        config.mandate.validate()?;
        config.price_band_gate.validate()?;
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
        let feedback_cancel_ttl_ns = config.safety_policy.health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("protective cancel lifetime overflow")?;
        Ok(Self {
            source_epochs: BTreeMap::new(),
            public_sources: BTreeMap::new(),
            funding_forecast: None,
            authority_sources: BTreeMap::new(),
            authority_faults: BTreeMap::new(),
            official_mark: None,
            reference_price: None,
            model_fault: None,
            model_unavailable: None,
            model_outages: 0,
            continuous_since_ns: None,
            last_service_id: 0,
            services: BTreeMap::new(),
            adapter_binding: None,
            config: Arc::new(config),
            ledger,
            book,
            orders: imbl::OrdMap::new(),
            terminal_reports: BTreeMap::new(),
            commands: imbl::OrdMap::new(),
            health: None,
            system_health: None,
            continuous: None,
            last_continuous: None,
            last_continuous_execution_signature: None,
            last_continuous_dispatch_watermark_hash: None,
            last_action_assessment: None,
            feedback_cancel_ttl_ns,
            protective_cancel_ttl_ns: None,
            continuous_resources: Vec::new(),
            continuous_state: None,
            continuous_joint: None,
            continuous_time: None,
            continuous_flow: None,
            continuous_batch_time: None,
            retained_continuous: None,
            model_epoch: 0,
            retired_resources: None,
            epoch_trade_origin: 0,
            execution_posterior: None,
            continuous_likelihood: None,
            joint_frame_coverage: None,
            continuous_sources: None,
            venue_sweep: VenueSweep::default(),
            position_since_ns: None,
            exposure_atom_ns: 0,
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
    /// Query canonical exchange identity before mutating parser or model state.
    /// Transport retransmission is not another statistical observation.
    pub fn public_reconstruction(&self, frame: &crate::input::Frame) -> Result<bool> {
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(observation) = fact
                && let Some(cursor) = self.public_sources.get(&frame.source)
            {
                return Ok(cursor.duplicate(observation)? && cursor.reconstructs_depth(observation));
            }
        }
        Ok(false)
    }
    pub fn public_duplicate(&self, frame: &crate::input::Frame) -> Result<bool> {
        frame.validate(self.config.maximum_frame_facts)?;
        if frame.identity != self.config.contract.identity {
            return Err("input belongs to another account/product".into());
        }
        if let Some(epoch) = self.source_epochs.get(&frame.source) {
            if frame.epoch < *epoch {
                return Err("canonical source epoch regression".into());
            }
            if frame.epoch != *epoch
                && self
                    .source_sequences
                    .get(&frame.source)
                    .is_some_and(|(sequence, _)| *sequence == frame.sequence)
            {
                return Err("canonical sequence reused across source epochs".into());
            }
        }
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(observation) = fact {
                return self
                    .public_sources
                    .get(&frame.source)
                    .map_or(Ok(false), |cursor| {
                        Ok(cursor.duplicate(observation)?
                            && !cursor.reconstructs_depth(observation))
                    });
            }
        }
        Ok(false)
    }
    pub(crate) fn reconciled(&self, now: u64) -> Result<&AccountHealth> {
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
        let artifact = self
            .continuous
            .as_ref()
            .ok_or("observation lacks model clock")?;
        self.check_delivered_in_clock(delivered, now, artifact.time_origin_ns)
    }
    fn check_delivered_in_clock(
        &self,
        delivered: &Delivered,
        now: u64,
        time_origin_ns: u64,
    ) -> Result<()> {
        let lot = self.config.contract.units().lot;
        let money_scale = 10_f64.powi(i32::from(self.config.contract.money_decimals));
        if delivered.received_ns != now
            || delivered.time != crate::joint::belief_qvi::model_time(time_origin_ns, now)?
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
    /// Current-book liquidity support check, independent of terminal value.
    /// It verifies both reachable inventory extremes against observed depth
    /// with own orders excluded. The released distance is a support limit,
    /// not a future exit-price law or a proof of G_g; the joint terminal
    /// policy is evaluated separately under the same physical kernel.
    /// Upper bound on our visible size at each price. An unresolved amend
    /// can be visible at either price until the exchange confirms its effect.
    pub fn own_displayed_bounds(&self) -> Result<BTreeMap<(i64, i64), i128>> {
        let mut sizes = BTreeMap::new();
        for (&id, managed) in self.orders.iter().filter(|(_, o)| !o.order.terminal) {
            let order = &managed.order;
            let mut prices = BTreeSet::from([managed.price]);
            if matches!(order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. }) {
                let intent = self.commands.values().find(|intent| {
                    matches!(intent.status, CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown)
                        && matches!(&intent.command.action, Action::Amend { key, .. }
                            if key.id == id && key.generation == managed.generation)
                }).ok_or("unresolved amend lacks price evidence")?;
                if let Action::Amend { price, .. } = &intent.command.action {
                    prices.insert(price.checked_mul(self.config.contract.units().tick)
                        .ok_or("amend price overflow")?);
                    prices.insert(intent.previous_price.ok_or("unresolved amend lacks previous price")?);
                }
            }
            for price in prices {
                let size = sizes.entry((order.side, price)).or_insert(0i128);
                *size = size.checked_add(i128::from(order.remaining_bound()))
                    .ok_or("own displayed size overflow")?;
            }
        }
        Ok(sizes)
    }

    fn exit_depth_gate(&self, low: i64, high: i64, mark: i64) -> Result<()> {
        let Some(ticks) = self
            .continuous
            .as_ref()
            .and_then(|a| a.action_support.as_ref())
            .and_then(|m| m.exit_ticks)
        else {
            return Ok(());
        };
        if !(ticks.is_finite() && ticks >= 0.0) {
            return Err("invalid release exit distance".into());
        }
        let tick = i128::from(self.config.contract.units().tick);
        let allowed = (ticks * tick as f64).floor();
        if !allowed.is_finite() || allowed >= i128::MAX as f64 {
            return Err("exit distance overflow".into());
        }
        let allowed = allowed as i128;
        let refuse = || -> Result<()> {
            Err("OutOfDomain: the live book cannot close the worst reachable inventory within the release's exit distance".into())
        };
        let (Some(coverage), None) = (self.book.coverage.as_ref(), self.book.invalid.as_ref())
        else {
            return refuse();
        };
        let own = self.own_displayed_bounds()?;
        let external = |side: i64, price: i64, quantity: i64| -> Result<i128> {
            let reserved = own.get(&(side, price)).copied().unwrap_or(0);
            Ok((i128::from(quantity) - reserved).max(0))
        };
        for (quantity, sell) in [(i128::from(high), true), (-i128::from(low), false)] {
            if quantity <= 0 {
                continue;
            }
            let levels: Vec<(i64, i128)> = if sell {
                self.book
                    .bids
                    .iter()
                    .rev()
                    .take_while(|(p, _)| **p >= coverage.bid_floor)
                    .map(|(p, q)| external(1, *p, *q).map(|q| (*p, q)))
                    .collect::<Result<_>>()?
            } else {
                self.book
                    .asks
                    .iter()
                    .take_while(|(p, _)| **p <= coverage.ask_ceiling)
                    .map(|(p, q)| external(-1, *p, *q).map(|q| (*p, q)))
                    .collect::<Result<_>>()?
            };
            let mut remaining = quantity;
            let mut cost = 0i128;
            for (price, volume) in levels {
                let take = remaining.min(volume);
                let distance = if sell {
                    i128::from(mark) - i128::from(price)
                } else {
                    i128::from(price) - i128::from(mark)
                };
                cost = cost
                    .checked_add(distance.checked_mul(take).ok_or("exit cost overflow")?)
                    .ok_or("exit cost overflow")?;
                remaining -= take;
                if remaining == 0 {
                    break;
                }
            }
            if remaining != 0
                || cost
                    > allowed
                        .checked_mul(quantity)
                        .ok_or("exit allowance overflow")?
            {
                return refuse();
            }
        }
        Ok(())
    }
    pub(crate) fn check_risk_horizon(&self, now: u64) -> Result<()> {
        // The explicit mandate first (§4.3): T, gross and holding limits.
        let mandate = &self.config.mandate;
        mandate.complete()?;
        if mandate
            .max_exposure_atom_ns
            .is_some_and(|limit| self.exposure_atom_ns >= limit)
        {
            return Err("directional exposure-time budget exhausted: no new risk".into());
        }
        self.check_horizon(now, true)?;
        if let (Some(since), Some(limit)) = (self.position_since_ns, mandate.max_holding_ns)
            && now.saturating_sub(since) > limit
        {
            return Err("position held beyond the mandate's holding limit: no new risk".into());
        }
        Ok(())
    }
    /// The valuation horizon alone: a finite absolute T, before the venue's
    /// next funding settlement on a valid server-clock conversion. This is
    /// what a no-send valuation of a hypothetical Maker action needs; it
    /// grants no quote side, exposure, holding or exit authorization, which
    /// `check_risk_horizon` adds for an action that may be sent.
    pub(crate) fn check_evaluation_horizon(&self, now: u64) -> Result<()> {
        self.check_horizon(now, false)
    }
    /// `through_t`: the server-clock proof must remain valid until T (an
    /// action that may be sent). A valuation converts T with the current
    /// valid proof's offset bound instead.
    fn check_horizon(&self, now: u64, through_t: bool) -> Result<()> {
        let mandate = &self.config.mandate;
        if mandate.expires_ns.is_none_or(|t| now >= t) {
            return Err("risk mandate expired at its absolute T: no new risk".into());
        }
        // The release does not model funding cash flows: the authorization
        // must end before the venue's next settlement (premiumIndex
        // nextFundingTime), and an unknown schedule admits nothing.
        let clock = self
            .authority_sources
            .get("/fapi/v1/time")
            .filter(|proof| {
                proof.receive_ns <= now
                    && proof.valid_until_ns.is_some_and(|until| {
                        if through_t {
                            mandate.expires_ns.is_some_and(|t| t <= until)
                        } else {
                            now <= until
                        }
                    })
                    && !self.authority_faults.contains_key("/fapi/v1/time")
            })
            .ok_or("funding deadline lacks a valid server-clock conversion through T")?;
        let wall = clock
            .wall_time_ns
            .ok_or("funding deadline lacks received wall time")?;
        let (_, upper_ms) = clock
            .clock_offset_ms
            .ok_or("funding deadline lacks server offset bound")?;
        let terminal = mandate.expires_ns.ok_or("risk mandate has no T")?;
        // The offset is server minus local wall time. Preserve nanoseconds;
        // both serverTime and the recorded local wall sample were truncated
        // to milliseconds. Their two rounding intervals are added upward.
        let server_terminal_upper = i128::from(wall)
            + i128::from(
                terminal
                    .checked_sub(clock.receive_ns)
                    .ok_or("T predates clock proof")?,
            )
            + i128::from(upper_ms) * 1_000_000
            + 2_000_000;
        if server_terminal_upper <= 0 {
            return Err("invalid server deadline conversion".into());
        }
        match &self.funding_forecast {
            Some(f) if server_terminal_upper < i128::from(f.next_funding_ms) * 1_000_000 => {}
            Some(_) => {
                return Err(
                    "authorization spans the next funding settlement, which the release does not model"
                        .into(),
                );
            }
            None => return Err("funding schedule unknown: no new risk".into()),
        }
        Ok(())
    }
    /// Prefix exposure and visible exit liquidity need no private balance.
    /// They do not establish margin, reconciliation or whole-path safety.
    pub(crate) fn check_prefix_exposure(&self, mark: i64) -> Result<(i64, i64)> {
        let mandate = &self.config.mandate;
        let active: Vec<_> = self.orders.values().filter(|o| !o.order.terminal).collect();
        if active.len() > self.config.maximum_orders {
            return Err("active order capacity exceeded".into());
        }
        let (low, high) =
            crate::orders::exposure_of(self.ledger.position, active.iter().map(|o| &o.order))?;
        self.config.mandate.exposure(low, high)?;
        self.exit_depth_gate(low, high, mark)?;
        // Gross: |position| plus every remaining order on both sides.
        let gross = i128::from(high) - i128::from(low) + i128::from(self.ledger.position).abs();
        match mandate.max_gross_quantity_atoms {
            crate::risk::GrossQuantityLimit::Unauthorized => {
                return Err("gross exposure is not authorized".into());
            }
            crate::risk::GrossQuantityLimit::Fixed(limit) if gross > i128::from(limit) => {
                return Err("reachable gross quantity exceeds the mandate".into());
            }
            _ => {}
        }
        Ok((low, high))
    }

    fn funded_margin(&self, health: &AccountHealth, now: u64) -> Result<AccountMargin> {
        let contract = &self.config.contract;
        let mut margin = AccountMargin::at_position(health, self.ledger.position, &self.config.mandate);
        for (&id, managed) in self.orders.iter().filter(|(_, o)| !o.order.terminal) {
            // Passive fills take their resting price. A sell IOC may execute
            // above its limit, and a market order has no limit on either side.
            let price = if managed.reduce_only {
                match self.commands.get(&id).map(|intent| &intent.command.action) {
                    Some(Action::Reduce { side: 1, limit: Some(_), .. }) => managed.price,
                    _ => contract.limits.max_price,
                }
            } else {
                managed.price
            };
            let fee = contract.execution_fee_reserve(
                price, managed.order.remaining_bound(), managed.reduce_only, now,
            )?;
            margin.reserve_fee(fee)?;
        }
        Ok(margin)
    }

    /// Marked account resources and the most expensive existing open price.
    /// Public Shadow has no private snapshot and uses its public scope.
    pub(crate) fn direct_post_margin(&self, now: u64) -> Result<Option<(AccountMargin, i64)>> {
        if self.health.is_none() {
            return Ok(None);
        }
        let health = self.marked(self.reconciled(now)?)?;
        let margin = self.funded_margin(&health, now)?;
        let worst_price = self.orders.values()
            .filter(|order| !order.order.terminal)
            .map(|order| order.price)
            .fold(health.mark_price, i64::max);
        Ok(Some((margin, worst_price)))
    }

    pub(crate) fn check_risk(&self, now: u64) -> Result<()> {
        self.check_risk_horizon(now)?;
        let h = self.marked(self.healthy(now)?)?;
        let (low, high) = self.check_prefix_exposure(h.mark_price)?;
        let active = self.orders.values().filter(|o| !o.order.terminal);
        let quantity = self.config.mandate.max_gross_quantity_atoms
            .funding_quantity(self.ledger.position, low, high)?;
        let price = active.map(|o| o.price).fold(h.mark_price, i64::max);
        let position_notional = self.config.contract.notional(
            h.mark_price,
            self.ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?,
        )?;
        self.funded_margin(&h, now)?
            .check(&self.config.contract, price, quantity)?;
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
    /// Build a hypothetical execution prefix for QVI diagnostics. Only new
    /// Maker commands in this plan skip live authorization/account gates;
    /// existing intents and protective commands keep their normal gates. The
    /// clone is used only for binding a numerical successor, not for replay or
    /// dispatch, and no originating decision certificate is created here.
    pub(crate) fn preview_valuation_plan(
        &self,
        plan: &Plan,
        now_ns: u64,
        expires_ns: u64,
    ) -> Result<Self> {
        let mut next = self.clone();
        next.prepare_prefix(plan, now_ns, expires_ns, true)?;
        Ok(next)
    }
    fn prepare(&mut self, plan: &Plan, now: u64, expires: u64) -> Result<()> {
        self.prepare_prefix(plan, now, expires, false)
    }
    /// Every new command occupies a pending record, including commands that
    /// will wait for an acknowledgement before activation.
    pub(crate) fn pending_command_headroom(&self) -> Result<usize> {
        let pending = self.commands.values().filter(|intent| {
            matches!(intent.status,
                CommandStatus::Waiting | CommandStatus::Prepared
                    | CommandStatus::Attempted | CommandStatus::Unknown)
        }).count();
        self.config.maximum_commands.checked_sub(pending)
            .ok_or_else(|| "pending command capacity exceeded".into())
    }

    fn prepare_prefix(
        &mut self,
        plan: &Plan,
        now: u64,
        expires: u64,
        valuation_only: bool,
    ) -> Result<()> {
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
        if plan.commands.len() > self.pending_command_headroom()? {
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
            } else if valuation_only {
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
                    decision_certificate: None,
                    command: command.clone(),
                    status: CommandStatus::Waiting,
                    created_ns: now,
                    attempted_ns: None,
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
        self.activate_ready_prefix(now, valuation_only.then_some(plan))?;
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
        self.activate_ready_prefix(now, None)
    }
    fn activate_ready_prefix(&mut self, now: u64, valuation_plan: Option<&Plan>) -> Result<()> {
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
            let maker = matches!(
                intent.command.action,
                Action::Post { .. } | Action::Amend { .. }
            );
            let hypothetical = maker
                && valuation_plan.is_some_and(|plan| plan.commands.iter().any(|c| c.id == id));
            if hypothetical {
                // Require real market geometry, venue filters and modeled
                // action support. No assertion about private account health,
                // permissions or statistical/economic qualification follows.
                if let Err(reason) = self.valuation_quote_gate(&intent.command.action, now) {
                    let item = self.commands.get_mut(&id).ok_or("missing intent")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason);
                    continue;
                }
            } else if (maker
                && (self.healthy(now).is_err()
                    || self.quote_gate(&intent.command.action, now).is_err()))
                || (matches!(intent.command.action, Action::Reduce { .. })
                    && !self.position_confirmed)
            {
                continue;
            }
            // A fact event must never be rejected because a subsequent command
            // is now illegal. Activation failures abandon only the unsent child.
            let mut trial = self.clone();
            match trial.activate(&intent, now, hypothetical) {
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
    /// Bind physical mark wealth to the currently authoritative contract.
    /// A matching hash label alone does not prove that a serialized model's
    /// numeric tick/lot conversion was built from those exact units.
    fn check_artifact_contract(
        &self,
        artifact: &crate::joint::qvi_runtime::Artifact,
    ) -> Result<()> {
        if !artifact
            .model
            .identity
            .same_market_rules(&self.config.contract.identity)
        {
            return Err("model belongs to another account/product contract".into());
        }
        if let Some(hash) = &artifact.contract_hash {
            if hash != &crate::joint::controller::fingerprint(&self.config.contract)? {
                return Err("model money-contract identity does not match current contract".into());
            }
        } else {
            return Err("joint model lacks authoritative money-contract identity".into());
        }
        if artifact.joint.price_atoms_per_tick != self.config.contract.units().tick {
            return Err("joint observation price units do not match current contract".into());
        }
        if let Some(wealth) = artifact.joint.mark_wealth.as_ref() {
            let units = self.config.contract.units();
            let expected = self.config.contract.notional(units.tick, units.lot)? as f64
                / 10_f64.powi(i32::from(self.config.contract.money_decimals));
            if !expected.is_finite() || expected <= 0.0 || wealth.tick_lot_value != expected {
                return Err("joint mark wealth units do not match current contract".into());
            }
        }
        if let Some(risk) = artifact.joint.law.path_risk.as_ref() {
            risk.validate()?;
            if risk.time_origin_ns != artifact.time_origin_ns
                || risk.mandate.expires_ns != Some(artifact.expires_ns)
                || risk.money_decimals != self.config.contract.money_decimals
                || risk.initial_cash_product_atoms != self.config.initial_cash
                || crate::joint::controller::fingerprint(&risk.mandate)?
                    != crate::joint::controller::fingerprint(&self.config.mandate)?
            {
                return Err("joint physical risk contract differs from current account mandate, money units or fixed T".into());
            }
            if let Some(law) = &risk.isolated_margin {
                let contract = &self.config.contract;
                if law.brackets != contract.maintenance
                    || law.price_atoms_per_tick != contract.units().tick
                    || law.notional_multiplier != contract.notional_multiplier()?
                    || self
                        .health
                        .as_ref()
                        .is_some_and(|h| h.position_equity.is_none())
                {
                    return Err("joint isolated margin law differs from the venue contract or the account is not isolated".into());
                }
            }
        }
        if let Some(approved) = &self.config.mandate.exit_policy
            && approved != &artifact.approved_exit_policy_identity()?
        {
            return Err(
                "model disposal policy differs from explicitly approved T/g contract".into(),
            );
        }
        Ok(())
    }
    /// Official eligibility and execution safety for a quote, rechecked at
    /// activation and send. Economic action selection belongs to the joint QVI.
    pub(crate) fn check_model_available(&self) -> Result<()> {
        if let Some(reason) = self
            .model_fault
            .as_ref()
            .or(self.model_unavailable.as_ref())
        {
            return Err(format!("ModelUnavailable: {reason}"));
        }
        if self
            .public_sources
            .values()
            .any(|source| source.identified_gap())
        {
            return Err("ModelUnavailable: public observation history gap".into());
        }
        Ok(())
    }
    /// Check the current causal posterior for a consumer that can budget its
    /// error. Economic and path-risk qualification are separate checks.
    pub(crate) fn check_joint_support_for_control(&self) -> Result<()> {
        self.joint_control_budget()?
            .ok_or(crate::joint::belief_qvi::projection::UNQUALIFIED)?;
        Ok(())
    }

    pub(crate) fn joint_control_budget(
        &self,
    ) -> Result<Option<crate::joint::qvi::ConditionedBellmanBudget>> {
        let (Some(record), Some(artifact), Some(posterior)) = (
            &self.continuous_likelihood,
            &self.continuous,
            &self.continuous_joint,
        ) else {
            return Ok(None);
        };
        if record.time != posterior.time {
            return Ok(None);
        }
        let kernel_version = artifact.current_joint_kernel_version()?;
        record.operator_error.control_value_budget(
            &kernel_version,
            &crate::joint::controller::fingerprint(posterior)?,
            posterior,
            record.support_projection.is_none(),
        )
    }


    /// Qualification for consumers whose payoff has no error transport.
    pub(crate) fn check_exact_joint_support(&self) -> Result<()> {
        let record = self.continuous_likelihood.as_ref()
            .ok_or(crate::joint::belief_qvi::projection::UNQUALIFIED)?;
        let artifact = self.continuous.as_ref()
            .ok_or("joint operator error lacks installed artifact")?;
        if record.support_projection.is_none()
            && record.operator_error.exact_for_unbudgeted_control(&artifact.current_joint_kernel_version()?)
        {
            Ok(())
        } else {
            Err(crate::joint::belief_qvi::projection::UNQUALIFIED.into())
        }
    }
    pub fn quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        if matches!(action, Action::Post { .. } | Action::Amend { .. }) {
            self.check_model_available()?;
            self.check_joint_support_for_control()?;
            self.action_support_gate(action)?;
            self.authority_rate_gate(now_ns)?;
            if !self.authority_faults.is_empty() {
                return Err("official source unavailable".into());
            }
            if let Some((side, _)) = self.quote_side_price(action)?
                && !self.config.mandate.allows_side(side)
            {
                return Err("risk mandate does not authorize quoting this side".into());
            }
        }
        self.passive_quote_eligibility(action, now_ns)?;
        self.price_band_gate(action, now_ns)
    }
    /// Exchange capacities are upper bounds on the configured local budget.
    /// Refresh cannot grant a larger mandate or silently remove a dimension.
    pub(crate) fn authority_rate_gate(&self, now_ns: u64) -> Result<()> {
        let mut kinds = vec![
            "cancel",
            "query",
            "deadman",
            "cancel_all_orders",
            "public_read",
            "listen_key",
            "ws_connect",
            "ws_message",
        ];
        if self.config.contract.capabilities.reduce_only_limit
            || self.config.contract.capabilities.reduce_only_market
        {
            kinds.push("reduce");
        }
        let needed = |key: &String| {
            key.starts_with("x-mbx-used-weight-")
                || kinds.iter().any(|kind| {
                    self.requests
                        .command_costs
                        .get(*kind)
                        .and_then(|costs| costs.get(key))
                        .is_some_and(|cost| *cost > 0)
                })
                || self
                    .config
                    .requests
                    .budget
                    .protected
                    .get(key)
                    .is_some_and(|cost| *cost > 0)
        };
        if self.requests.budget.protected.is_empty()
            || self.requests.budget.limits.keys().any(|key| {
                needed(key)
                    && self
                        .requests
                        .budget
                        .protected
                        .get(key)
                        .copied()
                        .unwrap_or(0)
                        == 0
            })
        {
            return Err("derived protection request reserve unavailable".into());
        }
        let observed = self
            .authority_sources
            .get("/fapi/v1/exchangeInfo")
            .ok_or("official request limits unavailable")?;
        if observed.receive_ns > now_ns
            || observed.valid_until_ns.is_none_or(|until| now_ns >= until)
            || observed.rate_limits.is_empty()
            || observed.contract_sha256
                != crate::joint::controller::fingerprint(&self.config.contract)?
        {
            return Err("official request limits stale or unidentified".into());
        }
        if !observed
            .rate_limits
            .keys()
            .any(|key| key.starts_with("x-mbx-used-weight-"))
        {
            return Err("official REQUEST_WEIGHT unavailable".into());
        }
        for (key, live) in &observed.rate_limits {
            let local = self
                .requests
                .budget
                .limits
                .get(key)
                .ok_or("official request dimension missing from local budget")?;
            if live.window_ms == 0
                || live.capacity == 0
                || local.window_ms != live.window_ms
                || local.capacity > live.capacity
            {
                return Err("local request budget exceeds official limits".into());
            }
        }
        if self
            .requests
            .budget
            .limits
            .keys()
            .any(|key| key.starts_with("x-mbx-") && !observed.rate_limits.contains_key(key))
        {
            return Err("configured request dimension absent from official response".into());
        }
        Ok(())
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
    /// The release's action support domain (§5.3) for a post or amend:
    /// order size, command kind, best-price improvement and level share.
    fn action_support_gate(&self, action: &Action) -> Result<()> {
        let manifest = self
            .continuous
            .as_ref()
            .and_then(|a| a.action_support.as_ref())
            .ok_or("OutOfDomain: the release declares no action support domain")?;
        let (kind, side, price, lots) = match action {
            Action::Post {
                side, price, lots, ..
            } => ("post", i64::from(*side), *price, *lots),
            Action::Amend {
                key,
                price,
                total_lots,
                ..
            } => (
                "amend",
                self.orders
                    .get(&key.id)
                    .ok_or("unknown amend order")?
                    .order
                    .side,
                *price,
                *total_lots,
            ),
            _ => return Ok(()),
        };
        if !manifest.kinds.iter().any(|k| k == kind) || lots > manifest.maximum_order_lots {
            return Err(format!(
                "OutOfDomain: {kind} of {lots} lots outside the action support"
            ));
        }
        let units = self.config.contract.units();
        let atoms = price.checked_mul(units.tick).ok_or("price overflow")?;
        let best = if side > 0 {
            self.book.bids.last_key_value()
        } else {
            self.book.asks.first_key_value()
        }
        .map(|(p, _)| *p)
        .ok_or("OutOfDomain: no best price to place against")?;
        let improves = if side > 0 { atoms > best } else { atoms < best };
        if improves && !manifest.improve_best {
            return Err(
                "OutOfDomain: a quote improving the best price has no response evidence".into(),
            );
        }
        let depth = if side > 0 {
            self.book.bids.get(&atoms)
        } else {
            self.book.asks.get(&atoms)
        }
        .copied()
        .unwrap_or(0);
        let own = lots.checked_mul(units.lot).ok_or("quantity overflow")?;
        let share = own as f64 / (depth.saturating_add(own)).max(1) as f64;
        if share > manifest.maximum_level_share {
            return Err(format!(
                "OutOfDomain: the order would be {share:.3} of its level (support {})",
                manifest.maximum_level_share
            ));
        }
        Ok(())
    }
    /// Fees are authoritative eligibility facts and QVI wealth inputs. This
    /// boundary checks lawful passive execution without a second economic policy.
    pub fn passive_quote_eligibility(&self, action: &Action, now_ns: u64) -> Result<()> {
        let Some((side, price_ticks)) = self.quote_side_price(action)? else {
            return Ok(());
        };
        self.config
            .contract
            .fee_schedule
            .as_ref()
            .filter(|schedule| schedule.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule: new quotes withheld")?;
        self.check_passive_geometry(side, price_ticks)
    }
    fn valuation_quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        self.action_support_gate(action)?;
        let (side, price) = self
            .quote_side_price(action)?
            .ok_or("missing passive quote")?;
        self.check_passive_geometry(side, price)?;
        self.price_band_gate(action, now_ns)
    }
    fn check_passive_geometry(&self, side: i64, price_ticks: i64) -> Result<()> {
        let price = price_ticks
            .checked_mul(self.config.contract.units().tick)
            .ok_or("quote price overflow")?;
        if self.book.invalid.is_some() {
            return Err("passive quote requires valid canonical book".into());
        }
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
        if bid >= ask || (side > 0 && price >= ask) || (side < 0 && price <= bid) {
            return Err("post-only quote at or through opposite touch".into());
        }
        Ok(())
    }
    fn activate(&mut self, intent: &Intent, now: u64, hypothetical: bool) -> Result<()> {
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
                // Valuation uses the released execution law on a detached
                // preview. Transport capabilities belong to live activation.
                if (!hypothetical && !caps.post_only)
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
                if !hypothetical {
                    self.check_risk(now)?;
                }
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
                if !hypothetical && !caps.amend_loses_priority {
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
                if !hypothetical {
                    self.check_risk(now)?;
                }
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
                    if !caps.reduce_only_market {
                        return Err("reduce-only market unsupported".into());
                    }
                    let rules = self
                        .config
                        .contract
                        .market_limits
                        .as_ref()
                        .ok_or("missing market rules")?;
                    if quantity < rules.min_quantity
                        || quantity > rules.max_quantity
                        || quantity % rules.units.lot != 0
                    {
                        return Err("reduce market quantity outside support".into());
                    }
                    mark
                };
                self.orders.insert(
                    intent.command.id,
                    ManagedOrder {
                        order: Order::new(i64::from(*side), quantity)?,
                        generation: 0,
                        price,
                        reduce_only: true,
                    },
                );
            }
        }
        Ok(())
    }
    /// A reduce-only order may only shrink confirmed inventory. It opposes
    /// the position, and together with every other own order on its side it
    /// cannot cross zero whichever of them fill. An own order on the other
    /// side blocks it: the two could match each other and no venue
    /// self-trade prevention is assumed.
    fn check_reduce(&self, own_order: u64, side: i8, quantity: i64) -> Result<()> {
        if !self.position_confirmed {
            return Err("reduce requires a reconciled position".into());
        }
        let side = i64::from(side);
        if quantity <= 0 || side != -self.ledger.position.signum() {
            return Err("reduce does not oppose confirmed inventory".into());
        }
        let mut reserved = quantity;
        for (id, managed) in &self.orders {
            if *id == own_order || managed.order.terminal {
                continue;
            }
            if managed.order.side != side {
                return Err("reduce could match an own resting order".into());
            }
            reserved = reserved
                .checked_add(managed.order.remaining_bound())
                .ok_or("reduce exposure overflow")?;
        }
        if reserved
            > self
                .ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?
        {
            return Err("reduce exceeds confirmed inventory".into());
        }
        Ok(())
    }
    /// A prepared cancel, or a prepared reduce that the current position
    /// still admits. A reduce that a later trip or fill made unsafe waits for
    /// expiry instead of failing its send.
    /// Whether an attempted write (admitted and durable, not yet handed to
    /// its socket) still passes, at `now_ns` and on this state, every check
    /// its `Event::Attempt` made: the intent unexpired under the same rules;
    /// a reduce still opposing confirmed inventory; a post or amend within
    /// the risk mandate on reconciled, usable facts, with official fee eligibility
    /// and the price band at the current book and mark, not crossing the
    /// current canonical book (post-only), with the independent health and
    /// deadman gate armed and loss budget left. Nothing is reserved again.
    /// A cancel always passes: it only lowers risk.
    pub fn attempt_still_admissible(&self, command_id: u64, now_ns: u64) -> Result<()> {
        let intent = self
            .commands
            .get(&command_id)
            .ok_or("unknown attempted command")?;
        if intent.status != CommandStatus::Attempted
            || now_ns >= intent.expires_ns
            || intent.rule_version != self.config.contract.identity.rules_version
        {
            return Err("stale or no longer attempted intent".into());
        }
        let action = &intent.command.action;
        match action {
            Action::Cancel { .. } => return Ok(()),
            Action::Reduce { side, lots, .. } => {
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                return self.check_reduce(command_id, *side, quantity);
            }
            Action::Post { .. } | Action::Amend { .. } => {}
        }
        self.check_intent_model(intent, now_ns)?;
        self.check_risk(now_ns)?;
        self.quote_gate(action, now_ns)?;
        let (side, price) = self
            .quote_side_price(action)?
            .ok_or("quote without side or price")?;
        let price = price
            .checked_mul(self.config.contract.units().tick)
            .ok_or("price overflow")?;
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
        if (side > 0 && price >= ask) || (side < 0 && price <= bid) {
            return Err("post-only write would cross the current canonical book".into());
        }
        let mut safety = self.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if !safety.healthy(self.config.contract.identity.rules_version) || !safety.armed() {
            return Err("independent health/deadman gate is not armed".into());
        }
        safety.check_budget(&self.config.mandate)
    }
    /// Shared by the scheduler and the durable withdrawal event. A waiting
    /// child has no prepared order mutation to undo; exchange eligibility
    /// is checked upon activation, not against an unconfirmed predecessor.
    fn unsent_maker_eligibility(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        self.check_intent_model(intent, now_ns)?;
        if intent.status == CommandStatus::Prepared {
            self.quote_gate(&intent.command.action, now_ns)?;
        }
        Ok(())
    }
    fn check_intent_model(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        if now_ns < intent.created_ns || now_ns >= self.feedback_send_deadline_ns(intent.command.id)? {
            return Err("Maker attempt is outside its originating feedback review".into());
        }
        let certificate = intent
            .decision_certificate
            .as_ref()
            .ok_or("risk intent lacks its originating decision certificate")?;
        let artifact = self
            .continuous
            .as_ref()
            .ok_or("risk intent lacks its model")?;
        self.check_artifact_contract(artifact)?;
        if !certificate.risk_increasing
            || !certificate.admits_send()
            || certificate.artifact_hash != artifact.identity()?.0
            || certificate.value_hash != artifact.value_hash()?
            || certificate.checked_ns != intent.created_ns
            || certificate.expires_ns < intent.expires_ns
        {
            return Err(
                "risk intent decision belongs to another model/value or expired authorization"
                    .into(),
            );
        }
        Ok(())
    }
    fn feedback_fact_watermark_hash(&self) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            &self.source_sequences, &self.public_sources, &self.continuous_sources,
        ))
    }
    /// The first of the selected review, absolute T, and command expiry. Do
    /// not transfer authorization between plans sharing a flow/template name.
    /// Fresh evidence requires revaluation; it is not a new dispatch right.
    pub fn feedback_send_deadline_ns(&self, id: u64) -> Result<u64> {
        use crate::joint::controller::fingerprint;
        let intent = self.commands.get(&id).ok_or("missing feedback intent")?;
        let certificate = intent
            .decision_certificate
            .as_ref()
            .ok_or("missing Maker certificate")?;
        let proposal = self
            .last_continuous
            .as_ref()
            .ok_or("missing durable feedback decision")?;
        let latest = self
            .last_action_assessment
            .as_ref()
            .ok_or("missing current feedback assessment")?;
        let artifact = self.continuous.as_ref().ok_or("missing feedback release")?;
        let command = proposal
            .plan
            .commands
            .iter()
            .find(|command| command.id == id)
            .ok_or("command outside originating feedback plan")?;
        if !matches!(
            intent.command.action,
            Action::Post { .. } | Action::Amend { .. }
        ) || proposal.replay_version != crate::joint::qvi_runtime::PROPOSAL_REPLAY_VERSION
            || self.last_continuous_execution_signature.as_ref()
                != Some(&crate::joint::qvi_runtime::feedback_execution_signature(self)?)
            || proposal.feedback_cancel_ttl_ns != self.feedback_cancel_ttl_ns
            || latest.engine_sequence != proposal.engine_sequence
            || latest.readiness.candidate_hash != certificate.candidate_hash
            || proposal.feedback_candidate_hash()? != certificate.candidate_hash
            || proposal.now_ns != intent.created_ns
            || fingerprint(command)? != fingerprint(&intent.command)?
            || self.last_continuous_dispatch_watermark_hash.as_ref()
                != Some(&self.feedback_fact_watermark_hash()?)
        {
            return Err(
                "Maker feedback identity or causal watermark changed before dispatch".into(),
            );
        }
        Ok(intent
            .expires_ns
            .min(self.risk_send_deadline_ns()?)
            .min(artifact.model_deadline_ns(proposal.decision.next_review)?))
    }
    pub fn safety_sendable(&self, command_id: u64, now: u64) -> bool {
        let Some(intent) = self.commands.get(&command_id) else {
            return false;
        };
        if intent.status != CommandStatus::Prepared || now >= intent.expires_ns {
            return false;
        }
        match &intent.command.action {
            Action::Cancel { .. } => true,
            Action::Reduce { side, lots, .. } => lots
                .checked_mul(self.config.contract.units().lot)
                .is_some_and(|quantity| self.check_reduce(command_id, *side, quantity).is_ok()),
            _ => false,
        }
    }
    /// Exclusive send deadline for new risk under the fixed absolute T.
    /// Protection requests retain their own authorization and deadlines.
    pub fn risk_send_deadline_ns(&self) -> Result<u64> {
        let artifact = self
            .continuous
            .as_ref()
            .ok_or("no installed model for new risk")?;
        let terminal = artifact.value_terminal_time()?;
        if terminal != artifact.model_time(artifact.expires_ns)? {
            return Err("value terminal differs from absolute authorization deadline".into());
        }
        Ok(artifact.expires_ns)
    }
    fn session_expired(&self, now: u64) -> Result<bool> {
        let Some(artifact) = &self.continuous else {
            return Ok(false);
        };
        let end = artifact.value_terminal_time()?;
        if !end.is_finite() {
            return Err("invalid QVI terminal horizon".into());
        }
        Ok(now >= artifact.expires_ns || artifact.model_time(now)? >= end)
    }
    fn session_settled(&self) -> bool {
        self.ledger.position == 0
            && self.orders.values().all(|o| o.order.terminal)
            && self.commands.values().all(|c| {
                matches!(
                    c.status,
                    CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
                )
            })
    }
    /// The one reduce-only order the verified capabilities allow right now,
    /// with its quantity in atoms, or the reason none can be sent.
    fn exit_reduce(&self, now: u64) -> std::result::Result<(Action, i64), &'static str> {
        if !self.position_confirmed {
            return Err("position_unconfirmed");
        }
        if self.reduce_refusals >= MAXIMUM_REDUCE_REFUSALS {
            return Err("reduce_refused_repeatedly");
        }
        if now < self.reduce_retry_ns {
            return Err("reduce_refusal_backoff");
        }
        if self.commands.values().any(|c| {
            matches!(c.command.action, Action::Reduce { .. })
                && matches!(
                    c.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
        }) {
            return Err("reduce_in_flight");
        }
        let position = self.ledger.position;
        let side = -position.signum();
        let mut available = position.checked_abs().ok_or("position_overflow")?;
        for managed in self.orders.values().filter(|o| !o.order.terminal) {
            if managed.order.side != side {
                return Err("own_order_on_opposite_side");
            }
            available = available.saturating_sub(managed.order.remaining_bound());
        }
        let contract = &self.config.contract;
        let caps = &contract.capabilities;
        let lot = contract.units().lot;
        let whole = |quantity: i64| quantity / lot * lot;
        if whole(available) <= 0 {
            return Err("below_one_lot_or_covered_by_own_orders");
        }
        let side = side as i8;
        // Preferred: an IOC limit at the observed touch. It is executable now
        // and can never fill worse than that price; a market order cannot
        // bound slippage, so it is used only when no limit exit is possible.
        let mut refused = "no_reduce_capability";
        if caps.reduce_only_limit {
            match self.limit_exit(now, side, available) {
                Ok(exit) => return Ok(exit),
                Err(reason) => refused = reason,
            }
        }
        if caps.reduce_only_market {
            let Some(rules) = &contract.market_limits else {
                return Err("missing_market_order_rules");
            };
            let quantity = whole(available.min(rules.max_quantity));
            if quantity >= rules.min_quantity && quantity % rules.units.lot == 0 {
                return Ok((
                    Action::Reduce {
                        side,
                        lots: quantity / lot,
                        limit: None,
                    },
                    quantity,
                ));
            }
            refused = "outside_market_order_rules";
        }
        Err(refused)
    }
    fn limit_exit(
        &self,
        now: u64,
        side: i8,
        available: i64,
    ) -> std::result::Result<(Action, i64), &'static str> {
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        if self.book.invalid.is_some()
            || self
                .system_health
                .as_ref()
                .is_some_and(|h| !h.book.is_usable(now))
        {
            return Err("no_usable_book_for_limit_exit");
        }
        let touch = if side < 0 {
            self.book.bids.last_key_value()
        } else {
            self.book.asks.first_key_value()
        };
        let price = *touch.ok_or("no_touch_price_for_limit_exit")?.0;
        let quantity = available.min(contract.limits.max_quantity) / lot * lot;
        if quantity <= 0 || contract.limits.check(price, quantity, true).is_err() {
            return Err("outside_limit_order_rules");
        }
        Ok((
            Action::Reduce {
                side,
                lots: quantity / lot,
                limit: Some(price / contract.units().tick),
            },
            quantity,
        ))
    }
    /// One cancel per live own order whose state is settled, numbered from
    /// `first_command_id`. Orders with a pending/UNKNOWN command are skipped
    /// until that command is reconciled. Used by the latched emergency and by
    /// the model-outage path, which cancels without any halt being latched.
    pub fn resting_cancels(&self, first_command_id: u64) -> Result<Vec<Command>> {
        let mut commands = Vec::new();
        if !self.config.contract.capabilities.cancel {
            return Ok(commands);
        }
        let mut id = first_command_id;
        for (order_id, managed) in &self.orders {
            if managed.order.terminal || managed.order.pending != Pending::None {
                continue;
            }
            commands.push(Command {
                id,
                after_ack: Vec::new(),
                action: Action::Cancel {
                    key: crate::joint::market::OrderKey {
                        id: *order_id,
                        generation: managed.generation,
                    },
                },
            });
            id = id.checked_add(1).ok_or("emergency identity overflow")?;
        }
        Ok(commands)
    }
    /// Emergency derived from durable facts alone: the latched tier, its
    /// reasons, the next bounded step and the inventory that step leaves.
    /// Cancels go first and never wait for reconciliation. An order with a
    /// pending/UNKNOWN command is skipped until that command is reconciled;
    /// a cancel request never proves the inventory disappeared.
    pub fn exit_plan(
        &self,
        now_ns: u64,
        first_command_id: u64,
    ) -> Result<Option<(SafeExit, Plan)>> {
        let Some((mut exit, fallback)) = self.protective_exit_plan(now_ns, first_command_id)? else {
            return Ok(None);
        };
        // Match release g to Core's complete scheduled-expiry protection,
        // including empty plans when g changes the held in-flight flow.
        if exit.reasons.iter().map(String::as_str).eq(["session_expired"])
            && self.check_model_available().is_ok()
            && let Some(artifact) = &self.continuous
            && self.check_artifact_contract(artifact).is_ok()
            && let Ok((binding, planned)) = artifact.disposal_plan(self, now_ns)
            && let Ok(planned_hash) = crate::joint::controller::fingerprint(&planned)
            && let Ok(fallback_hash) = crate::joint::controller::fingerprint(&fallback)
            && planned_hash == fallback_hash
        {
            exit.disposal = Some(binding);
            return Ok(Some((exit, planned)));
        }
        Ok(Some((exit, fallback)))
    }

    fn protective_exit_plan(
        &self,
        now_ns: u64,
        first_command_id: u64,
    ) -> Result<Option<(SafeExit, Plan)>> {
        let mut reasons: Vec<String> = self
            .halted
            .iter()
            .filter(|r| r.as_str() != "reconciliation_required")
            .cloned()
            .collect();
        if self.session_expired(now_ns)? {
            if !self.session_settled() {
                reasons.push("session_expired".into());
            }
        } else if self.health.as_ref().is_some_and(|h| {
            now_ns < h.valid_until_ns
                && now_ns < h.public_valid_until_ns
                && now_ns < h.private_valid_until_ns
                && now_ns >= h.strategy_valid_until_ns
        }) {
            reasons.push("strategy_permit_expired".into());
        }
        if reasons.is_empty() {
            return Ok(None);
        }
        reasons.sort();
        reasons.dedup();
        let tier = reasons
            .iter()
            .map(|r| {
                if self.reduce_halts.contains(r) {
                    ExitTier::Reduce
                } else {
                    ExitTier::of(r)
                }
            })
            .max()
            .unwrap_or_default();
        let mut commands = self.resting_cancels(first_command_id)?;
        let id = first_command_id
            .checked_add(commands.len() as u64)
            .ok_or("emergency identity overflow")?;
        let position = self.ledger.position;
        let mut exit = SafeExit {
            tier,
            reasons,
            residual_position: position,
            residual_reason: None,
            disposal: None,
        };
        if position == 0 {
            return Ok(Some((exit, Plan { commands })));
        }
        if tier == ExitTier::CancelOnly {
            exit.residual_reason = Some("cancel_only_tier".into());
        } else if !commands.is_empty() {
            exit.residual_reason = Some("cancelling_own_orders_first".into());
        } else {
            match self.exit_reduce(now_ns) {
                Ok((action, quantity)) => {
                    commands.push(Command {
                        id,
                        after_ack: Vec::new(),
                        action,
                    });
                    exit.residual_position = position - position.signum() * quantity;
                    if exit.residual_position != 0 {
                        exit.residual_reason = Some("beyond_one_reduce_order".into());
                    }
                }
                Err(reason) => exit.residual_reason = Some(reason.into()),
            }
        }
        Ok(Some((exit, Plan { commands })))
    }
    fn target(command: &Command) -> Result<u64> {
        match &command.action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => {
                Ok(key.id)
            }
            Action::Reduce { .. } => Ok(command.id),
        }
    }
    /// One event and the state derived after every event (live commit and
    /// journal replay alike, so a restart rebuilds the same state): the
    /// holding clock, the directional exposure-time consumed, and the
    /// latched margin first crossing (final design §4.3, §6.5).
    fn apply_inner(&mut self, event: &Event) -> Result<()> {
        self.apply_scoped(event, false)?;
        self.settle_identification()
    }
    /// Close the identification cycles whose order is terminal (or whose
    /// command never became an order) while the position is flat with no
    /// live order: charge each cycle's realized trading loss to the
    /// experiment budget and release its reservation. A function of the
    /// state, so replay settles the same cycles.
    fn settle_identification(&mut self) -> Result<()> {
        if self.safety.identification_cycles.is_empty()
            || self.ledger.position != 0
            || self.orders.values().any(|o| !o.order.terminal)
        {
            return Ok(());
        }
        let Some(mark) = self.official_mark.as_ref().map(|m| m.price_atoms) else {
            return Ok(());
        };
        let closed: Vec<(String, (u64, i128))> = self
            .safety
            .identification_cycles
            .iter()
            .filter(|(_, (command, _))| {
                self.commands.get(command).is_none_or(|intent| {
                    !matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown
                    )
                })
            })
            .map(|(id, cycle)| (id.clone(), *cycle))
            .collect();
        if closed.is_empty() {
            return Ok(());
        }
        let wealth = self.ledger.trading_wealth(mark, self.config.contract.money_decimals)?;
        for (id, (_, start)) in closed {
            let loss = start.checked_sub(wealth).ok_or("identification loss overflow")?.max(0);
            self.safety.charge_experiment(&id, loss)?;
            self.safety.release(&id);
            self.safety.identification_cycles.remove(&id);
        }
        Ok(())
    }
    fn apply_scoped(&mut self, event: &Event, joint_frame: bool) -> Result<()> {
        // A transport ACK/query is not a private-stream observation. Retain
        // the causal posterior before changing the authoritative order FSM.
        // Framed facts are consumed atomically by their actual JointFrame.
        if !joint_frame
            && self.continuous_joint.is_some()
            && self.continuous_state.is_some()
            && self.model_unavailable.is_none()
            && matches!(event, Event::Receipt(_) | Event::OrderClosed { .. })
        {
            self.apply_event(&Event::ModelUnavailable {
                reason: "order response lacks a complete joint query observation contract".into(),
                now_ns: self.clock_ns,
            })?;
        }
        let before_clock = self.clock_ns;
        let before_position = self.ledger.position;
        self.apply_event_scoped(event, joint_frame)?;
        if self.ledger.position == 0 {
            self.position_since_ns = None;
        } else if self.position_since_ns.is_none() {
            self.position_since_ns = Some(self.clock_ns);
        }
        // Framed executions become known at their receipt time, even when
        // queueing postpones application. Charge the old position until the
        // receipt boundary and the resulting position during processing.
        // For an earlier cross-source receipt, charge |q_new-q_old| over the
        // already elapsed interval as a conservative correction. Previously
        // consumed resource is never refunded by a late close.
        let dt = u128::from(self.clock_ns.saturating_sub(before_clock));
        let exposure_increment = if let Event::EvidenceApplied { frame, .. } = event {
            let boundary = frame.receive_ns.max(before_clock).min(self.clock_ns);
            let timely = u128::from(before_position.unsigned_abs())
                * u128::from(boundary.saturating_sub(before_clock))
                + u128::from(self.ledger.position.unsigned_abs())
                    * u128::from(self.clock_ns.saturating_sub(boundary));
            let correction = (i128::from(self.ledger.position) - i128::from(before_position))
                .unsigned_abs()
                * u128::from(before_clock.saturating_sub(frame.receive_ns));
            timely.checked_add(correction)
        } else {
            Some(u128::from(before_position.unsigned_abs()) * dt)
        };
        if let Some(exposure) =
            exposure_increment.and_then(|increment| self.exposure_atom_ns.checked_add(increment))
        {
            self.exposure_atom_ns = exposure;
        } else {
            self.halted.insert(RISK_NUMERIC_HALT.into());
        }
        if self
            .config
            .mandate
            .max_exposure_atom_ns
            .is_some_and(|limit| self.exposure_atom_ns >= limit)
        {
            self.halted.insert(EXPOSURE_BUDGET_HALT.into());
        }
        if self.ledger.position != 0
            && let Some(h) = &self.health
        {
            let margin = (|| -> Result<(i128, i128)> {
                let m = self.marked(h)?;
                let quantity = self
                    .ledger
                    .position
                    .checked_abs()
                    .ok_or("position overflow")?;
                let notional = self.config.contract.notional(m.mark_price, quantity)?;
                self.position_margin(&m, notional)
            })();
            match margin {
                Ok((own, needed)) if own < needed => {
                    self.halted.insert(MARGIN_CROSSING_HALT.into());
                }
                Err(_) => {
                    self.halted.insert(RISK_NUMERIC_HALT.into());
                }
                _ => {}
            }
        }
        // A1–D2 review, D1: the release's path-loss resource charges fill
        // costs only, so the total-wealth bound is the Core's. The loss that
        // counts is the liquidation-inclusive one: marked trading loss plus
        // the contract's exit reserve on the open position at the official
        // mark. Its first crossing of the mandate's maximum loss is latched
        // after every event (fills move the position, marks its value), so
        // new risk stops while the exit still fits, not after the marked
        // loss alone has used the whole budget.
        if let Some(mark) = &self.official_mark {
            let price = mark.price_atoms;
            let contract = &self.config.contract;
            let liquidation_loss = (|| -> Result<i128> {
                let wealth = self.ledger.trading_wealth(price, contract.money_decimals)?;
                let loss = self
                    .config
                    .initial_cash
                    .checked_sub(wealth)
                    .ok_or("loss overflow")?;
                let quantity = self
                    .ledger
                    .position
                    .checked_abs()
                    .ok_or("position overflow")?;
                let notional = contract.notional(price, quantity)?;
                let exit = crate::contracts::ratio_ceil(
                    notional,
                    contract.exit_reserve_numerator,
                    contract.exit_reserve_denominator,
                )?;
                loss.max(0)
                    .checked_add(exit)
                    .ok_or_else(|| "liquidation loss overflow".into())
            })();
            match liquidation_loss {
                Ok(loss) if loss > self.config.mandate.maximum_loss_product_atoms => {
                    self.halted.insert(LIQUIDATION_LOSS_HALT.into());
                }
                Err(_) => {
                    self.halted.insert(RISK_NUMERIC_HALT.into());
                }
                _ => {}
            }
        }
        // Local durable lifecycle facts are not random exchange messages.
        // An unsupported transition must retain the authoritative command and
        // stop model-based new risk, rather than rolling back a real attempt.
        let mut local_transported = false;
        if !joint_frame
            && matches!(
                event,
                Event::Attempt { .. }
                    | Event::Timeout { .. }
                    | Event::ExpireUnsent { .. }
                    | Event::WithdrawUnsent { .. }
                    | Event::Health(_)
            )
            && self.model_fault.is_none()
            && self.model_unavailable.is_none()
            && self.continuous.is_some()
            && self.continuous_joint.is_some()
        {
            let update = self.with_frontier_rows(|this| {
                let artifact = this.continuous.clone().ok_or("joint lifecycle artifact missing")?;
                let prior = this.continuous_joint.as_ref().ok_or("joint lifecycle posterior missing")?;
                let state: &Self = this;
                let law = &artifact.joint.law;
                let mode = law.catalog.get(prior.known_mode).ok_or("joint lifecycle mode missing")?;
                let changed = mode.commands.len() != prior.known_commands.len()
                    || mode.commands.iter().zip(&prior.known_commands).any(|(catalog, known)| {
                    let crate::joint::belief_qvi::JointCommandIdentity::Canonical(id) = known.identity else { return true };
                    state.commands.get(&id).is_none_or(|actual| actual.status != catalog.status)
                });
                if !changed { return Ok(None); }
                // A local event cannot manufacture coverage of the interval
                // since the latest source-aware filter watermark.
                if prior.time != artifact.model_time(state.clock_ns)? {
                    return Err("local execution needs causal filtering through its durable timestamp".into());
                }
                let mut posterior = prior.clone();
                artifact.apply_local_execution(state, &mut posterior)?;
                artifact.execution.as_ref().ok_or("joint lifecycle catalog missing")?
                    .bind_joint_execution(state, &artifact.binding.features, &mut posterior)?;
                artifact.model.validate_live_joint(law, &posterior)?;
                let information = artifact.model.known_projection(&posterior)?;
                let likelihood = artifact.local_execution_likelihood(state, prior, &posterior)?;
                Ok(Some((posterior, information, likelihood)))
            });
            match update {
                Ok(Some((posterior, information, likelihood))) => {
                    self.continuous_likelihood = likelihood;
                    self.continuous_state = Some(information);
                    self.continuous_time = Some(posterior.time);
                    self.continuous_joint = Some(posterior);
                    local_transported = true;
                }
                Ok(None) => {}
                Err(reason) => self.apply_event(&Event::ModelUnavailable {
                    reason: format!("local execution transport: {reason}"),
                    now_ns: self.clock_ns,
                })?,
            }
        }
        // The posterior watermark is a committed State boundary, not a WAL
        // record number or a nested fact's pre-transition sequence. Frame
        // sources are only complete after all of the frame has applied.
        let filtered = local_transported
            || matches!(
                event,
                Event::ObservedPrior { .. }
                    | Event::JointEvidence { .. }
                    | Event::ReactivateContinuous { .. }
                    | Event::ReplaceObservedModel { .. }
            )
            || matches!(event, Event::EvidenceApplied { joint: Some(_), .. })
            || matches!(event, Event::SafeExit { exit, .. } if exit.disposal.is_some());
        if filtered
            && self.model_fault.is_none()
            && self.model_unavailable.is_none()
            && self.continuous_state.is_some()
        {
            self.continuous_sources = Some(FilteredSources {
                core_sequence: self.sequence,
                source_sequences: self.source_sequences.clone(),
                public_sources: self.public_sources.clone(),
            });
        }
        // Attempt validated the originating certificate against the prior
        // causal boundary. Its successful deterministic lifecycle transport
        // advances that same policy prefix before the socket recheck. A venue
        // observation, timeout or dependency release cannot advance this right.
        if let Event::Attempt { command_id, .. } = event
            && local_transported
            && self.last_continuous.is_some()
            && self.check_model_available().is_ok()
            && self.commands.get(command_id).is_some_and(|intent| matches!(
                intent.command.action, Action::Post { .. } | Action::Amend { .. }
            ))
        {
            self.last_continuous_execution_signature = Some(
                crate::joint::qvi_runtime::feedback_execution_signature(self)?,
            );
            self.last_continuous_dispatch_watermark_hash = Some(
                self.feedback_fact_watermark_hash()?,
            );
        }
        Ok(())
    }
    fn apply_event(&mut self, event: &Event) -> Result<()> {
        self.apply_event_scoped(event, false)
    }
    fn apply_event_scoped(&mut self, event: &Event, joint_frame: bool) -> Result<()> {
        match event {
            Event::Initialize(_) => return Err("duplicate core initialization".into()),
            Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms,
                proof_hash,
            } => {
                if self.adapter_binding.is_none()
                    || proof_hash.len() != 64
                    || !proof_hash.bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return Err("exclusive baseline lacks adapter/ownership proof".into());
                }
                self.requests
                    .budget
                    .open_exclusive_windows(*time, *exclusive_since_ms)?;
            }
            Event::RetireRequests { time } => {
                self.requests.budget.retire_completed(*time)?;
                self.requests.budget.retire_service_windows(*time)?;
                self.services.retain(|id, _| {
                    self.requests
                        .budget
                        .reservations
                        .contains_key(&format!("service/{id}"))
                });
            }
            Event::ServiceAttempt(attempt) => {
                if attempt.id <= self.last_service_id {
                    return Err("reused service generation".into());
                }
                self.clock(attempt.now_ns)?;
                self.last_service_id = attempt.id;
                let generation = if attempt.kind == crate::service::Kind::Deadman {
                    self.apply_inner(&Event::DeadmanRequested {
                        now_ns: attempt.now_ns,
                    })?;
                    Some(self.safety.renewal_generation)
                } else {
                    None
                };
                crate::service::begin(
                    &mut self.services,
                    &mut self.requests,
                    attempt,
                    generation,
                    self.config.maximum_commands,
                )?;
            }
            Event::ServiceRenewed {
                id,
                now_ns,
                countdown_ms,
                evidence_hash,
            } => {
                let generation = self
                    .services
                    .get(id)
                    .and_then(|r| r.deadman_generation)
                    .ok_or("missing renewal attempt")?;
                self.apply_inner(&Event::DeadmanConfirmed {
                    now_ns: *now_ns,
                    generation,
                    countdown_ms: *countdown_ms,
                })?;
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    Some(evidence_hash),
                )?;
            }
            Event::VenueCancelled {
                id,
                algo,
                now_ns,
                evidence_hash,
            } => {
                if !sweeps(&self.halted) {
                    return Err("venue cancel-all outside a stop or takeover".into());
                }
                if *algo {
                    self.venue_sweep.algo_ns = Some(*now_ns);
                } else {
                    self.venue_sweep.ordinary_ns = Some(*now_ns);
                }
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    Some(evidence_hash),
                )?;
            }
            Event::AlgoOrdersObserved {
                open,
                now_ns,
                evidence_hash,
            } => {
                if evidence_hash.len() != 64 {
                    return Err("conditional order snapshot without evidence".into());
                }
                self.venue_sweep.open_algo_orders = Some(*open);
                self.venue_sweep.algo_checked_ns = Some(*now_ns);
                if *open > 0 {
                    self.halted.insert(CONDITIONAL_ORDERS_HALT.into());
                } else {
                    self.halted.remove(CONDITIONAL_ORDERS_HALT);
                }
            }
            Event::ServiceResponse { id, raw } => {
                // Retiring a request revokes its authority, not its historical
                // identity. A late response still belongs in the durable WAL;
                // ServiceResult and authority grants separately require a live
                // reservation. Future/unadmitted identifiers remain invalid.
                if *id == 0 || *id > self.last_service_id || raw.is_empty() {
                    return Err("unsolicited service response".into());
                }
            }
            Event::ServiceResult { id, evidence_hash } => {
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    evidence_hash.as_deref(),
                )?;
            }
            Event::BindAdapter { fingerprint } => {
                if fingerprint.len() != 64
                    || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
                    || self
                        .adapter_binding
                        .as_ref()
                        .is_some_and(|old| old != fingerprint)
                    || (self.adapter_binding.is_none()
                        && self.commands.values().any(|i| {
                            matches!(
                                i.status,
                                CommandStatus::Attempted
                                    | CommandStatus::Unknown
                                    | CommandStatus::Confirmed
                            )
                        }))
                {
                    return Err("adapter binding mismatch or unsafe state migration".into());
                }
                self.adapter_binding = Some(fingerprint.clone());
            }
            Event::ContractChanged { contract } => {
                contract.validate()?;
                let old = &self.config.contract;
                if old.identity.venue != contract.identity.venue
                    || old.identity.account != contract.identity.account
                    || old.identity.instrument != contract.identity.instrument
                    || old.identity.settlement_currency != contract.identity.settlement_currency
                    || contract.identity.rules_version <= old.identity.rules_version
                    || old.units().price_decimals != contract.units().price_decimals
                    || old.units().quantity_decimals != contract.units().quantity_decimals
                    || old.money_decimals != contract.money_decimals
                    || old.notional_multiplier()? != contract.notional_multiplier()?
                {
                    return Err(
                        "rule change alters accounting identity or does not advance version".into(),
                    );
                }
                let ids: Vec<_> = self
                    .commands
                    .iter()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("missing stale intent")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let target = Self::target(&intent.command)?;
                        let order = self.orders.get_mut(&target).ok_or("missing stale order")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                    }
                    self.commands
                        .get_mut(&id)
                        .ok_or("missing stale command")?
                        .status = CommandStatus::Abandoned;
                }
                Arc::make_mut(&mut self.config).contract = (**contract).clone();
                self.health = None;
                self.safety.health = None;
                self.continuous = None;
                self.joint_frame_coverage = None;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.continuous_state = None;
                self.continuous_joint = None;
                self.continuous_time = None;
                self.continuous_flow = None;
                self.continuous_batch_time = None;
                self.continuous_since_ns = None;
                self.model_unavailable = None;
                self.recovery = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
            Event::RequestPolicyChanged {
                version,
                limits,
                command_costs,
            } => {
                let fresh = crate::request_budget::ManagedRequests::new(
                    *version,
                    limits.clone(),
                    command_costs.clone(),
                    self.requests.budget.maximum_reservations,
                    self.requests.budget.maximum_windows,
                )?;
                self.requests.budget.reconfigure(*version, limits.clone())?;
                self.requests.command_costs = fresh.command_costs;
                self.health = None;
                self.safety.health = None;
            }
            Event::Reconciliation(snapshot) => {
                let report = crate::recovery::reconcile(self, snapshot)?;
                self.clock(snapshot.completed_ns)?;
                if report.issues.is_empty() {
                    self.halted.remove("reconciliation_required");
                } else {
                    self.halted.insert("reconciliation_required".into());
                }
                // Fees, cash, order or command differences keep new risk
                // locked but say nothing against the position itself.
                // An unknown or unlisted venue order could match a reduce.
                self.position_confirmed = !report.issues.iter().any(|issue| {
                    matches!(
                        issue.as_str(),
                        "position_difference"
                            | "fills_not_complete"
                            | "orders_not_complete"
                            | "missing_private_overlap"
                    ) || issue.starts_with("private_overlap:")
                        || issue.starts_with("external_order:")
                }) && snapshot.orders.iter().all(|fact| {
                    // Venue quantity still live on an own order beyond what the
                    // kernel tracks (wrong side, larger, or one it closed)
                    // could cross or self-match a reduce.
                    let live = if fact.terminal {
                        0
                    } else {
                        fact.total - fact.filled
                    };
                    live == 0
                        || self.orders.get(&fact.id).is_some_and(|o| {
                            o.order.side == fact.side && o.order.remaining_bound() >= live
                        })
                });
                self.recovery = Some(report);
                self.health = None;
                self.safety.health = None;
                self.activate_ready(snapshot.completed_ns)?;
            }
            Event::ClearTrip {
                reason,
                reconciliation_hash,
            } => {
                let report = self
                    .recovery
                    .as_ref()
                    .ok_or("clear trip requires reconciliation")?;
                if !report.issues.is_empty()
                    || report.snapshot_hash != *reconciliation_hash
                    || report.completed_ns != self.clock_ns
                    || reason == "reconciliation_required"
                {
                    return Err("trip clear lacks current complete recovery evidence".into());
                }
                self.halted.remove(reason);
                self.reduce_halts.remove(reason);
                // The count can only otherwise reset on an accepted reduce,
                // which it forbids: clearing the halt on a complete
                // reconciliation is what lets the exit reduce again.
                if reason == REDUCE_REFUSED_HALT {
                    self.reduce_refusals = 0;
                    self.reduce_retry_ns = 0;
                }
                if self.halted.is_empty() {
                    self.safety.emergency_reason = None;
                }
            }
            Event::TransportResponse {
                command_id,
                payload,
            } => {
                if payload.is_empty()
                    || self.commands.get(command_id).is_none_or(|c| {
                        c.request_serial.is_none()
                            || !matches!(
                                c.status,
                                CommandStatus::Attempted
                                    | CommandStatus::Unknown
                                    | CommandStatus::Confirmed
                                    | CommandStatus::Rejected
                            )
                    })
                {
                    return Err("transport evidence lacks an admitted attempt".into());
                }
                use sha2::{Digest, Sha256};
                let evidence_hash = format!("{:x}", Sha256::digest(payload));
                if self
                    .transport_evidence
                    .get(command_id)
                    .is_some_and(|old| old != &evidence_hash)
                {
                    return Err("conflicting transport evidence".into());
                }
                self.transport_evidence.insert(*command_id, evidence_hash);
            }
            Event::OrderQueryResponse {
                command_id,
                receive_ns,
                payload,
            } => {
                if payload.is_empty()
                    || self.commands.get(command_id).is_none_or(|intent| {
                        !matches!(
                            intent.status,
                            CommandStatus::Attempted
                                | CommandStatus::Unknown
                                | CommandStatus::Confirmed
                                | CommandStatus::Rejected
                                | CommandStatus::Reconciled
                        )
                    })
                {
                    return Err("order query evidence lacks an actual attempted command".into());
                }
                self.clock(self.clock_ns.max(*receive_ns))?;
            }
            Event::ModelFault { reason } => {
                self.model_fault = Some(reason.clone());
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.halted.insert("model_observation_unsupported".into());
                self.safety.health = None;
            }
            Event::ModelUnavailable { reason, now_ns } => {
                self.clock(*now_ns)?;
                if self.continuous.is_none() || self.continuous_state.is_none() {
                    return Err("model outage without an active posterior".into());
                }
                if self.retained_continuous.is_none() {
                    let artifact = self
                        .continuous
                        .as_ref()
                        .ok_or("model outage lacks installed artifact")?;
                    let information = self
                        .continuous_state
                        .as_ref()
                        .ok_or("model outage lacks active posterior")?;
                    let model_time = self
                        .continuous_time
                        .ok_or("model outage lacks posterior time")?;
                    let (execution_signature, execution_problem) =
                        match artifact.execution_signature(self) {
                            Ok(signature) => (Some(signature), None),
                            Err(reason) => (None, Some(reason)),
                        };
                    self.retained_continuous = Some(RetainedContinuous {
                        observation_interrupted: self
                            .public_sources
                            .values()
                            .any(|source| source.identified_gap()),
                        artifact_sha256: artifact.identity()?.0,
                        model_version: artifact.value_model_version()?,
                        information: information.clone(),
                        joint: self.continuous_joint.clone(),
                        model_time,
                        batch_time: self.continuous_batch_time,
                        active_flow: self.continuous_flow.clone(),
                        initialized_ns: self.continuous_since_ns,
                        core_sequence: self.sequence,
                        clock_ns: self.clock_ns,
                        source_sequences: self.source_sequences.clone(),
                        source_receive_ns: self.source_receive_ns.clone(),
                        public_sources: self.public_sources.clone(),
                        filtered_sources: self.continuous_sources.clone(),
                        adapter_binding: self.adapter_binding.clone(),
                        execution_signature,
                        execution_problem,
                        risk_resources: self.continuous_resources.clone(),
                        likelihood: self.continuous_likelihood.clone(),
                    });
                }
                if self
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap())
                    && let Some(retained) = &mut self.retained_continuous
                {
                    retained.observation_interrupted = true;
                }
                let unsent: Vec<_> = self
                    .commands
                    .iter()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && matches!(
                                i.command.action,
                                Action::Post { .. } | Action::Amend { .. }
                            )
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in unsent {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("missing unsent intent")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let target = Self::target(&intent.command)?;
                        let order = self.orders.get_mut(&target).ok_or("missing unsent order")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                    }
                    let item = self.commands.get_mut(&id).ok_or("missing unsent command")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason.clone());
                }
                self.activate_ready(*now_ns)?;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.protective_cancel_ttl_ns = Some(self.feedback_cancel_ttl_ns);
                self.model_outages = self
                    .model_outages
                    .checked_add(1)
                    .ok_or("model outage counter overflow")?;
                self.model_unavailable = Some(reason.clone());
            }
            Event::EvidenceApplied {
                frame,
                applied_ns,
                public_transport,
                joint,
            } => {
                if self.public_duplicate(frame)? {
                    return Ok(());
                }
                if *applied_ns < self.clock_ns
                    || frame.receive_ns > *applied_ns
                    || frame.delivered.is_some()
                {
                    return Err("invalid evidence apply clock or embedded model update".into());
                }
                // The fact handler validates per-source sequence and individual
                // book/mark/trade clocks; receipt timestamps are never rewritten.
                // This transient clock is local to the atomic apply candidate.
                if self
                    .source_receive_ns
                    .get(&frame.source)
                    .is_some_and(|old| frame.receive_ns < *old)
                {
                    return Err("backward source receive timestamp".into());
                }
                let repeated = self
                    .source_sequences
                    .get(&frame.source)
                    .is_some_and(|(s, h)| *s == frame.sequence && *h == frame.evidence_hash);
                self.clock_ns = frame.receive_ns;
                self.apply_scoped(&Event::EvidenceFrame(frame.clone()), joint.is_some())?;
                if !repeated && joint.is_none() {
                    if let Some(coverage) = &mut self.joint_frame_coverage {
                        coverage.without_joint_input = coverage.without_joint_input.saturating_add(1);
                    }
                }
                if !repeated && let Some(input) = joint {
                    let batches_before = self.continuous_likelihood.as_ref().map(|r| r.batches);
                    let unavailable = self.model_unavailable.is_some() || self.model_fault.is_some();
                    let checked = (|| -> Result<()> {
                        let identity = input
                            .observation
                            .identity()
                            .ok_or("frame cannot assert silence")?;
                        if identity.receive_ns != frame.receive_ns
                            || identity.epoch != frame.epoch
                            || identity.sequence != frame.sequence
                            || identity.evidence_sha256 != frame.evidence_hash
                            || identity.source != format!("{}/{}", frame.run_id, frame.source)
                        {
                            return Err(
                                "joint observation does not identify its canonical frame".into()
                            );
                        }
                        frame.validate_joint_public_receipt(&input.observation)?;
                        // Preserve the exact input during an outage for the
                        // causal refilter. An inactive posterior cannot consume
                        // it until the entire missing suffix is reconstructed.
                        if self.model_unavailable.is_some() || self.model_fault.is_some() {
                            return Ok(());
                        }
                        self.apply_joint_evidence(input, frame.receive_ns)
                    })();
                    if let Some(coverage) = &mut self.joint_frame_coverage {
                        if checked.is_err() {
                            coverage.rejected = coverage.rejected.saturating_add(1);
                        } else if unavailable {
                            coverage.unavailable = coverage.unavailable.saturating_add(1);
                        } else if let Some(record) = self.continuous_likelihood.as_ref()
                            .filter(|record| Some(record.batches) != batches_before)
                        {
                            if let Some(route) = record.operator_error.propagation_route {
                                let count = coverage.routes.entry(route).or_default();
                                *count = count.saturating_add(1);
                            } else {
                                coverage.completed_without_route = coverage.completed_without_route.saturating_add(1);
                            }
                        } else {
                            coverage.no_new_likelihood = coverage.no_new_likelihood.saturating_add(1);
                        }
                    }
                    if let Err(reason) = checked {
                        self.model_fault = Some(reason);
                        self.last_continuous = None;
                        self.last_continuous_execution_signature = None;
                        self.last_continuous_dispatch_watermark_hash = None;
                        self.halted.insert("model_observation_unsupported".into());
                        self.safety.health = None;
                    }
                }
                self.clock_ns = *applied_ns;
                // Replaces the per-frame HealthSystem record: a pure function
                // of this event and the committed state, so replay derives it.
                if *public_transport
                    && !repeated
                    && let Some(health) =
                        crate::health::after_public_frame(self, frame.receive_ns, *applied_ns)
                {
                    self.system_health = Some(health);
                }
            }
            Event::JointEvidence {
                observation,
                now_ns,
            } => {
                if matches!(
                    observation.observation,
                    crate::joint::belief_qvi::JointObservation::Public { .. }
                ) {
                    return Err(
                        "public trade receipt requires an authoritative evidence frame".into(),
                    );
                }
                self.clock(*now_ns)?;
                self.apply_joint_evidence(observation, *now_ns)?;
            }
            Event::EvidenceFrame(frame) => {
                frame.validate(self.config.maximum_frame_facts)?;
                if frame.identity != self.config.contract.identity {
                    return Err("input belongs to another account/product".into());
                }
                if self.public_duplicate(frame)? {
                    return Ok(());
                }
                if self
                    .source_epochs
                    .get(&frame.source)
                    .is_some_and(|epoch| *epoch > frame.epoch)
                {
                    return Err("canonical source epoch regression".into());
                }
                if let Some((sequence, hash)) = self.source_sequences.get(&frame.source) {
                    if frame.sequence == *sequence && frame.evidence_hash == *hash {
                        return Ok(());
                    }
                    if frame.sequence <= *sequence {
                        return Err("duplicate/conflicting or backward input source".into());
                    }
                } else if self.source_sequences.len() >= self.config.maximum_sources {
                    return Err("input-source capacity exceeded".into());
                }
                self.source_epochs.insert(frame.source.clone(), frame.epoch);
                self.clock(frame.receive_ns)?;
                for fact in &frame.facts {
                    use crate::input::Fact;
                    let event = match fact {
                        Fact::PublicObservation(observation) => {
                            self.public_sources
                                .entry(frame.source.clone())
                                .or_default()
                                .observe(observation, frame.receive_ns)?;
                            if self.public_sources[&frame.source].identified_gap()
                                && let Some(retained) = &mut self.retained_continuous
                            {
                                retained.observation_interrupted = true;
                            }
                            continue;
                        }
                        Fact::AuthorityObservation(value) => {
                            Event::AuthorityObservation(value.clone())
                        }
                        Fact::FundingForecast(value) => Event::FundingForecast(value.clone()),
                        Fact::ReferencePrice(price) => Event::ReferencePrice(price.clone()),
                        Fact::OfficialMark(mark) => {
                            if mark.receive_ns != frame.receive_ns {
                                return Err("official mark frame clock mismatch".into());
                            }
                            Event::OfficialMark(mark.clone())
                        }
                        Fact::PublicTrade(trade) => {
                            if trade.receive_ns != frame.receive_ns {
                                return Err("public trade frame clock mismatch".into());
                            }
                            Event::PublicTrade(trade.clone())
                        }
                        Fact::HistoricalPublicTrade(trade) => {
                            if trade.receive_ns != frame.receive_ns {
                                return Err("historical public trade frame clock mismatch".into());
                            }
                            Event::HistoricalPublicTrade(trade.clone())
                        }
                        Fact::Ticker(ticker) => {
                            if ticker.receive_ns != frame.receive_ns {
                                return Err("ticker frame clock mismatch".into());
                            }
                            Event::Ticker(ticker.clone())
                        }
                        Fact::BookSnapshot(s) => Event::BookSnapshot(s.clone()),
                        Fact::BookDelta(d) => Event::BookDelta(d.clone()),
                        Fact::BookInvalid(reason) => Event::BookInvalid {
                            reason: reason.clone(),
                        },
                        Fact::Fill { order_id, trade } => Event::Fill {
                            order_id: *order_id,
                            trade: trade.clone(),
                        },
                        Fact::Receipt(r) => Event::Receipt(r.clone()),
                        Fact::OrderTerminal {
                            order,
                            total,
                            filled,
                            status,
                            receipt,
                        } => {
                            if let Err(reason) = self.record_terminal_report(
                                TerminalReport {
                                    order: order.clone(),
                                    total: *total,
                                    filled: *filled,
                                    status: status.clone(),
                                    receipt: receipt.clone(),
                                    evidence: frame.evidence_hash.clone(),
                                },
                                joint_frame,
                            ) {
                                // Individual executions in this same batch
                                // remain authoritative even if its cumulative
                                // claim conflicts with an earlier report. The
                                // WAL retains both reports for reconciliation.
                                self.position_confirmed = false;
                                self.health = None;
                                self.safety.health = None;
                                self.halted.insert("account_refresh_required".into());
                                self.apply_inner(&Event::ModelFault {
                                    reason: format!("terminal evidence conflict: {reason}"),
                                })?;
                            }
                            continue;
                        }
                        Fact::Cash {
                            id,
                            delta,
                            residual,
                            capital,
                        } => Event::Cash {
                            id: id.clone(),
                            delta: *delta,
                            residual: *residual,
                            capital: *capital,
                        },
                        Fact::Health(h) => {
                            if h.observed_ns != frame.receive_ns {
                                return Err("health frame clock mismatch".into());
                            }
                            Event::Health(h.clone())
                        }
                        Fact::SystemHealth(h) => Event::HealthSystem {
                            health: h.clone(),
                            receive_ns: frame.receive_ns,
                        },
                        Fact::RequestCounters { time, counters } => Event::RequestCounters {
                            time: *time,
                            counters: counters.clone(),
                        },
                        Fact::Deadman {
                            generation,
                            countdown_ms,
                        } => Event::DeadmanConfirmed {
                            now_ns: frame.receive_ns,
                            generation: *generation,
                            countdown_ms: *countdown_ms,
                        },
                    };
                    self.apply_scoped(&event, joint_frame)?;
                }
                if self.continuous_state.is_some()
                    && self.model_unavailable.is_none()
                    && self
                        .public_sources
                        .values()
                        .any(|source| source.identified_gap())
                {
                    self.apply_inner(&Event::ModelUnavailable {
                        reason:
                            "identified public history gap; conditional reconstruction required"
                                .into(),
                        now_ns: frame.receive_ns,
                    })?;
                }
                self.source_receive_ns
                    .insert(frame.source.clone(), frame.receive_ns);
                self.source_sequences.insert(
                    frame.source.clone(),
                    (frame.sequence, frame.evidence_hash.clone()),
                );
            }
            Event::ReferencePrice(price) => {
                if price.price_atoms <= 0
                    || self
                        .reference_price
                        .as_ref()
                        .is_some_and(|old| price.receive_ns < old.receive_ns)
                {
                    return Err("invalid or backward reference price".into());
                }
                self.clock(price.receive_ns)?;
                self.reference_price = Some(price.clone());
            }
            Event::AuthorityUnavailable {
                endpoint,
                reason,
                now_ns,
            } => {
                if !matches!(endpoint.as_str(), "/fapi/v1/exchangeInfo" | "/fapi/v1/time")
                    || reason.is_empty()
                {
                    return Err("invalid missing official source".into());
                }
                self.clock(self.clock_ns.max(*now_ns))?;
                self.authority_sources.remove(endpoint);
                self.authority_faults
                    .insert(endpoint.clone(), reason.clone());
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
            }
            Event::AuthorityObservation(value) => {
                if !matches!(
                    value.endpoint.as_str(),
                    "/fapi/v1/exchangeInfo" | "/fapi/v1/time"
                ) || value.evidence_hash.len() != 64
                    || !value.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || value.contract_sha256
                        != crate::joint::controller::fingerprint(&self.config.contract)?
                    || value
                        .valid_until_ns
                        .is_some_and(|until| until <= value.receive_ns)
                    || value
                        .clock_offset_ms
                        .is_some_and(|(lower, upper)| lower > upper)
                    || value.rate_limits.iter().any(|(key, limit)| {
                        !(key.starts_with("x-mbx-used-weight-")
                            || key.starts_with("x-mbx-order-count-"))
                            || limit.window_ms == 0
                            || limit.capacity == 0
                    })
                    || (value.endpoint != "/fapi/v1/exchangeInfo" && !value.rate_limits.is_empty())
                {
                    return Err("invalid official response identity/validity".into());
                }
                if self
                    .authority_sources
                    .get(&value.endpoint)
                    .is_some_and(|old| {
                        value.receive_ns < old.receive_ns
                            || (value.receive_ns == old.receive_ns && value != old)
                    })
                {
                    return Err("backward or conflicting official source receipt".into());
                }
                // Independent HTTP responses can queue behind newer market
                // events. Keep their true receipt and TTL; only application
                // time is monotone across the shared Core writer.
                self.clock(self.clock_ns.max(value.receive_ns))?;
                self.authority_faults.remove(&value.endpoint);
                self.authority_sources
                    .insert(value.endpoint.clone(), value.clone());
            }
            Event::FundingForecast(value) => {
                if value.rate_scale > 18
                    || value.next_funding_ms == 0
                    || self.funding_forecast.as_ref().is_some_and(|old| {
                        value.receive_ns < old.receive_ns || value.event_ms < old.event_ms
                    })
                {
                    return Err("invalid or backward public funding forecast".into());
                }
                self.clock(value.receive_ns)?;
                self.funding_forecast = Some(value.clone());
            }
            Event::OfficialMark(mark) => {
                if mark.price_atoms <= 0
                    || self
                        .official_mark
                        .as_ref()
                        .is_some_and(|old| mark.receive_ns < old.receive_ns)
                {
                    return Err("invalid or backward official mark evidence".into());
                }
                self.clock(mark.receive_ns)?;
                self.official_mark = Some(mark.clone());
                // Not account evidence: the account health stays and is
                // judged at this mark (`marked`), and so is the safety
                // interlock's view of it, as an account health at this mark
                // would be. Without the account health it rests on, the
                // interlock's view goes.
                self.consume_loss_at(mark.price_atoms)?;
                if self.safety.health.is_some() {
                    if let Some(h) = self.health.clone() {
                        self.safety.health = Some(self.safety_health(&h)?);
                        if self.safety.check_budget(&self.config.mandate).is_err() {
                            self.halted.insert("risk_budget_exceeded".into());
                        }
                    } else {
                        self.safety.health = None;
                    }
                }
                let wealth = self
                    .ledger
                    .trading_wealth(mark.price_atoms, self.config.contract.money_decimals)?;
                let loss = self
                    .config
                    .initial_cash
                    .checked_sub(wealth)
                    .ok_or("mark loss overflow")?
                    .max(0);
                if wealth < self.config.mandate.protected_product_atoms
                    || loss > self.config.mandate.maximum_loss_product_atoms
                {
                    self.halted.insert("mark_loss_limit".into());
                }
            }
            Event::PublicTrade(trade) => {
                self.clock(trade.receive_ns)?;
                if self
                    .last_public_trade
                    .as_ref()
                    .is_some_and(|t| trade.trade_id <= t.trade_id)
                {
                    return Err("public trade identifier regression".into());
                }
                if trade.price <= 0 || trade.quantity <= 0 {
                    return Err("invalid public trade amount".into());
                }
                // Trade feed evidence only: account health is unaffected.
                self.last_public_trade = Some(trade.clone());
            }
            Event::HistoricalPublicTrade(trade) => {
                self.clock(trade.receive_ns)?;
                if trade.price <= 0 || trade.quantity <= 0 {
                    return Err("invalid historical public trade amount".into());
                }
                // Kept in the WAL for conditional reconstruction; never
                // replace the latest causally available market trade.
            }
            Event::Ticker(ticker) => {
                self.clock(ticker.receive_ns)?;
                if self
                    .last_ticker
                    .as_ref()
                    .is_some_and(|t| ticker.receive_ns <= t.receive_ns)
                {
                    return Err("ticker timestamp regression".into());
                }
                if ticker.bid <= 0 || ticker.ask <= 0 || ticker.bid >= ticker.ask {
                    return Err("crossed or invalid ticker".into());
                }
                // Top-of-book evidence only: account health is unaffected.
                self.last_ticker = Some(ticker.clone());
            }
            Event::BookSnapshot(snapshot) => {
                self.clock(snapshot.receive_ns)?;
                self.book.snapshot(snapshot)?;
                self.health = None;
                self.safety.health = None;
            }
            Event::BookDelta(delta) => {
                self.clock(delta.receive_ns)?;
                if self.book.delta(delta).is_err() {
                    self.interrupt_observation("canonical depth discontinuity")?;
                    self.health = None;
                    self.safety.health = None;
                    if let Some(h) = &mut self.system_health {
                        h.book = crate::health::FeedHealth::invalid(
                            "canonical depth discontinuity".to_string(),
                        );
                    }
                }
            }
            Event::BookInvalid { reason } => {
                if reason.is_empty() {
                    return Err("empty book invalidation".into());
                }
                self.book.invalid = Some(reason.clone());
                self.interrupt_observation(reason)?;
                self.health = None;
                self.safety.health = None;
                if let Some(h) = &mut self.system_health {
                    h.book = crate::health::FeedHealth::invalid(reason);
                }
            }
            Event::ReplaceObservedModel {
                artifact,
                previous_artifact_hash,
                previous_posterior_hash,
                source_watermarks_hash,
                evidence_hash,
                migration: BeliefMigration::HistoricalRefilter,
                expected_sequence,
                now_ns,
                refiltered,
                ..
            } => {
                if *expected_sequence != self.sequence {
                    return Err("stale model replacement evidence".into());
                }
                artifact.validate()?;
                self.check_artifact_contract(artifact)?;
                self.check_model_available()?;
                if self.commands.values().any(|intent| {
                    matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared
                    ) && matches!(
                        intent.command.action,
                        Action::Post { .. } | Action::Amend { .. }
                    )
                }) {
                    return Err("model replacement requires unresolved unsent quotes to be withdrawn or completed under their original decision".into());
                }
                if *previous_posterior_hash
                    != crate::joint::controller::fingerprint(&(
                        &self.continuous_state,
                        &self.continuous_joint,
                    ))?
                    || *source_watermarks_hash
                        != crate::joint::controller::fingerprint(&self.source_sequences)?
                    || evidence_hash.len() != 64
                    || !evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || *now_ns >= artifact.expires_ns
                {
                    return Err("model replacement has stale posterior, sources or expiry".into());
                }
                self.clock(*now_ns)?;
                // Same absolute T/g and risk contract. Live execution state
                // requires the candidate's reconstructed joint posterior.
                let current = self
                    .continuous
                    .as_ref()
                    .ok_or("no installed model to replace")?;
                if current.identity()?.0 != *previous_artifact_hash
                    || artifact.time_origin_ns != current.time_origin_ns
                    || artifact.expires_ns != current.expires_ns
                    || artifact.contract_hash != current.contract_hash
                    || artifact.contract_hash.as_ref()
                        != Some(&crate::joint::controller::fingerprint(
                            &self.config.contract,
                        )?)
                    || !artifact
                        .model
                        .identity
                        .same_market_rules(&current.model.identity)
                    || artifact.value_terminal_time()? != current.value_terminal_time()?
                    || crate::joint::controller::fingerprint(&artifact.joint.exit.as_ref())?
                        != crate::joint::controller::fingerprint(&current.joint.exit.as_ref())?
                    || artifact.model.modes.len() != current.model.modes.len()
                    || crate::joint::controller::fingerprint(
                        &artifact
                            .model
                            .modes
                            .iter()
                            .map(|m| (&m.terminal, &m.resolved_boundary))
                            .collect::<Vec<_>>(),
                    )? != crate::joint::controller::fingerprint(
                        &current
                            .model
                            .modes
                            .iter()
                            .map(|m| (&m.terminal, &m.resolved_boundary))
                            .collect::<Vec<_>>(),
                    )?
                    || crate::joint::controller::fingerprint(&artifact.model.risk_budgets)?
                        != crate::joint::controller::fingerprint(&current.model.risk_budgets)?
                    || ((self.orders.values().any(|o| !o.order.terminal)
                        || self.commands.values().any(|c| {
                            matches!(
                                c.status,
                                CommandStatus::Waiting
                                    | CommandStatus::Prepared
                                    | CommandStatus::Attempted
                                    | CommandStatus::Unknown
                            )
                        }))
                        && refiltered.joint.is_none())
                {
                    return Err(
                        "model replacement requires the installed lineage, unchanged T/g and risk contract, and reconstructed joint execution state"
                            .into(),
                    );
                }
                let received = refiltered.received.as_ref();
                let sources = &refiltered.filtered_sources;
                let joint_kernel_version = artifact.current_joint_kernel_version()?;
                if refiltered.model_time != artifact.model_time(*now_ns)?
                    || refiltered
                        .batch_time
                        .is_some_and(|t| !t.is_finite() || t < 0.0 || t > refiltered.model_time)
                    || refiltered.base_sequence > refiltered.last_sequence
                    // These are WAL record numbers, not State sequences:
                    // nested canonical facts can increment State repeatedly.
                    || refiltered.evidence_records
                        > refiltered.last_sequence - refiltered.base_sequence
                    || refiltered.likelihood.as_ref().is_some_and(|record| {
                        !record.time.is_finite()
                            || record.time < 0.0
                            || record.time > refiltered.model_time
                            || !record.log_likelihood.is_finite()
                            || !record.cumulative.is_finite()
                            || record.batches < refiltered.evidence_records
                            || record.flow_id.is_empty()
                            || record.support_projection.is_some_and(|p| p.validate().is_err())
                            || record.operator_error.validate().is_err()
                            || record
                                .operator_error
                                .kernel_version
                                .as_deref()
                                .is_some_and(|version| version != joint_kernel_version)
                    })
                    || sources.core_sequence != self.sequence
                    || sources.source_sequences != self.source_sequences
                    || sources.public_sources != self.public_sources
                {
                    return Err("refilter does not cover the latest causal state and time".into());
                }
                self.check_delivered_in_clock(received, *now_ns, artifact.time_origin_ns)?;
                artifact.check_received(self, &refiltered.information, received)?;
                if !artifact
                    .model
                    .modes
                    .get(refiltered.information.mode)
                    .is_some_and(|mode| mode.flows.iter().any(|flow| flow.id == refiltered.flow))
                    || self.continuous_resources.len() != artifact.model.risk_budgets.len()
                {
                    return Err("refilter flow or risk dimension differs".into());
                }
                let mut resources = Vec::with_capacity(self.continuous_resources.len());
                for (budget, old) in artifact
                    .model
                    .risk_budgets
                    .iter()
                    .zip(&self.continuous_resources)
                {
                    let resource = refiltered.information.coordinates[budget.axis];
                    if !resource.is_finite() || resource < budget.minimum || resource > *old {
                        return Err("model replacement replenishes delegated risk".into());
                    }
                    resources.push(resource);
                }
                // Atomic: the new model and its refiltered posterior; orders,
                // account, WAL and resources are untouched.
                match &refiltered.joint {
                    Some(posterior) => {
                        let runtime = &artifact.joint;
                        artifact
                            .model
                            .validate_live_joint(&runtime.law, posterior)?;
                        artifact.check_joint_value_support(posterior)?;
                        if posterior.time != artifact.model_time(*now_ns)?
                            || crate::joint::controller::fingerprint(
                                &artifact.model.known_projection(posterior)?,
                            )? != crate::joint::controller::fingerprint(&refiltered.information)?
                        {
                            return Err(
                                "refiltered joint posterior differs from released information"
                                    .into(),
                            );
                        }
                    }
                    None => return Err("model replacement drops the joint state".into()),
                }
                self.joint_frame_coverage = Some(JointFrameCoverage::new(artifact)?);
                self.continuous = Some(Arc::from(artifact.clone()));
                self.continuous_joint = refiltered.joint.clone();
                self.continuous_state = Some(refiltered.information.clone());
                self.continuous_time = Some(refiltered.model_time);
                self.continuous_flow = Some(refiltered.flow.clone());
                self.continuous_batch_time = refiltered.batch_time;
                self.continuous_sources = Some(sources.clone());
                self.continuous_likelihood = refiltered.likelihood.clone();
                self.continuous_resources = resources;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.retained_continuous = None;
                self.model_unavailable = None;
            }
            Event::ObservedPrior {
                initial,
                flow_id,
                received,
                model_hash,
                evidence_hash,
                now_ns,
            } => {
                self.clock(*now_ns)?;
                if self.continuous_state.is_some()
                    || self.last_continuous.is_some()
                    || self.retained_continuous.is_some()
                    || evidence_hash.len() != 64
                    || !evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(
                        "invalid/repeated observed prior or retained statistics require verified recovery"
                            .into(),
                    );
                }
                self.check_delivered(received, *now_ns)?;
                let artifact = self.continuous.as_ref().ok_or("observed model missing")?;
                if model_hash != &artifact.identity()?.1 || *now_ns >= artifact.expires_ns {
                    return Err("observed prior model identity or expiry mismatch".into());
                }
                artifact.check_received(self, initial, received)?;
                let active_flow = flow_id.clone();
                if !artifact
                    .model
                    .modes
                    .get(initial.mode)
                    .is_some_and(|mode| mode.flows.iter().any(|flow| flow.id == active_flow))
                {
                    return Err("observed prior names unsupported active flow".into());
                }
                for (budget, resource) in artifact
                    .model
                    .risk_budgets
                    .iter()
                    .zip(&self.continuous_resources)
                {
                    if initial.coordinates[budget.axis] != *resource {
                        return Err("observed prior changes delegated risk resource".into());
                    }
                }
                self.continuous_state = Some((**initial).clone());
                self.continuous_joint =
                    Some(artifact.joint_initialize(self, initial, received.time)?);
                self.continuous_time = Some(received.time);
                self.continuous_flow = Some(active_flow);
                self.continuous_sources = Some(FilteredSources {
                    core_sequence: self.sequence,
                    source_sequences: self.source_sequences.clone(),
                    public_sources: self.public_sources.clone(),
                });
                self.continuous_batch_time = Some(received.time);
                self.continuous_since_ns = Some(*now_ns);
                self.continuous_likelihood = None;
                self.model_fault = None;
                self.model_unavailable = None;
                self.halted.remove("model_observation_unsupported");
            }
            Event::InstallContinuous {
                artifact,
                risk_resources,
            } => {
                artifact.validate()?;
                self.check_artifact_contract(artifact)?;
                if !artifact
                    .model
                    .identity
                    .same_market_rules(&self.config.contract.identity)
                    || self.continuous.is_some()
                    || self.orders.values().any(|o| !o.order.terminal)
                {
                    return Err("continuous artifact changes active session or account".into());
                }
                if risk_resources.len() != artifact.model.risk_budgets.len()
                    || risk_resources
                        .iter()
                        .zip(&artifact.model.risk_budgets)
                        .any(|(r, b)| !r.is_finite() || *r < b.minimum || *r > b.maximum)
                {
                    return Err("continuous path-risk resource dimension/domain mismatch".into());
                }
                if let Some(ceiling) = &self.retired_resources
                    && (ceiling.len() != risk_resources.len()
                        || risk_resources.iter().zip(ceiling).any(|(r, c)| r > c))
                {
                    return Err("model installation replenishes delegated risk".into());
                }
                self.model_epoch = self
                    .model_epoch
                    .checked_add(1)
                    .ok_or("model epoch overflow")?;
                self.epoch_trade_origin = self.ledger.trade_count() as u64;
                self.continuous_resources = risk_resources.clone();
                self.joint_frame_coverage = Some(JointFrameCoverage::new(artifact)?);
                self.continuous = Some(Arc::from(artifact.clone()));
                self.continuous_state = None;
                self.continuous_joint = None;
                self.continuous_time = None;
                self.continuous_flow = None;
                self.continuous_batch_time = None;
                self.continuous_since_ns = None;
                self.model_unavailable = None;
            }
            Event::PublicHistoryOrigin { now_ns } => {
                self.clock(*now_ns)?;
                if self.continuous.is_some() {
                    return Err(
                        "an installed model epoch is retired, not rebased under its posterior"
                            .into(),
                    );
                }
                for source in self.public_sources.values_mut() {
                    source.rebase_origin();
                }
            }
            Event::RetireContinuous { reason, now_ns } => {
                self.clock(*now_ns)?;
                if reason.is_empty() || self.continuous.is_none() {
                    return Err("no installed model epoch to retire, or no reason".into());
                }
                if self.continuous_state.is_some() {
                    return Err(
                        "an active posterior is replaced by a refiltered model, not retired"
                            .into(),
                    );
                }
                if self.orders.values().any(|o| !o.order.terminal)
                    || self.commands.values().any(|c| {
                        matches!(
                            c.status,
                            CommandStatus::Waiting
                                | CommandStatus::Prepared
                                | CommandStatus::Attempted
                                | CommandStatus::Unknown
                        )
                    })
                {
                    return Err(
                        "model epoch retirement requires every order and command resolved".into(),
                    );
                }
                self.retired_resources = Some(self.continuous_resources.clone());
                // The frozen posterior is evidence about the hypotheses even
                // though it can no longer be propagated: its marginal over
                // them outlives the epoch. With no newly formed joint posterior,
                // the previous execution marginal remains the latest evidence.
                if let (Some(artifact), Some(retained)) =
                    (&self.continuous, &self.retained_continuous)
                    && let Some(joint) = &retained.joint
                {
                    let probabilities = hypothesis_marginal(
                        joint,
                        artifact.model.hypotheses.len(),
                    )?;
                    self.execution_posterior = Some(ExecutionPosterior {
                        artifact_sha256: retained.artifact_sha256.clone(),
                        execution_coordinates: artifact.model.hypotheses.iter()
                            .map(|h| h.execution_coordinate_sha256.clone())
                            .collect::<Option<Vec<_>>>().unwrap_or_default(),
                        hypotheses: artifact
                            .model
                            .hypotheses
                            .iter()
                            .map(|h| h.id.clone())
                            .collect(),
                        probabilities,
                        own_fills: (self.ledger.trade_count() as u64)
                            .saturating_sub(self.epoch_trade_origin),
                        core_sequence: retained.core_sequence,
                    });
                }
                self.continuous = None;
                self.continuous_joint = None;
                self.continuous_time = None;
                self.continuous_flow = None;
                self.continuous_batch_time = None;
                self.continuous_since_ns = None;
                self.continuous_sources = None;
                self.continuous_likelihood = None;
                self.continuous_resources = Vec::new();
                self.retained_continuous = None;
                self.joint_frame_coverage = None;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.model_fault = None;
                self.model_unavailable = Some(format!("model epoch retired: {reason}"));
                for source in self.public_sources.values_mut() {
                    source.rebase_origin();
                }
            }
            Event::ReactivateContinuous {
                artifact_sha256,
                information,
                joint,
                model_time,
                batch_time,
                filtered_sources,
                risk_resources,
                likelihood,
                active_flow,
                execution_signature,
                now_ns,
            } => {
                self.clock(*now_ns)?;
                let retained = self
                    .retained_continuous
                    .as_ref()
                    .ok_or("statistical reactivation lacks retained evidence")?;
                let artifact = self
                    .continuous
                    .as_ref()
                    .ok_or("statistical reactivation lacks installed artifact")?;
                let joint_kernel_version = artifact.current_joint_kernel_version()?;
                if let Some(previous) = retained.likelihood.as_ref() {
                    if previous
                        .operator_error
                        .kernel_version
                        .as_deref()
                        .is_some_and(|version| version != joint_kernel_version)
                    {
                        return Err("statistical reactivation changes joint kernel identity".into());
                    }
                    let current = likelihood
                        .as_ref()
                        .ok_or("statistical reactivation drops joint likelihood state")?;
                    if current
                        .operator_error
                        .kernel_version
                        .as_deref()
                        .is_some_and(|version| version != joint_kernel_version)
                    {
                        return Err("statistical reactivation changes joint kernel identity".into());
                    }
                    if !current.operator_error.preserves(&previous.operator_error) {
                        return Err(
                            "statistical reactivation weakens joint operator error state".into(),
                        );
                    }
                    if previous.support_projection.is_some() && current.support_projection.is_none()
                    {
                        return Err(
                            "statistical reactivation drops escaped posterior support".into()
                        );
                    }
                }
                if let Some(current) = likelihood.as_ref() {
                    current.operator_error.validate()?;
                    if let Some(projection) = current.support_projection {
                        projection.validate()?;
                    }
                }
                if retained.observation_interrupted {
                    return Err("statistical reactivation lacks complete history across an observation interruption".into());
                }
                if self.model_unavailable.is_none()
                    || self.model_fault.is_some()
                    || artifact_sha256 != &retained.artifact_sha256
                    || artifact_sha256 != &artifact.identity()?.0
                    || retained.model_version != artifact.value_model_version()?
                    || retained.adapter_binding != self.adapter_binding
                    || *now_ns >= artifact.expires_ns
                {
                    return Err("statistical reactivation changes model/session identity".into());
                }
                if self
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap())
                    || filtered_sources.core_sequence != self.sequence
                    || filtered_sources.source_sequences != self.source_sequences
                    || filtered_sources.public_sources != self.public_sources
                {
                    return Err(
                        "statistical reactivation does not cover current causal facts".into(),
                    );
                }
                if *model_time != artifact.model_time(*now_ns)?
                    || batch_time.is_some_and(|time| time > *model_time)
                    || risk_resources.len() != artifact.model.risk_budgets.len()
                    || risk_resources.len() != retained.risk_resources.len()
                {
                    return Err("statistical reactivation clock/resource mismatch".into());
                }
                if !artifact
                    .model
                    .modes
                    .get(information.mode)
                    .is_some_and(|mode| mode.flows.iter().any(|flow| flow.id == *active_flow))
                {
                    return Err("statistical reactivation names unsupported active flow".into());
                }
                for ((resource, old), budget) in risk_resources
                    .iter()
                    .zip(&retained.risk_resources)
                    .zip(&artifact.model.risk_budgets)
                {
                    if !resource.is_finite()
                        || *resource < budget.minimum
                        || *resource > *old
                        || information.coordinates[budget.axis] != *resource
                    {
                        return Err("statistical reactivation replenishes or misstates risk".into());
                    }
                }
                if artifact.execution_signature(self)? != *execution_signature {
                    return Err("statistical reactivation execution state mismatch".into());
                }
                let exposed = self.ledger.position != 0
                    || self.orders.values().any(|order| !order.order.terminal)
                    || self.commands.values().any(|intent| {
                        matches!(
                            intent.status,
                            CommandStatus::Attempted | CommandStatus::Unknown
                        )
                    });
                if exposed
                    && (!self.position_confirmed
                        || self
                            .recovery
                            .as_ref()
                            .is_none_or(|report| !report.issues.is_empty()))
                {
                    return Err("statistical reactivation precedes execution reconciliation".into());
                }
                match joint {
                    Some(posterior) => {
                        let runtime = &artifact.joint;
                        artifact
                            .model
                            .validate_live_joint(&runtime.law, posterior)?;
                        artifact.check_joint_value_support(posterior)?;
                        if posterior.time != artifact.model_time(*now_ns)?
                            || crate::joint::controller::fingerprint(
                                &artifact.model.known_projection(posterior)?,
                            )? != crate::joint::controller::fingerprint(information.as_ref())?
                        {
                            return Err(
                                "reactivated joint posterior and known projection differ".into()
                            );
                        }
                    }
                    None => return Err("reactivation loses the joint posterior".into()),
                }
                self.continuous_joint = joint.as_deref().cloned();
                self.continuous_state = Some((**information).clone());
                self.continuous_time = Some(*model_time);
                self.continuous_flow = Some(active_flow.clone());
                self.continuous_batch_time = *batch_time;
                self.continuous_sources = Some((**filtered_sources).clone());
                self.continuous_resources = risk_resources.clone();
                self.continuous_likelihood = likelihood.clone();
                self.continuous_since_ns = retained.initialized_ns;
                self.retained_continuous = None;
                self.model_unavailable = None;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
            }
            Event::ContinuousDecision {
                proposal,
                delivered,
            } => {
                if proposal.replay_version != crate::joint::qvi_runtime::PROPOSAL_REPLAY_VERSION {
                    return Err("unsupported continuous proposal replay version".into());
                }
                if !proposal.readiness.admits_send() {
                    return Err("diagnostic or refused proposal cannot prepare a live plan".into());
                }
                if proposal.engine_sequence != self.sequence {
                    return Err("parallel controller or stale continuous proposal".into());
                }
                let state_snapshot = self.clone();
                let artifact = self
                    .continuous
                    .as_mut()
                    .ok_or("continuous value artifact missing")?;
                let expected = artifact.propose(&state_snapshot, delivered, proposal.now_ns)?;
                if crate::joint::controller::fingerprint(&expected)?
                    != crate::joint::controller::fingerprint(proposal.as_ref())?
                {
                    return Err("continuous plan/value certificate mismatch".into());
                }
                if self
                    .last_continuous
                    .as_ref()
                    .is_some_and(|last| proposal.now_ns <= last.now_ns)
                {
                    return Err("continuous decision did not advance physical time".into());
                }
                let review_deadline = artifact.model_deadline_ns(proposal.decision.next_review)?;
                self.check_delivered(delivered, proposal.now_ns)?;
                // An identification order is funded by the experiment budget
                // at its worst-case exit cost before it can be prepared.
                if proposal.readiness.identification {
                    let reserve = state_snapshot
                        .continuous
                        .as_ref()
                        .ok_or("continuous value artifact missing")?
                        .identification_order(&state_snapshot, &proposal.plan, proposal.now_ns)?
                        .ok_or("identification order outside its authorization")?;
                    let command = proposal.plan.commands.first().ok_or("identification order without a command")?;
                    let id = format!("identification:{}", command.id);
                    let mark = self.official_mark.as_ref().ok_or("identification without the official mark")?.price_atoms;
                    let wealth = self.ledger.trading_wealth(mark, self.config.contract.money_decimals)?;
                    self.safety.reserve(&id, crate::safety::Reservation { loss: reserve, experiment: reserve, margin: 0 })?;
                    self.safety.check_budget(&self.config.mandate)?;
                    self.safety.identification_cycles.insert(id, (command.id, wealth));
                }
                self.prepare(&proposal.plan, proposal.now_ns, proposal.expires_ns)?;
                for command in &proposal.plan.commands {
                    if matches!(command.action, Action::Post { .. } | Action::Amend { .. }) {
                        let intent = self.commands.get_mut(&command.id).ok_or("missing decided intent")?;
                        // Unsent Maker work expires at review; an attempted or
                        // unknown venue write still requires reconciliation.
                        intent.expires_ns = intent.expires_ns.min(review_deadline);
                        intent.decision_certificate = Some(proposal.readiness.clone());
                    }
                }
                self.apply_joint_choice(&proposal.decision.choice, Some(delivered))?;
                let artifact = self
                    .continuous
                    .clone()
                    .ok_or("continuous artifact missing")?;
                let mut next = proposal.decision.state.clone();
                if let Some(posterior) = &self.continuous_joint {
                    next = artifact.model.known_projection(posterior)?;
                }
                self.continuous_resources = artifact
                    .model
                    .risk_budgets
                    .iter()
                    .map(|b| next.coordinates[b.axis])
                    .collect();
                self.continuous_state = Some(next);
                self.continuous_time = Some(delivered.time);
                self.continuous_flow = Some(match &proposal.decision.choice {
                    crate::joint::qvi::Choice::Wait(id) => {
                        crate::joint::qvi_runtime::physical_action_id(id)?.to_owned()
                    },
                    crate::joint::qvi::Choice::Intervene(_) => artifact.baseline_action.clone(),
                    crate::joint::qvi::Choice::Boundary | crate::joint::qvi::Choice::Terminal => {
                        return Err("resolved decision cannot leave an active flow".into());
                    }
                });
                self.last_continuous_execution_signature = Some(
                    crate::joint::qvi_runtime::feedback_execution_signature(self)?,
                );
                self.last_continuous_dispatch_watermark_hash = Some(
                    self.feedback_fact_watermark_hash()?,
                );
                self.last_continuous = Some((**proposal).clone());
                self.last_action_assessment = Some((**proposal).clone());
                self.protective_cancel_ttl_ns = proposal.decision.error_report.root_comparison.as_ref()
                    .filter(|pair| pair.protection_due)
                    .map(|_| self.feedback_cancel_ttl_ns);
            }
            Event::ContinuousAssessment {
                proposal,
                delivered,
            } => {
                if proposal.replay_version != crate::joint::qvi_runtime::PROPOSAL_REPLAY_VERSION {
                    return Err("unsupported continuous proposal replay version".into());
                }
                if proposal.engine_sequence != self.sequence {
                    return Err("parallel controller or stale readiness assessment".into());
                }
                let state_snapshot = self.clone();
                let artifact = self
                    .continuous
                    .as_mut()
                    .ok_or("continuous value artifact missing")?;
                let expected = artifact.assess(&state_snapshot, delivered, proposal.now_ns)?;
                if crate::joint::controller::fingerprint(&expected)?
                    != crate::joint::controller::fingerprint(proposal.as_ref())?
                {
                    return Err("continuous readiness certificate mismatch".into());
                }
                if proposal.readiness.admits_send() {
                    return Err("authorized proposal cannot be recorded as a refusal".into());
                }
                self.check_delivered(delivered, proposal.now_ns)?;
                self.last_action_assessment = Some((**proposal).clone());
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.protective_cancel_ttl_ns = Some(self.feedback_cancel_ttl_ns);
            }
            Event::ExtendContinuous { frontier } => {
                self.extend_continuous(frontier)?;
            }
            Event::EvictContinuous { states } => {
                let artifact = self
                    .continuous
                    .clone()
                    .ok_or("row eviction without an installed artifact")?;
                if let Some(posterior) = &self.continuous_joint {
                    let law = &artifact.joint.law;
                    for branch in &posterior.branches {
                        for pending in &branch.pending {
                            if states.contains(&law.resolve_event(&pending.event)?.0) {
                                return Err("row eviction names the source of a pending notification".into());
                            }
                        }
                    }
                    if std::iter::once(posterior.known_mode)
                        .chain(posterior.branches.iter().map(|b| b.state.mode))
                        .any(|mode| states.contains(&mode))
                    {
                        return Err("row eviction names a state the posterior occupies".into());
                    }
                }
                self.continuous = Some(Arc::new(artifact.evict_rows(states)?));
            }
            Event::ContinuousComputeDeadline { delivered, now_ns } => {
                self.check_delivered(delivered, *now_ns)?;
                self.clock(*now_ns)?;
                self.last_action_assessment = None;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.protective_cancel_ttl_ns = Some(self.feedback_cancel_ttl_ns);
            }
            Event::FeedbackProtectionConfigured { cancel_ttl_ns, now_ns } => {
                if *cancel_ttl_ns == 0 {
                    return Err("zero feedback cancel lifetime".into());
                }
                now_ns.checked_add(*cancel_ttl_ns).ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                if self.feedback_cancel_ttl_ns != *cancel_ttl_ns {
                    if self.last_continuous.is_some() || self.protective_cancel_ttl_ns.is_some() {
                        self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
                    }
                    self.last_continuous = None;
                    self.last_continuous_execution_signature = None;
                    self.last_continuous_dispatch_watermark_hash = None;
                    self.last_action_assessment = None;
                    self.feedback_cancel_ttl_ns = *cancel_ttl_ns;
                }
            }
            Event::ProtectiveCancelRequested {
                cancel_ttl_ns,
                now_ns,
            } => {
                if *cancel_ttl_ns != self.feedback_cancel_ttl_ns {
                    return Err("protective cancel lifetime differs from feedback policy".into());
                }
                now_ns
                    .checked_add(*cancel_ttl_ns)
                    .ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
            }
            Event::DeadmanRequested { now_ns } => {
                self.clock(*now_ns)?;
                self.healthy(*now_ns)?;
                self.safety.tick(*now_ns / 1_000_000)?;
                self.safety
                    .request_renewal(self.config.contract.identity.rules_version)?;
            }
            Event::DeadmanConfirmed {
                now_ns,
                generation,
                countdown_ms,
            } => {
                self.clock(*now_ns)?;
                self.safety.tick(*now_ns / 1_000_000)?;
                self.safety.confirm_renewal(*generation, *countdown_ms)?;
            }
            Event::ChargeExperiment { id, loss } => {
                self.safety.charge_experiment(id, *loss)?;
                self.safety.check_budget(&self.config.mandate)?;
            }
            Event::Health(h) => {
                self.clock(h.observed_ns)?;
                if h.valid_until_ns <= h.observed_ns
                    || h.mark_price <= 0
                    || h.equity < 0
                    || h.free_margin < 0
                    || h.reconciled_position != self.ledger.position
                    || self.ledger.missing_fees() != 0
                    || self
                        .health
                        .as_ref()
                        .is_some_and(|old| h.facts_version <= old.facts_version)
                    || self.commands.values().any(|i| {
                        matches!(i.status, CommandStatus::Attempted | CommandStatus::Unknown)
                    })
                {
                    return Err("incomplete or stale reconciliation evidence".into());
                }
                if self.book.invalid.is_some()
                    || h.book_epoch != self.book.epoch
                    || h.book_sequence != self.book.sequence
                {
                    return Err("health evidence disagrees with canonical book".into());
                }
                if h.public_valid_until_ns <= h.observed_ns
                    || h.private_valid_until_ns <= h.observed_ns
                    || h.strategy_valid_until_ns <= h.observed_ns
                    || h.transport_valid_until_ns <= h.observed_ns
                    || h.book_epoch == 0
                    || h.book_sequence == 0
                {
                    return Err("invalid public/private/strategy health evidence".into());
                }
                self.safety.tick(h.observed_ns / 1_000_000)?;
                self.consume_loss_at(h.mark_price)?;
                // No official mark can be newer than this health (the clock
                // is monotonic), so this is the health at its own mark.
                self.health = Some(h.clone());
                self.safety.health = Some(self.safety_health(h)?);
                // Account facts are evidence. An exhausted loss or margin
                // budget latches a reduce-tier halt; rejecting the facts
                // would stop the service with the position still open.
                if self.safety.check_budget(&self.config.mandate).is_err() {
                    self.halted.insert("risk_budget_exceeded".into());
                }
                if self.official_mark.is_none() {
                    self.official_mark = Some(crate::facts::OfficialMark {
                        price_atoms: h.mark_price,
                        receive_ns: h.observed_ns,
                    });
                }
                self.health = Some(h.clone());
                if self.recovery.as_ref().is_none_or(|r| !r.issues.is_empty()) {
                    return Err("health cannot bypass complete account reconciliation".into());
                }
                self.activate_ready(h.observed_ns)?;
            }
            Event::HealthSystem { health, receive_ns } => {
                self.clock(*receive_ns)?;
                self.system_health = Some(health.clone());
            }
            Event::Prepare {
                plan,
                now_ns,
                expires_ns,
            } => {
                // External/manual plans cannot inject a parallel strategy.
                if plan
                    .commands
                    .iter()
                    .any(|c| !matches!(c.action, Action::Cancel { .. } | Action::Reduce { .. }))
                {
                    return Err("risk-increasing plans require the unified controller".into());
                }
                self.prepare(plan, *now_ns, *expires_ns)?;
            }
            Event::SafeExit {
                exit,
                plan,
                now_ns,
                expires_ns,
            } => {
                if plan.commands.is_empty() && exit.disposal.is_none() {
                    return Err("empty safe-exit plan lacks a bound g flow".into());
                }
                let first = match plan.commands.first() {
                    Some(command) => command.id,
                    None => self.commands.keys().next_back().copied().unwrap_or(0)
                        .checked_add(1).ok_or("command id overflow")?,
                };
                let expected_exit = if exit.disposal.is_some() {
                    self.exit_plan(*now_ns, first)?
                } else {
                    self.protective_exit_plan(*now_ns, first)?
                };
                let (expected, derived) = expected_exit.ok_or("no emergency is latched")?;
                if expected != *exit
                    || crate::joint::controller::fingerprint(&derived)?
                        != crate::joint::controller::fingerprint(plan)?
                {
                    return Err("safe-exit plan differs from the kernel derivation".into());
                }
                let deadline = exit.disposal.as_ref().map_or(*expires_ns, |binding| {
                    (*expires_ns).min(binding.deadline_ns)
                });
                if exit.disposal.is_none() {
                    self.interrupt_observation(
                        "protective exit has no verified joint intervention",
                    )?;
                }
                if plan.commands.is_empty() {
                    self.clock(*now_ns)?;
                    if deadline <= *now_ns {
                        return Err("expired disposal flow selection".into());
                    }
                } else {
                    self.prepare(plan, *now_ns, deadline)?;
                }
                if let Some(binding) = &exit.disposal {
                    let choice = if plan.commands.is_empty() {
                        crate::joint::qvi::Choice::Wait(binding.action_id.clone())
                    } else {
                        crate::joint::qvi::Choice::Intervene(binding.action_id.clone())
                    };
                    match self.apply_joint_choice(&choice, None) {
                        Ok(()) => {
                            let artifact = self.continuous.as_ref().ok_or("disposal artifact missing")?;
                            let posterior = self.continuous_joint.as_ref().ok_or("disposal posterior missing")?;
                            let information = artifact.model.known_projection(posterior)?;
                            self.continuous_resources = artifact.model.risk_budgets.iter()
                                .map(|budget| information.coordinates[budget.axis]).collect();
                            self.continuous_state = Some(information);
                            self.continuous_flow = Some(binding.continuation_flow.clone());
                            self.last_continuous = None;
                            self.last_continuous_execution_signature = None;
                            self.last_continuous_dispatch_watermark_hash = None;
                        }
                        Err(reason) => {
                            // Core already validated and prepared the authorized
                            // protection. A missing model transport revokes model
                            // qualification while the protective commands proceed.
                            self.interrupt_observation(&format!(
                                "protective disposal posterior transport: {reason}"
                            ))?;
                        }
                    }
                }
            }
            Event::RequestCounters { time, counters } => {
                self.requests.budget.reconcile(*time, counters)?
            }
            Event::RequestObserved { time, used } => self.requests.budget.observe(*time, used)?,
            Event::ProtectRequests { costs } => self.requests.budget.protect(costs.clone())?,
            Event::RequestCooldown { until_server_ms } => {
                self.requests.budget.cooldown(*until_server_ms)
            }
            Event::RequestThrottled {
                upper_server_ms,
                retry_after_ms,
                ban,
            } => {
                self.requests
                    .budget
                    .throttled(*upper_server_ms, *retry_after_ms, *ban)?;
            }
            Event::RequestThrottleSettled { lower_server_ms } => {
                self.requests.budget.throttle_settled(*lower_server_ms)?
            }
            Event::ClearRequestCooldown {
                blocked_until_ms,
                note,
            } => {
                check_operator_note(note, "cooldown clear")?;
                self.requests.budget.clear_cooldown(*blocked_until_ms)?
            }
            Event::ClearOperatorHalt { reason, note } => {
                check_operator_note(note, "halt clear")?;
                if !OPERATOR_CLEARED_HALTS.contains(&reason.as_str()) {
                    return Err(format!(
                        "halt {reason} is not released by an operator (only {}); nothing was \
                         cleared",
                        OPERATOR_CLEARED_HALTS.join(", ")
                    ));
                }
                if !self.halted.contains(reason) {
                    return Err(format!("halt {reason} is not latched; nothing was cleared"));
                }
                self.halted.remove(reason);
                self.reduce_halts.remove(reason);
                // The operator checked the venue, not this kernel's account:
                // a complete reconciliation must follow before new risk.
                self.halted.insert("reconciliation_required".into());
                self.health = None;
                self.safety.health = None;
                self.position_confirmed = false;
            }
            Event::ExpireUnsent { now_ns } => {
                self.clock(*now_ns)?;
                let expired: Vec<_> = self
                    .commands
                    .iter()
                    .filter(|(_, c)| {
                        matches!(c.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && *now_ns >= c.expires_ns
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in expired {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("expired intent missing")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let order_id = Self::target(&intent.command)?;
                        let order = self
                            .orders
                            .get_mut(&order_id)
                            .ok_or("expired order missing")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                    }
                    self.commands
                        .get_mut(&id)
                        .ok_or("expired command missing")?
                        .status = CommandStatus::Abandoned;
                }
                self.activate_ready(*now_ns)?;
            }
            Event::WithdrawUnsent { command_id, now_ns } => {
                self.clock(*now_ns)?;
                let intent = self
                    .commands
                    .get(command_id)
                    .ok_or("unknown withdrawn command")?
                    .clone();
                if !matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared)
                    || !matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                {
                    return Err("only an unsent Maker command can be withdrawn".into());
                }
                let Err(reason) = self.unsent_maker_eligibility(&intent, *now_ns) else {
                    return Err("quote still passes its admission gates; not withdrawn".into());
                };
                if intent.status == CommandStatus::Prepared {
                    let order_id = Self::target(&intent.command)?;
                    let order = self.orders.get_mut(&order_id).ok_or("withdrawn order missing")?;
                    order.order.reject_command()?;
                    if let Some(price) = intent.previous_price {
                        order.price = price;
                    }
                }
                let item = self
                    .commands
                    .get_mut(command_id)
                    .ok_or("withdrawn command missing")?;
                item.status = CommandStatus::Abandoned;
                item.resolved_evidence = Some(reason);
                self.activate_ready(*now_ns)?;
            }
            Event::CompleteSession => {
                if self.ledger.position != 0
                    || self.orders.values().any(|o| !o.order.terminal)
                    || self.commands.values().any(|i| {
                        !matches!(
                            i.status,
                            CommandStatus::Confirmed
                                | CommandStatus::Rejected
                                | CommandStatus::Abandoned
                        )
                    })
                {
                    return Err("session has unresolved inventory or commands".into());
                }
                self.healthy(self.clock_ns)?;
                self.continuous = None;
                self.joint_frame_coverage = None;
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
            }
            Event::Attempt {
                command_id,
                now_ns,
                accounting_time,
            } => {
                self.clock(*now_ns)?;
                let intent = self
                    .commands
                    .get(command_id)
                    .ok_or("unknown command")?
                    .clone();
                if intent.status != CommandStatus::Prepared
                    || *now_ns >= intent.expires_ns
                    || intent.rule_version != self.config.contract.identity.rules_version
                {
                    return Err("stale or already attempted intent".into());
                }
                match &intent.command.action {
                    Action::Cancel { .. } => {}
                    Action::Reduce { side, lots, .. } => {
                        let quantity = lots
                            .checked_mul(self.config.contract.units().lot)
                            .ok_or("reduce quantity overflow")?;
                        self.check_reduce(*command_id, *side, quantity)?;
                    }
                    action => {
                        self.check_intent_model(&intent, *now_ns)?;
                        self.check_risk(*now_ns)?;
                        // Admission checked the fee and the price band at
                        // the book and mark of its time; the send needs
                        // them at the book and mark of now.
                        self.quote_gate(action, *now_ns)?;
                    }
                }
                self.safety.tick(*now_ns / 1_000_000)?;
                if matches!(
                    intent.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                ) && (!self
                    .safety
                    .healthy(self.config.contract.identity.rules_version)
                    || !self.safety.armed())
                {
                    return Err("independent health/deadman gate is not armed".into());
                }
                // Cancels and reduce-only orders only lower risk: they need
                // neither a health permit nor remaining loss/margin budget.
                if matches!(
                    intent.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                ) {
                    self.safety.check_budget(&self.config.mandate)?;
                }
                let (kind, purpose) = match &intent.command.action {
                    Action::Post { .. } => ("place", crate::request_budget::Purpose::IncreaseRisk),
                    Action::Amend { .. } => ("amend", crate::request_budget::Purpose::IncreaseRisk),
                    Action::Cancel { .. } => ("cancel", crate::request_budget::Purpose::Safety),
                    Action::Reduce { .. } => ("reduce", crate::request_budget::Purpose::Safety),
                };
                let costs = self
                    .requests
                    .command_costs
                    .get(kind)
                    .ok_or("request costs absent")?
                    .clone();
                let request_id = format!("core/{command_id}");
                let version = self.requests.budget.version;
                let serial = self.requests.budget.reserve(
                    &request_id,
                    version,
                    costs,
                    *accounting_time,
                    purpose,
                )?;
                self.requests.budget.begin_attempt(
                    &request_id,
                    version,
                    serial,
                    *accounting_time,
                )?;
                let command = self.commands.get_mut(command_id).ok_or("missing command")?;
                command.status = CommandStatus::Attempted;
                command.attempted_ns = Some(*now_ns);
                command.request_serial = Some(serial);
            }
            Event::Timeout { command_id } => {
                let intent = self.commands.get_mut(command_id).ok_or("unknown command")?;
                if !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) {
                    return Err("timeout without send attempt".into());
                }
                intent.status = CommandStatus::Unknown;
                self.requests.budget.mark_unknown(
                    &format!("core/{command_id}"),
                    intent.request_serial.ok_or("missing request serial")?,
                )?;
                let id = Self::target(&intent.command)?;
                self.orders
                    .get_mut(&id)
                    .ok_or("missing order")?
                    .order
                    .timeout();
                self.health = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
            Event::Receipt(receipt) => {
                let intent = self
                    .commands
                    .get(&receipt.command_id)
                    .ok_or("unknown receipt command")?
                    .clone();
                if intent.receipt.as_ref() == Some(receipt) {
                    return Ok(());
                }
                if !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) || receipt.evidence.trim().is_empty()
                {
                    return Err("receipt lacks attempt or authoritative evidence".into());
                }
                let id = Self::target(&intent.command)?;
                let order = self.orders.get_mut(&id).ok_or("receipt order absent")?;
                if receipt.outcome == ReceiptOutcome::Accepted {
                    let expected_total = match &intent.command.action {
                        Action::Post { lots, .. } | Action::Reduce { lots, .. } => lots
                            .checked_mul(self.config.contract.units().lot)
                            .ok_or("receipt quantity overflow")?,
                        Action::Amend { total_lots, .. } => total_lots
                            .checked_mul(self.config.contract.units().lot)
                            .ok_or("receipt quantity overflow")?,
                        Action::Cancel { .. } => order.order.total,
                    };
                    if receipt.total != expected_total {
                        return Err("receipt changes durable order quantity".into());
                    }
                    if matches!(intent.command.action, Action::Cancel { .. }) && !receipt.terminal {
                        return Err("cancel receipt is not terminal".into());
                    }
                    order
                        .order
                        .reconcile(receipt.total, receipt.filled, receipt.terminal)?;
                    if let Action::Amend {
                        new_generation,
                        price,
                        ..
                    } = intent.command.action
                    {
                        order.generation = new_generation;
                        order.price = price
                            .checked_mul(self.config.contract.units().tick)
                            .ok_or("price overflow")?;
                    }
                } else if receipt.outcome == ReceiptOutcome::AmendCancelled {
                    let Action::Amend { key, .. } = &intent.command.action else {
                        return Err("amendment cancellation applied to another command kind".into());
                    };
                    if !receipt.terminal
                        || key.generation != order.generation
                        || receipt.total != order.order.total
                        || !matches!(
                            order.order.pending,
                            Pending::Amend { .. } | Pending::UnknownAmend { .. }
                        )
                    {
                        return Err(
                            "amendment cancellation changes the original order identity".into()
                        );
                    }
                    // This confirms the command's cancellation effect, without
                    // installing its requested price, total or new generation.
                    // reconcile requires every individual execution to be booked.
                    order.order.reconcile(receipt.total, receipt.filled, true)?;
                    order.price = intent
                        .previous_price
                        .ok_or("amendment cancellation lacks original price")?;
                } else {
                    let terminal_rejection_matches = match intent.command.action {
                        Action::Amend { .. } => {
                            receipt.total == order.order.total
                                && receipt.filled == order.order.filled
                        }
                        Action::Post { lots, .. } | Action::Reduce { lots, .. } => {
                            lots.checked_mul(self.config.contract.units().lot)
                                == Some(receipt.total)
                                && receipt.total == order.order.total
                                && receipt.filled == 0
                                && order.order.filled == 0
                        }
                        Action::Cancel { .. } => false,
                    };
                    if receipt.terminal && !terminal_rejection_matches {
                        return Err(
                            "rejected terminal receipt does not match the prior order".into()
                        );
                    }
                    order.order.reject_command()?;
                    if let Some(price) = intent.previous_price {
                        order.price = price;
                    }
                    if receipt.terminal {
                        order.order.reconcile(receipt.total, receipt.filled, true)?;
                    }
                }
                let item = self
                    .commands
                    .get_mut(&receipt.command_id)
                    .ok_or("missing receipt command")?;
                item.status = if receipt.outcome.confirms_command() {
                    CommandStatus::Confirmed
                } else {
                    CommandStatus::Rejected
                };
                if receipt.outcome.confirms_command()
                    && matches!(intent.command.action, Action::Reduce { .. })
                {
                    self.reduce_refusals = 0;
                    self.reduce_retry_ns = 0;
                }
                item.resolved_evidence = Some(receipt.evidence.clone());
                item.receipt = Some(receipt.clone());
                self.requests.budget.resolve(
                    &format!("core/{}", receipt.command_id),
                    intent
                        .request_serial
                        .ok_or("missing receipt request serial")?,
                )?;
                self.health = None;
                self.activate_ready(self.clock_ns)?;
                self.settle_terminal_after_fact(id, joint_frame)?;
            }
            Event::OrderClosed {
                order_id,
                generation,
                total,
                filled,
                evidence,
            } => {
                if evidence.trim().is_empty() {
                    return Err("order close lacks venue evidence".into());
                }
                let managed = self
                    .orders
                    .get_mut(order_id)
                    .ok_or("closed order unknown")?;
                if managed.generation != *generation || managed.order.total != *total {
                    return Err("order close does not match the order's generation".into());
                }
                if managed.order.terminal {
                    return if managed.order.filled == *filled {
                        Ok(())
                    } else {
                        Err("closed order fill conflict".into())
                    };
                }
                if managed.order.pending != crate::orders::Pending::None {
                    return Err("order close with a command pending; its evidence decides".into());
                }
                // Same checks as a receipt: missing executions first.
                managed.order.reconcile(*total, *filled, true)?;
                self.health = None;
                self.activate_ready(self.clock_ns)?;
            }
            Event::ReduceRefused { command_id, now_ns } => {
                self.clock(*now_ns)?;
                let intent = self
                    .commands
                    .get(command_id)
                    .ok_or("unknown refused reduce")?;
                if !matches!(intent.command.action, Action::Reduce { .. })
                    || intent.status != CommandStatus::Rejected
                {
                    return Err("reduce refusal without a rejected reduce".into());
                }
                // The venue's inventory differs from the ledger's: reconcile
                // before any further reduce, then back off; repeated refusals
                // stop reducing altogether.
                self.position_confirmed = false;
                self.health = None;
                self.reduce_refusals = self.reduce_refusals.saturating_add(1);
                let backoff = REDUCE_REFUSAL_BACKOFF_NS
                    .saturating_mul(1 << (self.reduce_refusals - 1).min(32));
                self.reduce_retry_ns = now_ns.saturating_add(backoff);
                if self.reduce_refusals >= MAXIMUM_REDUCE_REFUSALS {
                    self.halted.insert(REDUCE_REFUSED_HALT.into());
                    self.safety.health = None;
                    self.safety.emergency_reason = Some(REDUCE_REFUSED_HALT.into());
                }
            }
            Event::Fill { order_id, trade } => {
                let order = self.orders.get_mut(order_id).ok_or("orphan execution")?;
                if trade.side != order.order.side {
                    return Err("execution side mismatch".into());
                }
                let position_delta = order.order.fill(trade.id, trade.quantity)?;
                order.order.close_if_filled();
                if self.ledger.trade(trade.clone())? != position_delta {
                    return Err("ledger and order fill identity disagree".into());
                }
                self.health = None;
                self.safety.health = None;
                self.settle_terminal_after_fact(*order_id, joint_frame)?;
            }
            Event::Cash {
                id,
                delta,
                residual,
                capital,
            } => {
                self.ledger
                    .cash_flow(id.clone(), *delta, *residual, *capital)?;
                self.health = None;
                self.safety.health = None;
            }
            Event::Trip { reason } | Event::TripReduce { reason } => {
                if reason.trim().is_empty() {
                    return Err("empty core halt reason".into());
                }
                self.halted.insert(reason.clone());
                if matches!(
                    reason.as_str(),
                    "private_connection_lost"
                        | "private_stream_gap"
                        | "private_sequence_unanchored"
                        | "private_evidence_invalid"
                ) {
                    self.interrupt_observation(reason)?;
                }
                // A new stop or takeover sweeps the venue again.
                if reason == SHUTDOWN_HALT || reason == WATCHDOG_TAKEOVER_HALT {
                    self.venue_sweep.ordinary_ns = None;
                    self.venue_sweep.algo_ns = None;
                }
                if matches!(event, Event::TripReduce { .. }) {
                    self.reduce_halts.insert(reason.clone());
                }
                self.health = None;
                self.safety.health = None;
                self.safety.emergency_reason = Some(reason.clone());
                // An external fault may have hidden fills: cancel at once,
                // but reduce only after the position is reconciled again.
                self.position_confirmed = false;
            }
            Event::ClockDiscontinuity { .. } => {
                self.interrupt_observation(
                    "physical time discontinuity requires conditional reconstruction",
                )?;
                self.health = None;
                self.safety.health = None;
                self.position_confirmed = false;
                self.safety.confirmed = None;
                if self
                    .safety
                    .renewal
                    .as_ref()
                    .is_some_and(|r| r.confirmed_at_ms.is_some())
                {
                    self.safety.renewal = None;
                }
            }
            Event::ClearCleanShutdown { .. } => {
                let exposed = self.ledger.position != 0
                    || self.orders.values().any(|o| !o.order.terminal)
                    || self.commands.values().any(|c| {
                        matches!(
                            c.status,
                            CommandStatus::Waiting
                                | CommandStatus::Prepared
                                | CommandStatus::Attempted
                                | CommandStatus::Unknown
                        )
                    });
                if !self.halted.contains(SHUTDOWN_HALT) || exposed {
                    return Err(
                        "clean-shutdown clear requires a latched shutdown halt and no exposure"
                            .into(),
                    );
                }
                self.halted.remove(SHUTDOWN_HALT);
                self.reduce_halts.remove(SHUTDOWN_HALT);
                if self.halted.is_empty() {
                    self.safety.emergency_reason = None;
                }
            }
            Event::Restart => {
                // Preserve the last committed statistical state before the
                // command FSM is changed (Attempted -> UNKNOWN, unsent ->
                // Abandoned). Its old execution mode must not be activated
                // against that new authoritative order state by default.
                if self.retained_continuous.is_none()
                    && let (Some(artifact), Some(information), Some(time)) = (
                        &self.continuous,
                        &self.continuous_state,
                        self.continuous_time,
                    )
                {
                    let (execution_signature, execution_problem) =
                        match artifact.execution_signature(self) {
                            Ok(signature) => (Some(signature), None),
                            Err(reason) => (None, Some(reason)),
                        };
                    self.retained_continuous = Some(RetainedContinuous {
                        observation_interrupted: true,
                        artifact_sha256: artifact.identity()?.0,
                        model_version: artifact.value_model_version()?,
                        information: information.clone(),
                        joint: self.continuous_joint.clone(),
                        model_time: time,
                        batch_time: self.continuous_batch_time,
                        active_flow: self.continuous_flow.clone(),
                        initialized_ns: self.continuous_since_ns,
                        core_sequence: self.sequence,
                        clock_ns: self.clock_ns,
                        source_sequences: self.source_sequences.clone(),
                        source_receive_ns: self.source_receive_ns.clone(),
                        public_sources: self.public_sources.clone(),
                        filtered_sources: self.continuous_sources.clone(),
                        adapter_binding: self.adapter_binding.clone(),
                        execution_signature,
                        execution_problem,
                        risk_resources: self.continuous_resources.clone(),
                        likelihood: self.continuous_likelihood.clone(),
                    });
                }
                if let Some(retained) = &mut self.retained_continuous {
                    retained.observation_interrupted = true;
                }
                for source in self.public_sources.values_mut() {
                    source.gap = Some(crate::input::PublicGap::ProcessRestart);
                    source.history_incomplete = true;
                }
                let command_ids: Vec<_> = self.commands.keys().copied().collect();
                for id in command_ids {
                    let intent = self
                        .commands
                        .get_mut(&id)
                        .ok_or("missing retained intent")?;
                    if matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared
                    ) {
                        if intent.status == CommandStatus::Prepared {
                            let id = Self::target(&intent.command)?;
                            self.orders
                                .get_mut(&id)
                                .ok_or("missing unsent order")?
                                .order
                                .reject_command()?;
                            if let Some(price) = intent.previous_price {
                                self.orders
                                    .get_mut(&id)
                                    .ok_or("missing unsent order")?
                                    .price = price;
                            }
                        }
                        intent.status = CommandStatus::Abandoned;
                    } else if intent.status == CommandStatus::Attempted {
                        intent.status = CommandStatus::Unknown;
                        let id = Self::target(&intent.command)?;
                        self.orders
                            .get_mut(&id)
                            .ok_or("missing restarted order")?
                            .order
                            .timeout();
                    }
                }
                self.requests.budget.after_restart();
                self.recovery = None;
                self.safety.restart();
                // Retain release identity, spent resources, outage count and
                // the inactive statistical checkpoint. Fresh facts and a
                // verified continuity/migration proof are still required.
                if self.continuous.is_some() && self.model_fault.is_none() {
                    self.model_unavailable = Some(
                        "restart requires verified statistical continuity and execution reconciliation"
                            .into(),
                    );
                }
                self.last_continuous = None;
                self.last_continuous_execution_signature = None;
                self.last_continuous_dispatch_watermark_hash = None;
                self.continuous_sources = None;
                self.continuous_state = None;
                self.continuous_joint = None;
                self.continuous_time = None;
                self.continuous_flow = None;
                self.continuous_batch_time = None;
                self.continuous_since_ns = None;
                self.health = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("core state sequence overflow")?;
        Ok(())
    }
}

pub struct Engine {
    state: State,
    journal: Journal,
    /// Group commit for observation records (see `Engine::deferrable`).
    group: bool,
    /// Segment 0 of the core journal; checkpoints live next to it.
    path: PathBuf,
    checkpoints: Option<CheckpointPolicy>,
    /// Checkpoints known to continue this chain, oldest first: the one resume
    /// started from and every one written since.
    verified: Vec<(u64, PathBuf)>,
    /// Journal head sequence and appended bytes at the last checkpoint.
    since: (u64, u64),
    /// Own-order learning evidence not yet drained (`crate::learning`):
    /// outside the state, never journaled.
    learning: Vec<serde_json::Value>,
    learning_complete: bool,
    markouts: Vec<crate::learning::PendingMarkout>,
    /// Predictor of `state`, kept from the last commit (never journaled).
    predictor: crate::learning::PredictorMemo,
    /// Commands handed to the venue since this process started (each a real
    /// send attempt; observability only, never journaled).
    taken_commands: u64,
    /// Committed records retained for a prepared refilter's catch-up
    /// (`start_history_tap`); volatile, never journaled.
    history_tap: Option<HistoryTap>,
}
/// A record the engine committed, with the state before and after it.
pub type HistoryRecord = (u64, State, Event, State);
struct HistoryTap {
    capacity: usize,
    records: Vec<HistoryRecord>,
    overflowed: bool,
}
/// Streaming historical refilter of one candidate model (final design §7.6):
/// the candidate starts from `initial` at the installed lineage's own
/// recorded prior (the same received observation) and every journaled
/// observation and actual action after it is re-applied under it. Earlier
/// replacements are lineage metadata, never priors. Fed one record at a time,
/// in journal order, by the writer's replay (`replace_model_refiltered`), a
/// read-only pass (`Engine::refilter_through`) or the writer's own committed
/// records (`Engine::take_history_tap`).
///
/// It also keeps the prequential comparison a replacement is judged by: over
/// the records after `score_after`, the log predictive score the installed
/// model actually achieved and the one the candidate achieves on the same
/// observations, each conditioned only on what preceded the observation.
pub struct Refilter {
    artifact: crate::joint::qvi_runtime::Artifact,
    initial: crate::joint::qvi::State,
    flow_id: String,
    support: crate::contracts::SupportDomain,
    maximum_market_age_ns: u64,
    base: Option<(u64, Delivered)>,
    filter: Option<State>,
    last_sequence: u64,
    evidence_records: u64,
    score_after: u64,
    scored_records: u64,
    incumbent_log_score: f64,
    candidate_log_score: f64,
}
/// Only the model-dependent result crosses the process boundary. The Trader
/// supplies its own release, execution context and exact committed cut.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoredPosterior {
    artifact: String,
    base: (u64, Delivered),
    sequence: u64,
    evidence_records: u64,
    score_after: u64,
    scores: (u64, f64, f64),
    information: crate::joint::qvi::State,
    joint: crate::joint::belief_qvi::JointPosterior,
    time: f64,
    flow: String,
    resources: Vec<f64>,
    batch_time: Option<f64>,
    sources: FilteredSources,
    likelihood: Option<LikelihoodRecord>,
}
impl Refilter {
    pub fn new(
        artifact: crate::joint::qvi_runtime::Artifact,
        initial: crate::joint::qvi::State,
        flow_id: String,
        support: crate::contracts::SupportDomain,
        maximum_market_age_ns: u64,
        score_after: u64,
    ) -> Result<Self> {
        artifact.validate()?;
        Ok(Self {
            artifact,
            initial,
            flow_id,
            support,
            maximum_market_age_ns,
            base: None,
            filter: None,
            last_sequence: 0,
            evidence_records: 0,
            score_after,
            scored_records: 0,
            incumbent_log_score: 0.0,
            candidate_log_score: 0.0,
        })
    }
    pub fn score_after(&self) -> u64 { self.score_after }

    pub fn scored_posterior(&self) -> Result<ScoredPosterior> {
        let state = self.filter.as_ref().ok_or("candidate prior unavailable")?;
        Ok(ScoredPosterior {
            artifact: self.artifact_hash()?, base: self.base.clone().ok_or("missing lineage prior")?,
            sequence: self.last_sequence, evidence_records: self.evidence_records,
            score_after: self.score_after, scores: self.scores(),
            information: state.continuous_state.clone().ok_or("missing candidate information")?,
            joint: state.continuous_joint.clone().ok_or("missing candidate joint posterior")?,
            time: state.continuous_time.ok_or("missing candidate clock")?,
            flow: state.continuous_flow.clone().ok_or("missing candidate flow")?,
            resources: state.continuous_resources.clone(), batch_time: state.continuous_batch_time,
            sources: state.continuous_sources.clone().ok_or("missing candidate sources")?,
            likelihood: state.continuous_likelihood.clone(),
        })
    }

    pub fn accept_scored(&mut self, result: ScoredPosterior, cut: u64, mut context: State) -> Result<()> {
        if result.sequence != cut || result.artifact != self.artifact_hash()? || result.score_after != self.score_after
            || result.base.0 == 0 || result.base.0 > cut || result.evidence_records > cut.saturating_sub(result.base.0)
            || result.sources.core_sequence > context.sequence
            || result.time > self.artifact.model_time(context.clock_ns)?
            || result.batch_time.is_some_and(|t| !t.is_finite() || t < 0.0 || t > result.time)
            || !self.artifact.model.modes.get(result.information.mode).is_some_and(|mode| {
                mode.flows.iter().any(|flow| flow.id == result.flow)
            })
            || result.scores.0 > cut.saturating_sub(self.score_after)
            || !result.scores.1.is_finite() || !result.scores.2.is_finite()
            || result.joint.time != result.time || result.sources.source_sequences != context.source_sequences
            || result.sources.public_sources != context.public_sources {
            return Err("scored posterior differs from the requested model, cut or source watermarks".into());
        }
        use crate::joint::qvi::SparseInformationModel;
        self.artifact.joint_kernel(&self.artifact.joint).validate_state(result.time, &result.joint)?;
        let projected = self.artifact.model.known_projection(&result.joint)?;
        if crate::joint::controller::fingerprint(&projected)? != crate::joint::controller::fingerprint(&result.information)? {
            return Err("scored posterior projection mismatch".into());
        }
        let budgets = &self.artifact.model.risk_budgets;
        if result.resources.len() != budgets.len() || context.continuous_resources.len() != budgets.len()
            || budgets.iter().zip(&result.resources).zip(&context.continuous_resources).any(|((budget, resource), ceiling)| {
                !resource.is_finite() || !ceiling.is_finite() || *resource < budget.minimum
                        || *resource > budget.maximum || resource > ceiling
                        || projected.coordinates.get(budget.axis) != Some(resource)
            }) {
            return Err("scored posterior exceeds available risk resources".into());
        }
        context.continuous = Some(Arc::new(self.artifact.clone()));
        context.continuous_state = Some(result.information);
        context.continuous_joint = Some(result.joint);
        context.continuous_time = Some(result.time);
        context.continuous_flow = Some(result.flow);
        context.continuous_resources = result.resources;
        context.continuous_sources = Some(result.sources);
        context.continuous_batch_time = result.batch_time;
        context.continuous_likelihood = result.likelihood;
        self.filter = Some(context);
        self.base = Some(result.base);
        self.last_sequence = cut;
        self.evidence_records = result.evidence_records;
        (self.scored_records, self.incumbent_log_score, self.candidate_log_score) = result.scores;
        Ok(())
    }
    /// Journal record this refilter has consumed through.
    pub fn last_sequence(&self) -> u64 {
        self.last_sequence
    }
    /// (records scored, installed model's log score, candidate's log score)
    /// over the evidence records after `score_after`.
    pub fn scores(&self) -> (u64, f64, f64) {
        (
            self.scored_records,
            self.incumbent_log_score,
            self.candidate_log_score,
        )
    }
    pub fn artifact_hash(&self) -> Result<String> {
        Ok(self.artifact.identity()?.0)
    }
    pub fn visit(&mut self, sequence: u64, before: &State, event: &Event, after: &State) -> Result<()> {
        if self.last_sequence != 0 && self.last_sequence.checked_add(1) != Some(sequence) {
            return Err("refilter records are not consecutive".into());
        }
        // Even a fact with no likelihood contribution belongs to the
        // audited causal prefix and must advance the WAL watermark.
        self.last_sequence = sequence;
        match event {
            // A new installation starts a new lineage: only the last one's
            // prior is the candidate's.
            Event::InstallContinuous { .. } => {
                self.base = None;
                self.filter = None;
                self.evidence_records = 0;
                self.scored_records = 0;
                self.incumbent_log_score = 0.0;
                self.candidate_log_score = 0.0;
                return Ok(());
            }
            Event::ObservedPrior { received, .. } => {
                // Original causal prior of this installation lineage.
                // Replacements cannot reset this boundary to a previous
                // model's posterior.
                let received = (**received).clone();
                let model_hash = self.artifact.identity()?.1;
                let evidence_hash =
                    crate::joint::controller::fingerprint(&(sequence, &received))?;
                let mut start = after.clone();
                start.continuous = Some(Arc::from(self.artifact.clone()));
                start.continuous_state = None;
                start.continuous_joint = None;
                start.last_continuous = None;
                start.last_continuous_execution_signature = None;
                start.last_continuous_dispatch_watermark_hash = None;
                start.retained_continuous = None;
                start.continuous_likelihood = None;
                let prior_time = start.clock_ns;
                start.apply_inner(&Event::ObservedPrior {
                    initial: Box::new(self.initial.clone()),
                    flow_id: self.flow_id.clone(),
                    received: Box::new(received.clone()),
                    model_hash,
                    evidence_hash,
                    now_ns: prior_time,
                })?;
                self.base = Some((sequence, received));
                self.filter = Some(start);
                self.evidence_records = 0;
                self.scored_records = 0;
                self.incumbent_log_score = 0.0;
                self.candidate_log_score = 0.0;
                return Ok(());
            }
            _ => {}
        }
        let Some((base_sequence, _)) = &self.base else {
            // Before the lineage's prior there is nothing to refilter.
            return Ok(());
        };
        let base_sequence = *base_sequence;
        let batches = |state: &State| state.continuous_likelihood.as_ref().map_or(0, |r| r.batches);
        let scored_from = self.filter.as_ref().map(batches).ok_or("refilter base missing")?;
        let filter = self.filter.as_mut().ok_or("refilter base missing")?;
        let stepped: Result<()> = (|| {
            // Canonical facts advance independently of the candidate filter.
            // Reuse their exact historical state, never the stale prior book
            // or account, while retaining only the candidate model statistics.
            let mut context = before.clone();
            context.continuous = filter.continuous.clone();
            context.continuous_state = filter.continuous_state.clone();
            context.continuous_joint = filter.continuous_joint.clone();
            context.continuous_time = filter.continuous_time;
            context.continuous_flow = filter.continuous_flow.clone();
            context.continuous_batch_time = filter.continuous_batch_time;
            context.continuous_sources = filter.continuous_sources.clone();
            context.continuous_likelihood = filter.continuous_likelihood.clone();
            context.continuous_resources = filter.continuous_resources.clone();
            context.last_continuous = None;
            context.last_continuous_execution_signature = None;
            context.last_continuous_dispatch_watermark_hash = None;
            match event {
                Event::ContinuousDecision {
                    proposal,
                    delivered,
                } => {
                    // Equal labels alone do not prove equal actual commands.
                    let candidate = context.continuous.as_ref().ok_or("refilter artifact absent")?;
                    let information = context.continuous_state.as_ref().ok_or("refilter information absent")?;
                    let id = match &proposal.decision.choice {
                        crate::joint::qvi::Choice::Wait(id)
                        | crate::joint::qvi::Choice::Intervene(id) => id,
                        _ => return Err("resolved historical action has no active law".into()),
                    };
                    let plan = candidate.compile_action_plan(information.mode, id, information, &context)?;
                    if crate::joint::controller::fingerprint(&plan)?
                        != crate::joint::controller::fingerprint(&proposal.plan)? {
                        return Err("refilter changes a recorded action's commands, price, quantity or identity".into());
                    }
                    // Condition on the actual action, never re-optimize it.
                    context.orders = after.orders.clone();
                    context.commands = after.commands.clone();
                    context.clock_ns = proposal.now_ns;
                    if context.continuous_joint.is_none() {
                        return Err("own-action migration requires joint order state".into());
                    }
                    context.apply_joint_choice(&proposal.decision.choice, Some(delivered))?;
                    let installed = context
                        .continuous
                        .clone()
                        .ok_or("refilter artifact absent")?;
                    let posterior = context
                        .continuous_joint
                        .as_ref()
                        .ok_or("refilter joint absent")?;
                    let projection = installed.model.known_projection(posterior)?;
                    context.continuous_state = Some(projection);
                    context.continuous_flow = Some(match &proposal.decision.choice {
                        crate::joint::qvi::Choice::Wait(id) => {
                        crate::joint::qvi_runtime::physical_action_id(id)?.to_owned()
                    },
                        crate::joint::qvi::Choice::Intervene(_) => {
                            installed.baseline_action.clone()
                        }
                        _ => return Err("resolved historical action has no active law".into()),
                    });
                    context.continuous_time = Some(delivered.time);
                    *filter = context;
                    self.last_sequence = sequence;
                    Ok(())
                }
                Event::ReplaceObservedModel {
                    migration: BeliefMigration::HistoricalRefilter,
                    refiltered: previous,
                    now_ns: replacement_ns, ..
                } => {
                    if previous.base_sequence != base_sequence {
                        return Err("replacement lineage does not share its original causal prior".into());
                    }
                    // Reconstruct silence under the candidate, without importing
                    // the previous model's posterior, weights or Hawkes memory.
                    let received = previous.received.as_ref();
                    if previous.model_time != self.artifact.model_time(*replacement_ns)? || received.received_ns != *replacement_ns {
                        return Err("replacement lineage has inconsistent clock".into());
                    }
                    let time = context.continuous_time.ok_or("refilter lost its clock")?;
                    if time > received.time {
                        return Err("replacement lineage moves candidate time backward".into());
                    }
                    if time < received.time {
                        let flow = context.continuous_flow.clone().ok_or("refilter lost its flow")?;
                        if context.continuous_joint.is_none() {
                            return Err("refilter lost its joint posterior".into());
                        }
                        {
                            let coverage_complete = context.system_health.as_ref().is_some_and(|h| {
                                h.book.is_healthy(*replacement_ns) && h.trade.is_healthy(*replacement_ns)
                                    && (context.orders.values().all(|o| o.order.terminal)
                                        || h.private.is_healthy(*replacement_ns))
                            });
                            context.apply_joint_evidence(&crate::input::JointFrame {
                                observation: crate::joint::belief_qvi::JointObservation::NoMessage {
                                    receive_ns: *replacement_ns, coverage_complete,
                                }, flow_id: flow, support: self.support.clone(), maximum_market_age_ns: self.maximum_market_age_ns,
                            }, *replacement_ns)?;
                        }
                        self.evidence_records += 1;
                    }
                    *filter = context;
                    self.last_sequence = sequence;
                    Ok(())
                }
                Event::ContractChanged { .. } | Event::InstallContinuous { .. } => {
                    Err("the history crosses an incompatible contract or unverified model lineage".into())
                }
                Event::Receipt(_) | Event::OrderClosed { .. }
                | Event::Fill { .. } | Event::Cash { .. }
                    if context.continuous_joint.is_some() => {
                    Err("refilter history contains an unframed account/order observation".into())
                }
                Event::SafeExit { exit, .. } if exit.disposal.is_some() => {
                    // Rebind the recorded g action and held flow against
                    // the candidate and exact historical Core prefix.
                    context.apply_inner(event)?;
                    *filter = context;
                    Ok(())
                }
                Event::Prepare { .. } | Event::SafeExit { .. } => {
                    Err("refilter history contains a safety action without a joint intervention contract".into())
                }
                Event::JointEvidence { .. } => {
                    context.apply_inner(event)?;
                    *filter = context;
                    self.last_sequence = sequence;
                    self.evidence_records += 1;
                    Ok(())
                }
                Event::EvidenceApplied { .. } | Event::EvidenceFrame(_) => {
                    context.apply_inner(event)?;
                    context.check_model_available()?;
                    context.continuous_sources = Some(FilteredSources {
                        core_sequence: after.sequence,
                        source_sequences: after.source_sequences.clone(),
                        public_sources: after.public_sources.clone(),
                    });
                    *filter = context;
                    self.last_sequence = sequence;
                    self.evidence_records += 1;
                    Ok(())
                }
                Event::Restart
                | Event::ReactivateContinuous { .. }
                | Event::ModelFault { .. }
                | Event::ModelUnavailable { .. } => {
                    Err("refilter history crosses an unverified observation discontinuity".into())
                }
                _ => Ok(()),
            }
        })();
        stepped?;
        // Prequential comparison: one evidence event the installed model
        // scored when it happened and the candidate scores now, both from
        // their own state before it.
        if sequence > self.score_after
            && matches!(event, Event::JointEvidence { .. } | Event::EvidenceApplied { .. } | Event::EvidenceFrame(_))
            && let Some(incumbent) = &after.continuous_likelihood
            && let Some(candidate) = self.filter.as_ref().and_then(|state| state.continuous_likelihood.as_ref())
            && batches(before).checked_add(1) == Some(incumbent.batches)
            && scored_from.checked_add(1) == Some(candidate.batches)
        {
            if incumbent.flow_id != candidate.flow_id || incumbent.label != candidate.label {
                return Err("candidate score refers to a different flow or observation".into());
            }
            let incumbent_total = self.incumbent_log_score + incumbent.log_likelihood;
            let candidate_total = self.candidate_log_score + candidate.log_likelihood;
            if !incumbent_total.is_finite() || !candidate_total.is_finite() {
                return Err("nonfinite paired holdout score".into());
            }
            self.scored_records = self.scored_records.checked_add(1).ok_or("paired score count overflow")?;
            self.incumbent_log_score = incumbent_total;
            self.candidate_log_score = candidate_total;
        }
        Ok(())
    }
}
/// When the engine writes kernel checkpoints and how many it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointPolicy {
    /// Checkpoint once this many records follow the last one.
    pub every_records: u64,
    /// Checkpoint once this many journal bytes follow the last one.
    pub every_bytes: u64,
    /// Verified checkpoints kept; journal segments are archived only once
    /// this many exist, and only those the oldest kept one covers.
    pub retained: usize,
    /// Largest checkpoint file written; a larger state is not checkpointed
    /// (the journal then grows toward its budget, fail-safe). Checkpoint
    /// files count against the journal byte budget.
    #[serde(default = "default_checkpoint_bytes")]
    pub maximum_bytes: u64,
}
/// Default bound of one checkpoint file.
pub const DEFAULT_CHECKPOINT_BYTES: u64 = 16 << 20;
fn default_checkpoint_bytes() -> u64 {
    DEFAULT_CHECKPOINT_BYTES
}
impl CheckpointPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.every_records == 0 || self.every_bytes == 0 || self.retained == 0 {
            return Err("checkpoint interval and retention must be positive".into());
        }
        if self.maximum_bytes == 0 || self.maximum_bytes > crate::checkpoint::MAXIMUM_BYTES {
            return Err("checkpoint size bound must be positive and at most 1 GiB".into());
        }
        Ok(())
    }
    /// Checkpoint bytes beside the journal at most: the retained ones, one
    /// more until the oldest is removed, and the temporary file of a write.
    pub fn resident_bytes(&self) -> u64 {
        (self.retained as u64)
            .saturating_add(2)
            .saturating_mul(self.maximum_bytes)
    }
}
/// A durable checkpoint and what it let the engine retire.
#[derive(Debug, Clone, Serialize)]
pub struct CheckpointReport {
    pub sequence: u64,
    pub path: PathBuf,
    pub bytes: u64,
    /// Older checkpoints deleted.
    pub removed: Vec<PathBuf>,
    /// Core journal segments moved to `archive/`.
    pub archived: Vec<PathBuf>,
    /// Segments whose name was already taken in `archive/`.
    pub archive_notes: Vec<crate::journal::ArchiveNote>,
    /// Temporary files of interrupted checkpoint writes deleted first.
    pub removed_temporaries: Vec<PathBuf>,
}
/// The state of a checkpoint the single writer has begun
/// (`Engine::checkpoint_begin`), to be encoded and written off it.
pub struct CheckpointWork {
    state: State,
    sequence: u64,
    hash: [u8; 32],
    journal: PathBuf,
    maximum_bytes: Option<u64>,
    removed_temporaries: Vec<PathBuf>,
}
/// A checkpoint file written by `CheckpointWork::write`, for
/// `Engine::checkpoint_finish`.
pub struct CheckpointFile {
    sequence: u64,
    path: PathBuf,
    bytes: u64,
    removed_temporaries: Vec<PathBuf>,
}
impl CheckpointWork {
    /// Encodes the state, verifies that it reads back as itself, and writes
    /// it durably as the checkpoint of its journal. Touches no kernel state.
    pub fn write(self) -> Result<CheckpointFile> {
        self.write_with(&mut |_| Ok(()))
    }
    fn write_with(
        self,
        step: &mut dyn FnMut(crate::checkpoint::Step) -> Result<()>,
    ) -> Result<CheckpointFile> {
        let bytes = crate::checkpoint::encode(&self.state, self.sequence, self.hash)?;
        if let Some(maximum) = self.maximum_bytes
            && bytes.len() as u64 > maximum
        {
            return Err(format!(
                "checkpoint of {} bytes exceeds its bound of {} bytes",
                bytes.len(),
                maximum
            ));
        }
        let path = crate::checkpoint::write_with(&self.journal, self.sequence, &bytes, step)?;
        Ok(CheckpointFile {
            sequence: self.sequence,
            path,
            bytes: bytes.len() as u64,
            removed_temporaries: self.removed_temporaries,
        })
    }
}
/// How a resume rebuilt the kernel state.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ResumeOrigin {
    /// Journal sequence of the checkpoint resumed from; None: full replay.
    pub checkpoint: Option<u64>,
    /// Checkpoints tried first and refused, with the reason.
    pub rejected: Vec<String>,
    /// Refused checkpoints renamed `*.rejected`, so they are not tried again.
    pub quarantined: Vec<PathBuf>,
    /// Temporary files of interrupted checkpoint writes deleted.
    pub removed_temporaries: Vec<PathBuf>,
    /// Journal records applied on top of the checkpoint (or from scratch).
    pub replayed: u64,
}
pub struct Resumed {
    pub engine: Engine,
    pub repaired: Option<TornTail>,
    pub origin: ResumeOrigin,
}
/// An offline checkpoint and how it was built.
#[derive(Debug, Clone, Serialize)]
pub struct OfflineCheckpoint {
    pub path: PathBuf,
    pub sequence: u64,
    /// Checkpoint the replay started from; None: record 1.
    pub base: Option<u64>,
    pub replayed: u64,
    /// Checkpoints that could not serve as the base, with the reason.
    pub skipped: Vec<String>,
}
/// Replay the journal at `path` with `replay` up to record `through` (None:
/// the last): the state, its record and that record's frame hash.
fn replay_through(
    path: &Path,
    max_record: usize,
    replay: &mut Replay,
    through: Option<u64>,
) -> Result<(State, u64, [u8; 32])> {
    let mut reader = Journal::reader(path, max_record)?;
    let mut cut = None;
    for row in reader.by_ref() {
        let row = row?;
        if through.is_some_and(|t| row.sequence > t) {
            cut = Some((row.sequence - 1, row.previous_hash));
            break;
        }
        replay.visit(&row)?;
    }
    let (sequence, hash) = match cut {
        Some(cut) => cut,
        None => {
            let (next, head) = reader.head();
            let last = next.checked_sub(1).ok_or("empty core journal")?;
            if through.is_some_and(|t| t != last) {
                return Err("checkpoint sequence beyond the journal".into());
            }
            (last, head)
        }
    };
    if replay.expected != sequence + 1 {
        return Err("checkpoint sequence before the first record".into());
    }
    let (state, _) = replay.finish((sequence + 1, hash))?;
    Ok((state, sequence, hash))
}
fn write_offline(
    path: &Path,
    (state, sequence, hash): (State, u64, [u8; 32]),
    base: Option<u64>,
    replayed: u64,
    skipped: Vec<String>,
) -> Result<OfflineCheckpoint> {
    let bytes = crate::checkpoint::encode(&state, sequence, hash)?;
    let path = crate::checkpoint::write_with(path, sequence, &bytes, &mut |_| Ok(()))?;
    Ok(OfflineCheckpoint {
        path,
        sequence,
        base,
        replayed,
        skipped,
    })
}
/// What `Engine::verify_offline` found for one checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Decodes and continues the chain to its head.
    Verified,
    /// Intact, of another state structure version.
    Incompatible,
    /// Damaged or inconsistent.
    Invalid,
    /// Decodes, but the chain does not continue from it.
    NotInChain,
}
#[derive(Debug, Clone, Serialize)]
pub struct CheckpointCheck {
    pub sequence: u64,
    pub path: PathBuf,
    pub status: CheckStatus,
    pub reason: Option<String>,
    /// `checkpoint::digest` of the state it holds.
    pub digest: Option<String>,
    /// Records replayed on top of it to the chain head.
    pub replayed: Option<u64>,
    /// Digest at the chain head, replayed from it.
    pub head_digest: Option<String>,
    /// Digest a full replay gives at its record (with `full_replay`).
    pub full_replay_digest: Option<String>,
}
/// Offline verification of a core journal and its checkpoints.
#[derive(Debug, Clone, Serialize)]
pub struct ChainReport {
    pub format: String,
    /// `STATE_VERSION` of this binary.
    pub state_version: u32,
    pub instrument: Option<String>,
    /// Last complete record.
    pub head_sequence: u64,
    /// An incomplete final record (reported, not repaired).
    pub torn_tail: Option<TornTail>,
    /// Segments not in place: a full replay is impossible until restored.
    pub gap: Option<crate::journal::Gap>,
    pub checkpoints: Vec<CheckpointCheck>,
    pub quarantined: Vec<PathBuf>,
    pub temporaries: Vec<PathBuf>,
    /// Digest at the chain head by a full replay.
    pub full_replay: Option<String>,
    /// A resume can rebuild the state: a verified checkpoint, or every
    /// segment in place.
    pub resumable: bool,
    /// Every head digest agrees, and each checkpoint equals the full replay
    /// at its own record where one was made.
    pub consistent: bool,
}
/// Payload form of `event` in the current journal. The encoding omits
/// from an evidence frame what the state it is applied to or the frame itself
/// already says: the identity (always the configured one, or the event is
/// refused), absent options, and receive times equal to the frame's.
/// `unwire` restores each from the same state, so replay sees the event.
fn wire(state: Option<&State>, event: &Event) -> Result<serde_json::Value> {
    let mut payload = serde_json::to_value(event).map_err(|e| e.to_string())?;
    let configured = match (state, event) {
        (Some(state), Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)) => {
            frame.identity == state.config.contract.identity
        }
        _ => false,
    };
    if let Some(frame) = frame_mut(&mut payload) {
        if configured {
            frame.remove("identity");
        }
        for key in ["continuous", "delivered", "exchange_time_ns"] {
            if frame.get(key).is_some_and(serde_json::Value::is_null) {
                frame.remove(key);
            }
        }
        let receive = frame.get("receive_ns").cloned();
        if receive.is_some() && frame.get("wall_time_ns") == receive.as_ref() {
            frame.remove("wall_time_ns");
        }
        if let Some(facts) = frame.get_mut("facts").and_then(|f| f.as_array_mut()) {
            for fact in facts {
                if let Some(inner) = timed_fact(fact)
                    && receive.is_some()
                    && inner.get("receive_ns") == receive.as_ref()
                {
                    inner.remove("receive_ns");
                }
            }
        }
    }
    Ok(payload)
}
/// Inverse of `wire`, given the state the event was applied to.
fn unwire(state: Option<&State>, payload: &serde_json::Value) -> Result<Event> {
    for event in ["ContinuousDecision", "ContinuousAssessment"] {
        if let Some(body) = payload.get(event)
            && body
                .get("proposal")
                .is_some_and(|proposal| proposal.get("replay_version").is_none())
        {
            return Err(format!(
                "{event} uses unversioned proposal replay semantics; recovery is refused"
            ));
        }
    }
    if frame_ref(payload).is_some() {
        let mut payload = payload.clone();
        let frame = frame_mut(&mut payload).ok_or("evidence frame missing")?;
        if !frame.contains_key("identity") {
            let state = state.ok_or("core journal missing initialization")?;
            frame.insert(
                "identity".into(),
                serde_json::to_value(&state.config.contract.identity).map_err(|e| e.to_string())?,
            );
        }
        let receive = frame
            .get("receive_ns")
            .cloned()
            .ok_or("evidence frame without receive time")?;
        frame
            .entry("wall_time_ns")
            .or_insert_with(|| receive.clone());
        if let Some(facts) = frame.get_mut("facts").and_then(|f| f.as_array_mut()) {
            for fact in facts {
                if let Some(inner) = timed_fact(fact) {
                    inner.entry("receive_ns").or_insert_with(|| receive.clone());
                }
            }
        }
        return serde_json::from_value(payload).map_err(|e| e.to_string());
    }
    serde_json::from_value(payload.clone()).map_err(|e| e.to_string())
}
type Object = serde_json::Map<String, serde_json::Value>;
fn frame_ref(payload: &serde_json::Value) -> Option<&Object> {
    let object = payload.as_object()?;
    match object.iter().next()? {
        (tag, body) if object.len() == 1 && tag == "EvidenceApplied" => {
            body.get("frame")?.as_object()
        }
        (tag, body) if object.len() == 1 && tag == "EvidenceFrame" => body.as_object(),
        _ => None,
    }
}
fn frame_mut(payload: &mut serde_json::Value) -> Option<&mut Object> {
    let object = payload.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    match object.iter_mut().next()? {
        (tag, body) if tag == "EvidenceApplied" => body.get_mut("frame")?.as_object_mut(),
        (tag, body) if tag == "EvidenceFrame" => body.as_object_mut(),
        _ => None,
    }
}
/// The body of a fact whose type carries its own `receive_ns`.
fn timed_fact(fact: &mut serde_json::Value) -> Option<&mut Object> {
    let object = fact.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    let (tag, body) = object.iter_mut().next()?;
    matches!(
        tag.as_str(),
        "OfficialMark" | "ReferencePrice" | "PublicTrade" | "Ticker" | "BookSnapshot" | "BookDelta"
    )
    .then(|| body.as_object_mut())
    .flatten()
}
/// Deterministic replay of journal records, from scratch or on top of a
/// checkpoint. A refusal it records in `mismatch` means the checkpoint does
/// not belong to this chain; any other error is the journal's.
struct Replay {
    /// Checkpoint sequence and chain hash.
    base: Option<(u64, [u8; 32])>,
    state: Option<State>,
    expected: u64,
    linked: bool,
    replayed: u64,
    mismatch: Option<String>,
    /// Re-encode each applied event for a journal of this format.
    target: bool,
}
impl Replay {
    fn scratch() -> Self {
        Self {
            base: None,
            state: None,
            expected: 1,
            linked: true,
            replayed: 0,
            mismatch: None,
            target: false,
        }
    }
    fn from(checkpoint: crate::checkpoint::Checkpoint) -> Result<Self> {
        let hash = checkpoint.chain_hash()?;
        let sequence = checkpoint.header.sequence;
        // Runtime lookup indexes are deliberately absent from serialization.
        // Rebuild and verify them once before any restored value is queried.
        if let Some(artifact) = &checkpoint.state.continuous {
            artifact.validate()?;
            checkpoint.state.check_artifact_contract(artifact)?;
        }
        Ok(Self {
            base: Some((sequence, hash)),
            state: Some(checkpoint.state),
            expected: sequence
                .checked_add(1)
                .ok_or("checkpoint sequence overflow")?,
            linked: false,
            replayed: 0,
            mismatch: None,
            target: false,
        })
    }
    fn refuse(&mut self, reason: String) -> String {
        if self.base.is_some() {
            self.mismatch = Some(reason.clone());
        }
        reason
    }
    /// Apply one validated record; None when the checkpoint covers it, else
    /// its payload for `target` (the record's own payload without one).
    fn visit(&mut self, record: &crate::journal::Record) -> Result<Option<serde_json::Value>> {
        if let Some((sequence, hash)) = self.base {
            if record.sequence <= sequence {
                return Ok(None);
            }
            if !self.linked {
                if record.previous_hash != hash {
                    return Err(self.refuse(format!(
                        "record {} does not continue the checkpoint chain hash",
                        record.sequence
                    )));
                }
                self.linked = true;
            }
        }
        if record.sequence != self.expected {
            return Err(self.refuse(format!(
                "core journal record {} missing (archived without a covering checkpoint)",
                self.expected
            )));
        }
        let event = match unwire(self.state.as_ref(), &record.payload) {
            Ok(event) => event,
            Err(e) => return Err(self.refuse(e)),
        };
        self.apply_decoded(record, &event).map(Some)
    }
    /// Whether the base this replay started from already covers `sequence`.
    fn covers(&self, sequence: u64) -> bool {
        self.base.is_some_and(|(base, _)| sequence <= base)
    }
    /// `visit` for a record the caller has already decoded against the
    /// current state and that the base does not cover: the event is not
    /// decoded a second time.
    fn visit_decoded(
        &mut self,
        record: &crate::journal::Record,
        event: &Event,
    ) -> Result<serde_json::Value> {
        if let Some((_, hash)) = self.base
            && !self.linked
        {
            if record.previous_hash != hash {
                return Err(self.refuse(format!(
                    "record {} does not continue the checkpoint chain hash",
                    record.sequence
                )));
            }
            self.linked = true;
        }
        if record.sequence != self.expected {
            return Err(self.refuse(format!(
                "core journal record {} missing (archived without a covering checkpoint)",
                self.expected
            )));
        }
        self.apply_decoded(record, event)
    }
    fn apply_decoded(
        &mut self,
        record: &crate::journal::Record,
        event: &Event,
    ) -> Result<serde_json::Value> {
        let result = (|| {
            check_refilter_boundary(event, record.sequence)?;
            let payload = if self.target {
                wire(self.state.as_ref(), event)?
            } else {
                serde_json::Value::Null
            };
            match (&mut self.state, event) {
                (None, Event::Initialize(config)) => {
                    self.state = Some(State::new((**config).clone())?)
                }
                (Some(state), event) => state.apply_inner(event)?,
                _ => return Err("core journal missing initialization".to_string()),
            }
            Ok(payload)
        })();
        let payload = result.map_err(|e| self.refuse(e))?;
        self.expected += 1;
        self.replayed += 1;
        Ok(payload)
    }
    /// The rebuilt state, given the journal head after the last record.
    fn finish(&mut self, head: (u64, [u8; 32])) -> Result<(State, ResumeOrigin)> {
        if let Some((sequence, hash)) = self.base
            && !self.linked
            && head != (sequence + 1, hash)
        {
            return Err(self.refuse("checkpoint is not at the journal chain head".into()));
        }
        let state = self.state.take().ok_or("empty core journal")?;
        Ok((
            state,
            ResumeOrigin {
                checkpoint: self.base.map(|b| b.0),
                replayed: self.replayed,
                ..ResumeOrigin::default()
            },
        ))
    }
}
impl Engine {
    fn assemble(state: State, journal: Journal, path: &Path) -> Self {
        let since = (journal.head().0, journal.appended_bytes());
        Self {
            state,
            journal,
            group: false,
            path: path.to_path_buf(),
            checkpoints: None,
            verified: Vec::new(),
            since,
            learning: Vec::new(),
            learning_complete: true,
            markouts: Vec::new(),
            predictor: Default::default(),
            taken_commands: 0,
            history_tap: None,
        }
    }
    /// Restores fills whose markouts had not all matured before a restart
    /// (read back from the connector's evidence store).
    pub fn restore_markouts(&mut self, pending: Vec<crate::learning::PendingMarkout>) {
        self.markouts = pending;
    }
    /// Drains the learning evidence of the commits since the last call.
    pub fn take_learning(&mut self) -> Vec<serde_json::Value> {
        std::mem::take(&mut self.learning)
    }
    /// An omitted outbox record must never be covered by a durable cursor.
    pub fn learning_outbox_complete(&self) -> bool {
        self.learning_complete
    }
    pub fn has_pending_learning(&self) -> bool {
        !self.learning.is_empty()
    }
    /// A durable canonical WAL boundary for an external learning batch.
    pub fn learning_watermark(&mut self) -> Result<(u64, String)> {
        let (sequence, hash) = self.journal_cut()?;
        Ok((sequence, crate::journal::hex(&hash)))
    }
    /// Recover only learning evidence missed after a verified durable cursor.
    /// This reuses canonical WAL application and never replays external sends.
    pub fn recover_learning<F>(
        &mut self,
        from: Option<(u64, &str)>,
        mut pending: Vec<crate::learning::PendingMarkout>,
        mut append: F,
    ) -> Result<Vec<crate::learning::PendingMarkout>>
    where
        F: FnMut(&[serde_json::Value], u64, &str) -> Result<()>,
    {
        self.journal.commit()?;
        let start_sequence = from.map_or(0, |(sequence, _)| sequence);
        // A state checkpoint does not contain the history of outstanding learning
        // labels. Reconstruct it from the complete canonical chain before the
        // sink is allowed to append any recovered records.
        let path = &self.path;
        let maximum = self.journal.maximum_record_bytes();
        let open = || Journal::learning_reader(path, maximum, from.is_some());
        let mut audit_reader = open()?;
        let mut audit = Replay::scratch();
        let mut reconstructed = Vec::new();
        let mut cursor_verified = from.is_none();
        if from.is_none() && !pending.is_empty() {
            return Err("learning pending labels lack a durable cursor".into());
        }
        while let Some(row) = audit_reader.next() {
            let row = row?;
            let before = audit.state.clone();
            let event = if before.is_some() {
                Some(unwire(before.as_ref(), &row.payload)?)
            } else {
                None
            };
            audit.visit(&row)?;
            if let (Some(before), Some(event), Some(after)) =
                (before.as_ref(), event.as_ref(), audit.state.as_ref())
            {
                if row.sequence <= start_sequence && !reconstructed.is_empty() {
                    let old_derivation_affected = match event {
                        Event::ClockDiscontinuity { .. } => true,
                        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => {
                            before.source_sequences.get(&frame.source)
                                == after.source_sequences.get(&frame.source)
                                && frame.facts.iter().any(|fact| match fact {
                                    crate::input::Fact::OfficialMark(mark) => {
                                        crate::learning::duplicate_mark_changes_labels(
                                            &reconstructed,
                                            mark,
                                        )
                                    }
                                    _ => false,
                                })
                        }
                        _ => false,
                    };
                    if old_derivation_affected {
                        return Err("learning archive lacks evidence of the markout derivation version; verify or replace the archive using a versioned storage contract".into());
                    }
                }
                let records = crate::learning::records(before, event, after, &mut reconstructed);
                if records
                    .iter()
                    .any(|record| record["kind"] == "learning_gap")
                {
                    return Err(
                        "canonical evidence cannot establish complete learning coverage".into(),
                    );
                }
            }
            if row.sequence == start_sequence {
                let hash: String = audit_reader
                    .head()
                    .1
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                if from.is_some_and(|(_, expected)| expected != hash) {
                    return Err("learning cursor does not belong to the canonical WAL chain".into());
                }
                let mut expected_pending = reconstructed.clone();
                let mut stored_pending = pending.clone();
                expected_pending.sort_by_key(|entry| entry.trade_id);
                stored_pending.sort_by_key(|entry| entry.trade_id);
                if expected_pending != stored_pending {
                    return Err("learning pending labels disagree with canonical WAL".into());
                }
                cursor_verified = true;
            }
        }
        if !cursor_verified || audit_reader.head() != self.journal.head() {
            return Err("learning recovery did not verify the complete canonical WAL".into());
        }
        let mut reader = open()?;
        let mut replay = Replay::scratch();
        let mut verified = from.is_none();
        let mut batch = Vec::new();
        let mut batch_rows = 0usize;
        let mut batch_bytes = 0usize;
        let mut through = None;
        while let Some(row) = reader.next() {
            let row = row?;
            let before = replay.state.clone();
            let event = if row.sequence > start_sequence && before.is_some() {
                Some(unwire(before.as_ref(), &row.payload)?)
            } else {
                None
            };
            replay.visit(&row)?;
            let hash: String = reader.head().1.iter().map(|b| format!("{b:02x}")).collect();
            if row.sequence == start_sequence {
                if from.is_some_and(|(_, expected)| expected != hash) {
                    return Err("learning cursor does not belong to the canonical WAL chain".into());
                }
                verified = true;
            }
            if row.sequence > start_sequence {
                if !verified {
                    return Err("learning cursor missing from retained WAL".into());
                }
                let records = if let (Some(before), Some(event), Some(after)) =
                    (before.as_ref(), event.as_ref(), replay.state.as_ref())
                {
                    crate::learning::records_at(before, event, after, &mut pending, row.sequence)
                } else {
                    Vec::new()
                };
                if records.iter().any(|r| r["kind"] == "learning_gap") {
                    return Err(
                        "canonical evidence cannot establish complete learning coverage".into(),
                    );
                }
                batch_bytes = batch_bytes
                    .checked_add(
                        serde_json::to_vec(&records)
                            .map_err(|e| e.to_string())?
                            .len(),
                    )
                    .ok_or("learning recovery batch overflow")?;
                batch.extend(records);
                batch_rows += 1;
                through = Some((row.sequence, hash));
                if batch_rows >= 256 || batch_bytes >= (1 << 20) {
                    let (sequence, hash) = through.take().unwrap();
                    append(&batch, sequence, &hash)?;
                    batch.clear();
                    batch_rows = 0;
                    batch_bytes = 0;
                }
            }
        }
        if !verified || reader.head() != self.journal.head() {
            return Err("learning recovery did not reach the current canonical WAL head".into());
        }
        if let Some((sequence, hash)) = through {
            append(&batch, sequence, &hash)?;
        }
        self.learning.clear();
        self.learning_complete = true;
        Ok(pending)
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
    /// the chain like any other. Lets a current-format journal, or one whose
    /// segments were put back after archival, be checkpointed and archived.
    pub fn write_checkpoint_offline_report(
        path: &Path,
        max_record: usize,
        through: Option<u64>,
    ) -> Result<OfflineCheckpoint> {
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
            let mut replay = Replay::from(checkpoint)?;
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
        let mut replay = Replay::scratch();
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
        let _ = Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?;
        let gap = crate::journal::gap(path)?;
        let mut report = ChainReport {
            format: "BMMWAL02".into(),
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
                    let mut replay = Replay::from(checkpoint)?;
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
            let mut replay = Replay::scratch();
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
        let work = self.checkpoint_begin()?;
        let written = work.write_with(step);
        match written {
            Ok(file) => self.checkpoint_finish_with(file, u64::MAX, step),
            Err(reason) => {
                self.checkpoint_failed()?;
                Err(reason)
            }
        }
    }
    /// The single writer's part of starting a checkpoint: every accepted
    /// record is made durable and the state at the chain head is taken (a
    /// structural copy). Encoding and writing it (`CheckpointWork::write`)
    /// can then run on another thread while the writer goes on; the writer
    /// completes it with `checkpoint_finish`, or `checkpoint_failed`. One
    /// checkpoint at a time: the caller begins the next only after it has
    /// finished or failed this one.
    pub fn checkpoint_begin(&mut self) -> Result<CheckpointWork> {
        self.journal.commit()?;
        let (next, hash) = self.journal.head();
        // A failed attempt waits one interval before the next.
        self.since = (next, self.journal.appended_bytes());
        let sequence = next.checked_sub(1).ok_or("empty core journal")?;
        // This engine holds the writer lock: no checkpoint of its own is in
        // progress, and an offline writer's temporary file is locked.
        let removed_temporaries = crate::checkpoint::remove_stale_temporaries(&self.path)?;
        Ok(CheckpointWork {
            state: self.state.clone(),
            sequence,
            hash,
            journal: self.path.clone(),
            maximum_bytes: self.checkpoints.map(|policy| policy.maximum_bytes),
            removed_temporaries,
        })
    }
    /// After `CheckpointWork::write` failed: the bytes of whatever it left
    /// are accounted for; nothing else changes.
    pub fn checkpoint_failed(&mut self) -> Result<()> {
        self.update_companion_bytes()
    }
    /// The single writer's part of completing a checkpoint that has been
    /// written: it becomes a verified checkpoint of this chain, checkpoints
    /// beyond the retained ones are dropped and the core journal segments
    /// the oldest retained one covers are archived. Without a checkpoint
    /// policy nothing is retired.
    pub fn checkpoint_finish(&mut self, file: CheckpointFile) -> Result<CheckpointReport> {
        self.checkpoint_finish_through(file, u64::MAX)
    }
    /// Keep all records after the slowest durable external consumer.
    pub fn checkpoint_finish_through(&mut self, file: CheckpointFile, archive_through: u64) -> Result<CheckpointReport> {
        self.checkpoint_finish_with(file, archive_through, &mut |_| Ok(()))
    }
    fn checkpoint_finish_with(
        &mut self,
        file: CheckpointFile,
        archive_through: u64,
        step: &mut dyn FnMut(crate::checkpoint::Step) -> Result<()>,
    ) -> Result<CheckpointReport> {
        use crate::checkpoint::{self, Step};
        let CheckpointFile {
            sequence,
            path,
            bytes,
            removed_temporaries,
        } = file;
        let retained = self.checkpoints.map(|p| p.retained);
        self.update_companion_bytes()?;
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
                bytes,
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
            self.journal.archive_through(oldest.min(archive_through))
        } else {
            Ok(Vec::new())
        };
        let archive_notes = self.journal.take_archive_notes();
        let archived = archived?;
        step(Step::Archived)?;
        Ok(CheckpointReport {
            sequence,
            path,
            bytes,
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
    #[cfg(unix)]
    pub fn allow_journal_reader_group(&mut self) -> Result<()> { self.journal.allow_reader_group() }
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
    /// Durably read and deterministically replay the Core journal, visiting
    /// every event after `sequence` with the exact state immediately before
    /// and after it. Statistical recovery uses this instead of treating the
    /// current snapshot as proof that intervening observations were consumed.
    /// If archived records make a full replay impossible, recovery fails
    /// closed; callers may restore the archive and retry.
    /// Replaces the installed model by `artifact` with a historical refilter
    /// the kernel computes itself (final design §7.6): the new model starts
    /// from `initial` at the current model's prior (the same received
    /// observation) and every journaled observation and actual action after it
    /// is re-applied. Earlier replacements are lineage metadata, never priors:
    /// their original history is re-filtered under the candidate. Each recorded
    /// action must instantiate to identical commands. Contract changes, gaps,
    /// unsupported observations and query semantics are refused. T/g and risk
    /// resources cannot change through this operation. Atomic and journaled.
    pub fn replace_model_refiltered(
        &mut self,
        artifact: crate::joint::qvi_runtime::Artifact,
        initial: crate::joint::qvi::State,
        flow_id: String,
        now_ns: u64,
        support: &crate::contracts::SupportDomain,
        maximum_market_age_ns: u64,
    ) -> Result<u64> {
        let mut refilter = Refilter::new(
            artifact,
            initial,
            flow_id,
            support.clone(),
            maximum_market_age_ns,
            u64::MAX,
        )?;
        self.check_refilter_candidate(&refilter)?;
        self.visit_history_after(1, |sequence, before, event, after| {
            refilter.visit(sequence, before, event, after)
        })?;
        self.commit_refilter(refilter, now_ns)
    }
    /// The candidate of a refilter must be valid for this contract and share
    /// the installed lineage's fixed time origin; an unavailable model is
    /// retired, not replaced.
    fn check_refilter_candidate(&self, refilter: &Refilter) -> Result<()> {
        refilter.artifact.validate()?;
        refilter
            .support
            .validate_release(&refilter.artifact, Some(&self.state.config.contract))?;
        self.state.check_model_available()?;
        let current = self
            .state
            .continuous
            .as_ref()
            .ok_or("no installed model to replace")?;
        if refilter.artifact.time_origin_ns != current.time_origin_ns {
            return Err("refilter must retain the installation lineage's fixed time origin".into());
        }
        Ok(())
    }
    /// Read-only refilter of a candidate over the committed journal through
    /// an exact cut (record sequence and chain hash), for a worker outside
    /// the single writer. It changes nothing; the writer later continues the
    /// same `Refilter` over the records committed after the cut
    /// (`take_history_tap`) and installs it with `replace_model_prepared`.
    pub fn refilter_through(
        path: &Path,
        max_record: usize,
        cut: (u64, [u8; 32]),
        refilter: &mut Refilter,
    ) -> Result<()> {
        Self::inspect_history_through(path, max_record, cut.0, cut.1, |sequence, before, event, after| {
            refilter.visit(sequence, before, event, after)
        })?;
        if refilter.last_sequence != cut.0 {
            return Err("refilter did not reach its journal cut".into());
        }
        Ok(())
    }
    /// Installs a candidate whose refilter was computed outside the writer
    /// and continued here over every record committed since: atomic and
    /// journaled exactly as `replace_model_refiltered`, without replaying the
    /// journal on the single writer.
    pub fn replace_model_prepared(&mut self, refilter: Refilter, now_ns: u64) -> Result<u64> {
        self.check_refilter_candidate(&refilter)?;
        if refilter.last_sequence != self.journal_cut()?.0 {
            return Err("prepared refilter does not cover the committed journal head".into());
        }
        self.commit_refilter(refilter, now_ns)
    }
    /// Last committed record and its hash (inclusive replay boundary).
    pub fn journal_cut(&mut self) -> Result<(u64, [u8; 32])> {
        self.journal.commit()?;
        let (next, hash) = self.journal.head();
        let sequence = next.checked_sub(1).filter(|sequence| *sequence > 0)
            .ok_or("canonical WAL has no committed record")?;
        Ok((sequence, hash))
    }
    /// Starts retaining every record committed from now on, with the state
    /// before and after it, up to `capacity` records; returns the durable
    /// journal cut the retained records follow. Volatile and outside the
    /// state: it only lets a prepared refilter catch up without a replay.
    pub fn start_history_tap(&mut self, capacity: usize) -> Result<(u64, [u8; 32])> {
        let cut = self.journal_cut()?;
        self.history_tap = Some(HistoryTap {
            capacity,
            records: Vec::new(),
            overflowed: false,
        });
        Ok(cut)
    }
    /// The records retained since the last call, and whether any was lost to
    /// the capacity (the catch-up is then impossible and must be abandoned).
    pub fn take_history_tap(&mut self) -> (Vec<HistoryRecord>, bool) {
        match &mut self.history_tap {
            Some(tap) => (std::mem::take(&mut tap.records), tap.overflowed),
            None => (Vec::new(), true),
        }
    }
    pub fn stop_history_tap(&mut self) {
        self.history_tap = None;
    }
    fn commit_refilter(&mut self, refilter: Refilter, now_ns: u64) -> Result<u64> {
        let current = self
            .state
            .continuous
            .clone()
            .ok_or("no installed model to replace")?;
        let Refilter {
            artifact,
            initial,
            support,
            maximum_market_age_ns,
            base,
            filter: scratch,
            last_sequence,
            evidence_records,
            ..
        } = refilter;
        let support = &support;
        let (base_sequence, received) =
            base.ok_or("the installed model has no recorded prior to refilter from")?;
        let evidence_hash = crate::joint::controller::fingerprint(&(base_sequence, &received))?;
        let mut filter = scratch.ok_or("refilter produced no state")?;
        let sources = filter
            .continuous_sources
            .as_ref()
            .ok_or("refilter lacks sources")?;
        if sources.source_sequences != self.state.source_sequences
            || sources.public_sources != self.state.public_sources
        {
            return Err("refilter has not consumed every current canonical source".into());
        }
        let current_received = crate::contracts::delivered(
            &self.state,
            artifact.time_origin_ns,
            now_ns,
            support,
            maximum_market_age_ns,
        )?;
        let mut context = self.state.clone();
        context.continuous = filter.continuous.clone();
        context.continuous_state = filter.continuous_state.clone();
        context.continuous_joint = filter.continuous_joint.clone();
        context.continuous_time = filter.continuous_time;
        context.continuous_flow = filter.continuous_flow.clone();
        context.continuous_batch_time = filter.continuous_batch_time;
        context.continuous_likelihood = filter.continuous_likelihood.clone();
        context.continuous_resources = filter.continuous_resources.clone();
        if filter
            .continuous_time
            .is_some_and(|t| t < current_received.time)
        {
            let flow_id = filter
                .continuous_flow
                .clone()
                .ok_or("refilter lost its flow")?;
            if context.continuous_joint.is_some() {
                context.apply_joint_evidence(
                    &crate::input::JointFrame {
                        observation: crate::joint::belief_qvi::JointObservation::NoMessage {
                            receive_ns: now_ns,
                            coverage_complete: context.system_health.as_ref().is_some_and(|h| {
                                h.book.is_healthy(now_ns)
                                    && h.trade.is_healthy(now_ns)
                                    && (context.orders.values().all(|o| o.order.terminal)
                                        || h.private.is_healthy(now_ns))
                            }),
                        },
                        flow_id,
                        support: support.clone(),
                        maximum_market_age_ns,
                    },
                    now_ns,
                )?;
            } else {
                return Err("refilter lost its joint posterior".into());
            }
            filter = context;
        }
        let refiltered = Refiltered {
            joint: filter.continuous_joint.clone(),
            information: filter
                .continuous_state
                .clone()
                .ok_or("refilter lost its posterior")?,
            model_time: filter.continuous_time.ok_or("refilter lost its time")?,
            flow: filter
                .continuous_flow
                .clone()
                .ok_or("refilter lost its flow")?,
            base_sequence,
            last_sequence,
            evidence_records,
            received: Box::new(current_received),
            filtered_sources: FilteredSources {
                core_sequence: self.state.sequence,
                source_sequences: self.state.source_sequences.clone(),
                public_sources: self.state.public_sources.clone(),
            },
            batch_time: filter.continuous_batch_time,
            likelihood: filter.continuous_likelihood.clone(),
        };
        // The refilter compiles the frontier rows its history reached
        // (`State::with_frontier_rows`): install that same release, grown,
        // so the refiltered posterior's states are all compiled rows.
        let artifact = match filter.continuous.as_deref() {
            Some(grown) if grown.lineage.is_some() => {
                if grown.identity()? != artifact.identity()? {
                    return Err("refilter grew another release".into());
                }
                grown.clone()
            }
            _ => artifact,
        };
        self.commit(Event::ReplaceObservedModel {
            artifact: Box::new(artifact),
            initial: Box::new(initial),
            received: Box::new(received),
            previous_artifact_hash: current.identity()?.0,
            previous_posterior_hash: crate::joint::controller::fingerprint(&(
                &self.state.continuous_state,
                &self.state.continuous_joint,
            ))?,
            source_watermarks_hash: crate::joint::controller::fingerprint(
                &self.state.source_sequences,
            )?,
            migration: BeliefMigration::HistoricalRefilter,
            evidence_hash,
            expected_sequence: self.state.sequence,
            now_ns,
            refiltered: Box::new(refiltered),
        })
    }
    /// Visit records strictly after an exact committed State boundary. State
    /// sequences include nested facts; WAL sequences count outer records.
    /// An internal fact boundary must never be rounded to a nearby record.
    pub fn visit_state_history_after<F>(
        &mut self,
        state_sequence: u64,
        mut visit: F,
    ) -> Result<State>
    where
        F: FnMut(u64, &State, &Event, &State) -> Result<()>,
    {
        self.journal.commit()?;
        let mut replay = Replay::scratch();
        if let Some(gap) = crate::journal::gap(&self.path)? {
            let mut selected = None;
            for (_, path) in crate::checkpoint::list(&self.path)? {
                let Ok(checkpoint) = crate::checkpoint::load_checked(&path) else {
                    continue;
                };
                if checkpoint.state.sequence > state_sequence {
                    continue;
                }
                // Verify the checkpoint against the entire retained chain
                // before exposing any history to the statistical consumer.
                let mut proof = Replay::from(checkpoint.clone())?;
                if let Ok((_, sequence, hash)) = replay_through(
                    &self.path,
                    self.journal.maximum_record_bytes(),
                    &mut proof,
                    None,
                ) {
                    if (
                        sequence.checked_add(1).ok_or("journal sequence overflow")?,
                        hash,
                    ) == self.journal.head()
                    {
                        selected = Some(checkpoint);
                        break;
                    }
                }
            }
            replay = Replay::from(selected.ok_or_else(|| {
                format!(
                    "statistical history unavailable before State boundary {state_sequence}: {}",
                    gap.describe(&self.path)
                )
            })?)?;
        }
        let mut reader = Journal::reader(&self.path, self.journal.maximum_record_bytes())?;
        let mut base = replay
            .state
            .as_ref()
            .filter(|state| state.sequence == state_sequence)
            .cloned();
        for row in reader.by_ref() {
            let row = row?;
            if replay
                .base
                .is_some_and(|(sequence, _)| row.sequence <= sequence)
            {
                replay.visit(&row)?;
                continue;
            }
            let before = replay.state.clone();
            let event = unwire(replay.state.as_ref(), &row.payload)?;
            replay.visit(&row)?;
            let after = replay
                .state
                .as_ref()
                .ok_or("core journal missing initialization")?;
            if base.is_some() {
                visit(
                    row.sequence,
                    before.as_ref().ok_or("history missing prior state")?,
                    &event,
                    after,
                )?;
            } else if after.sequence == state_sequence {
                base = Some(after.clone());
            } else if after.sequence > state_sequence {
                return Err(format!(
                    "statistical State boundary {state_sequence} is not a committed WAL boundary"
                ));
            }
        }
        if reader.head() != self.journal.head() {
            return Err("statistical history did not reach the committed WAL head".into());
        }
        replay.finish(reader.head())?;
        base.ok_or_else(|| format!("statistical State boundary {state_sequence} not retained"))
    }
    pub fn visit_history_after<F>(&mut self, sequence: u64, mut visit: F) -> Result<State>
    where
        F: FnMut(u64, &State, &Event, &State) -> Result<()>,
    {
        self.journal.commit()?;
        if let Some(gap) = crate::journal::gap(&self.path)? {
            return Err(format!(
                "statistical history unavailable: {}",
                gap.describe(&self.path)
            ));
        }
        let mut reader = Journal::reader(&self.path, self.journal.maximum_record_bytes())?;
        let mut replay = Replay::scratch();
        let mut base = None;
        for row in reader.by_ref() {
            let row = row?;
            let before = replay.state.clone();
            let event = unwire(replay.state.as_ref(), &row.payload)?;
            replay.visit(&row)?;
            let after = replay
                .state
                .as_ref()
                .ok_or("core journal missing initialization")?;
            if row.sequence == sequence {
                base = Some(after.clone());
            } else if row.sequence > sequence {
                let before = before
                    .as_ref()
                    .ok_or("history visit begins before initialization")?;
                visit(row.sequence, before, &event, after)?;
            }
        }
        if reader.head() != self.journal.head() {
            return Err("statistical history did not reach the committed WAL head".into());
        }
        replay.finish(reader.head())?;
        base.ok_or_else(|| format!("statistical base record {sequence} not retained"))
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
                | Event::FundingForecast(_)
                | Event::ReferencePrice(_)
                | Event::PublicTrade(_)
                | Event::HistoricalPublicTrade(_)
                | Event::Ticker(_)
                | Event::BookSnapshot(_)
                | Event::BookDelta(_)
                | Event::HealthSystem { .. } => true,
                // Account-query bookkeeping (recovery reads): reads cannot
                // change venue state, a restarted budget is not ready until
                // its windows roll over (`RequestBudget::after_restart`), and
                // a query worker is started only after its attempt is
                // durable (`service::AsyncReads::launch`). Every later send's
                // durable attempt, and every reconciliation, commits them
                // first. Throttles and deadman records stay durable at once.
                Event::ServiceAttempt(attempt) => attempt.kind.is_query(),
                Event::ServiceResponse { id, .. } | Event::ServiceResult { id, .. } => self
                    .state
                    .services
                    .get(id)
                    .is_some_and(|r| r.attempt.kind.is_query()),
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
                        Fact::PublicObservation(_)
                            | Fact::FundingForecast(_)
                            | Fact::OfficialMark(_)
                            | Fact::ReferencePrice(_)
                            | Fact::PublicTrade(_)
                            | Fact::HistoricalPublicTrade(_)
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
            | Event::ReactivateContinuous { .. }
            | Event::ReplaceObservedModel { .. }
            | Event::ObservedPrior { .. } => Class::Risk,
            // Removes model state only: it must commit when risk is refused.
            Event::RetireContinuous { .. } => Class::Safety,
            Event::ClearTrip { reason, .. } if reason == WAL_BUDGET_HALT => Class::Risk,
            Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } if public(frame) => {
                Class::Routine
            }
            Event::OfficialMark(_)
            | Event::FundingForecast(_)
            | Event::ReferencePrice(_)
            | Event::PublicTrade(_)
            | Event::HistoricalPublicTrade(_)
            | Event::Ticker(_)
            | Event::BookSnapshot(_)
            | Event::BookDelta(_) => Class::Routine,
            _ => Class::Safety,
        }
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        if matches!(&event, Event::ReplaceObservedModel { .. }) {
            return Err("model replacement must be computed by replace_model_refiltered".into());
        }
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
        check_refilter_boundary(&event, self.journal.head().0)?;
        let mut next = self.state.clone();
        next.apply_inner(&event)?;
        let class = self.journal_class(&event);
        let payload = wire(Some(&self.state), &event)?;
        let sequence = if self.deferrable(&event) {
            self.journal.append_deferred(&payload, class)?
        } else {
            self.journal.append_class(&payload, class)?
        };
        // Keep the committed account fact even if the evidence outbox is
        // exhausted. A separate durable halt makes any omitted learning
        // records explicit and stops new risk while protection can continue.
        let records = crate::learning::records_remembering(
            &self.state,
            &event,
            &next,
            &mut self.markouts,
            sequence,
            Some(&mut self.predictor),
        );
        let capacity = LEARNING_OUTBOX.saturating_sub(self.learning.len());
        let evidence_gap =
            records.len() > capacity || records.iter().any(|r| r["kind"] == "learning_gap");
        self.learning_complete &= !evidence_gap;
        self.learning.extend(records.into_iter().take(capacity));
        if let Some(tap) = self.history_tap.as_mut()
            && !tap.overflowed && tap.records.len() < tap.capacity
        {
            let before = std::mem::replace(&mut self.state, next.clone());
            tap.records.push((sequence, before, event, next));
        } else {
            if let Some(tap) = self.history_tap.as_mut() {
                tap.overflowed = true;
            }
            self.state = next;
        }
        if evidence_gap && !self.state.halted.contains(LEARNING_EVIDENCE_HALT) {
            self.commit(Event::Trip {
                reason: LEARNING_EVIDENCE_HALT.into(),
            })?;
        }
        Ok(sequence)
    }
    /// Commands handed to the venue since this process started.
    pub fn taken_commands(&self) -> u64 {
        self.taken_commands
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
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(self.state.commands[&command_id].command.clone())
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
    pub fn retire_continuous(&mut self, reason: &str, now_ns: u64) -> Result<u64> {
        self.apply(Event::RetireContinuous {
            reason: reason.into(),
            now_ns,
        })
    }
    /// Journals the compilation of the frontier states the installed
    /// kernel's last solves reached (`JointLaw::take_frontier_demand`).
    /// Whether rows were compiled: the solve that reached them must run
    /// again, since it omitted every action whose outcome reached them.
    fn extend_demanded_frontier(&mut self) -> Result<bool> {
        let Some(artifact) = self.state.continuous.as_ref() else {
            return Ok(false);
        };
        let frontier = artifact.joint.law.take_frontier_demand();
        if frontier.is_empty() {
            return Ok(false);
        }
        self.apply(Event::ExtendContinuous { frontier })?;
        Ok(true)
    }
    /// Journals the eviction of compiled rows beyond the release's compute
    /// budget (`Artifact::compiled_row_budget`): the rows the live posterior
    /// does not occupy, highest addresses (latest compiled) first, until the
    /// compiled rows are back within the budget.
    fn evict_cold_rows(&mut self) -> Result<()> {
        let Some(artifact) = self.state.continuous.as_ref() else {
            return Ok(());
        };
        let Some(budget) = artifact.compiled_row_budget() else {
            return Ok(());
        };
        let excess = artifact.compiled_rows().saturating_sub(budget);
        if excess == 0 {
            return Ok(());
        }
        let law = &artifact.joint.law;
        // Kept: every state the posterior occupies, and every source state
        // of a still-pending notification (its row resolves the delivery).
        let mut occupied = std::collections::BTreeSet::new();
        if let Some(posterior) = &self.state.continuous_joint {
            occupied.insert(posterior.known_mode);
            for branch in &posterior.branches {
                occupied.insert(branch.state.mode);
                for pending in &branch.pending {
                    occupied.insert(law.resolve_event(&pending.event)?.0);
                }
            }
        }
        let states: Vec<usize> = (0..law.catalog.len())
            .rev()
            .filter(|mode| !law.is_frontier(*mode) && !occupied.contains(mode))
            .take(excess)
            .collect();
        if states.is_empty() {
            return Ok(());
        }
        self.apply(Event::EvictContinuous { states })?;
        Ok(())
    }
    /// Runs a decision solve until it reaches no uncompiled state. Each
    /// round compiles at least one row of a bounded catalog; the capacity
    /// ends it with a compute deadline.
    fn solve_compiling_frontier<T>(
        &mut self,
        mut solve: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        // Eviction advances the WAL sequence. Take the solve snapshot after it.
        self.evict_cold_rows()?;
        if let Some(artifact) = self.state.continuous.as_ref() {
            // Demand left by evidence steps was compiled where it arose.
            artifact.joint.law.take_frontier_demand();
        }
        // One deadline for the whole decision, every retry included: the
        // earliest review the release can choose (`minimum_review_seconds`).
        // Past it the last solve's result stands; the rows its demand
        // compiled stay for the next decision.
        let started = std::time::Instant::now();
        let deadline = self
            .state
            .continuous
            .as_ref()
            .map(|a| a.joint.rooted_window.minimum_review_seconds)
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(std::time::Duration::from_secs_f64);
        // The whole decision's wall clock: its information is stale after
        // the release's longest review interval, so no part of it may run
        // longer (a 100 s decision on the single writer stopped the live
        // Trader on ingress overload). Past it every remaining expansion is
        // a compute deadline: the solve keeps what it completed.
        let wall = self
            .state
            .continuous
            .as_ref()
            .map(|a| a.maximum_review_seconds)
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(|s| started + std::time::Duration::from_secs_f64(s));
        crate::joint::qvi::set_decision_deadline(wall);
        let result = loop {
            let result = solve(self);
            // Frontier expansion serves the next attempt. Do not start it
            // on the writer when this decision can no longer retry.
            if deadline.is_some_and(|d| started.elapsed() >= d)
                || wall.is_some_and(|d| std::time::Instant::now() >= d)
            {
                break result;
            }
            match self.extend_demanded_frontier() {
                Ok(true) if deadline.is_none_or(|d| started.elapsed() < d)
                    && wall.is_none_or(|d| std::time::Instant::now() < d) => continue,
                Ok(true) => break Err(format!(
                    "{}: frontier changed after the final solve",
                    crate::joint::qvi::COMPUTE_DEADLINE
                )),
                Ok(false) => break result,
                Err(reason) if crate::joint::qvi::compute_deadline(&reason) => break result,
                Err(reason) => {
                    crate::joint::qvi::set_decision_deadline(None);
                    return Err(reason);
                }
            }
        };
        crate::joint::qvi::set_decision_deadline(None);
        result
    }
    pub fn decide_continuous(
        &mut self,
        delivered: Delivered,
        now_ns: u64,
    ) -> Result<crate::joint::qvi_runtime::Proposal> {
        let result = (|| -> Result<crate::joint::qvi_runtime::Proposal> {
            let proposal = self.solve_compiling_frontier(|engine| {
                let state = engine.state.clone();
                engine
                    .state
                    .continuous
                    .as_ref()
                    .ok_or("continuous value artifact missing")?
                    .propose(&state, &delivered, now_ns)
            })?;
            self.apply(Event::ContinuousDecision {
                proposal: Box::new(proposal.clone()),
                delivered: delivered.clone(),
            })?;
            Ok(proposal)
        })();
        if let Err(reason) = &result
            && crate::joint::qvi::compute_deadline(reason)
        {
            self.apply(Event::ContinuousComputeDeadline { delivered, now_ns })?;
        }
        result
    }
    /// Evaluate the live-account candidate. Budget exhaustion durably revokes
    /// dispatch authorization and requests protective cancellation. A computed
    /// refusal is recorded with [`Engine::record_continuous_assessment`].
    pub fn assess_continuous(
        &mut self,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<crate::joint::qvi_runtime::Proposal> {
        self.state.check_delivered(delivered, now_ns)?;
        let result = self.solve_compiling_frontier(|engine| {
            let state = engine.state.clone();
            engine
                .state
                .continuous
                .as_ref()
                .ok_or("continuous value artifact missing")?
                .assess(&state, delivered, now_ns)
        });
        if let Err(reason) = &result
            && crate::joint::qvi::compute_deadline(reason)
        {
            self.apply(Event::ContinuousComputeDeadline {
                delivered: delivered.clone(),
                now_ns,
            })?;
        }
        result
    }
    /// Persist the configured fallback before any proposal can bind to it.
    pub fn configure_feedback_protection(&mut self, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        if self.state.feedback_cancel_ttl_ns != cancel_ttl_ns {
            self.apply(Event::FeedbackProtectionConfigured { cancel_ttl_ns, now_ns })?;
        }
        Ok(())
    }
    /// Persist protection before preparing cancellations. The scheduler retains
    /// this obligation while unresolved commands are awaiting venue evidence.
    pub fn prepare_protective_cancels(&mut self, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        self.configure_feedback_protection(cancel_ttl_ns, now_ns)?;
        if self.state.protective_cancel_ttl_ns != Some(cancel_ttl_ns)
            || self.state.last_continuous.is_some()
        {
            self.apply(Event::ProtectiveCancelRequested {
                cancel_ttl_ns,
                now_ns,
            })?;
        }
        let id = self
            .state
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        if let Work::ProtectiveCancel { plan, expires_ns } = self.next_work(now_ns, id)? {
            self.apply(Event::Prepare {
                plan,
                now_ns,
                expires_ns,
            })?;
        }
        Ok(())
    }
    /// Commit an admitted assessment through the normal WAL decision checks.
    pub fn commit_assessed_decision(
        &mut self,
        proposal: crate::joint::qvi_runtime::Proposal,
        delivered: Delivered,
    ) -> Result<()> {
        let now_ns = proposal.now_ns;
        if !proposal.readiness.admits_send() {
            return Err("refused assessment cannot prepare a decision".into());
        }
        if proposal.engine_sequence != self.state.sequence {
            self.decide_continuous(delivered, now_ns)?;
            return Ok(());
        }
        let result = self.apply(Event::ContinuousDecision {
            proposal: Box::new(proposal),
            delivered: delivered.clone(),
        });
        if let Err(reason) = &result
            && crate::joint::qvi::compute_deadline(reason)
        {
            self.apply(Event::ContinuousComputeDeadline { delivered, now_ns })?;
        }
        result.map(|_| ())
    }
    pub fn record_continuous_assessment(
        &mut self,
        proposal: crate::joint::qvi_runtime::Proposal,
        delivered: Delivered,
    ) -> Result<u64> {
        let now_ns = proposal.now_ns;
        let result = self.apply(Event::ContinuousAssessment {
            proposal: Box::new(proposal),
            delivered: delivered.clone(),
        });
        if let Err(reason) = &result
            && crate::joint::qvi::compute_deadline(reason)
        {
            self.apply(Event::ContinuousComputeDeadline { delivered, now_ns })?;
        }
        result
    }
    /// Compute a released-policy proposal from the current public information
    /// state without applying an action or touching command/order state.
    /// The returned plan is diagnostic only and is never journaled as a send.
    /// Frontier states the solve reaches are compiled and journaled first
    /// (`Event::ExtendContinuous`), so the proposal is solved on the
    /// release's whole kernel as far as it reaches.
    pub fn observe_continuous(
        &mut self,
        delivered: Delivered,
        now_ns: u64,
    ) -> Result<crate::joint::qvi_runtime::Proposal> {
        self.state.check_delivered(&delivered, now_ns)?;
        self.solve_compiling_frontier(|engine| {
            engine
                .state
                .continuous
                .as_ref()
                .ok_or("continuous value artifact missing")?
                .propose_observation(&engine.state, &delivered, now_ns)
        })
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
    /// repair a tail or append the restart event. Under
    /// `TailPolicy::RepairTorn` an incomplete final record ends the read (the
    /// state is that of the last complete record) instead of refusing, so
    /// the identity check does not block the repair the operator configured;
    /// the file is not modified either way.
    pub fn inspect_state(path: &Path, max_record: usize, policy: TailPolicy) -> Result<State> {
        let mut last_refusal = None;
        for (_, candidate) in crate::checkpoint::list(path)? {
            let checkpoint = match crate::checkpoint::load_checked(&candidate) {
                Ok(checkpoint) => checkpoint,
                Err(reason) => {
                    last_refusal = Some(reason.to_string());
                    continue;
                }
            };
            let mut reader = Journal::reader_with_policy(path, max_record, policy)?;
            let mut replay = Replay::from(checkpoint)?;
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

        let mut reader = Journal::reader_with_policy(path, max_record, policy)?;
        let mut replay = Replay::scratch();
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
    /// Read-only causal traversal of a complete Core WAL. Unlike `resume`,
    /// this never takes a writer lock, repairs a tail, appends `Restart`, or
    /// trusts a snapshot in place of the intervening events. The callback is
    /// invoked for every event after `Initialize`, with the exact state
    /// immediately before and after that event.
    ///
    /// Offline statistical evidence must fail closed when an archived segment
    /// is absent: a current snapshot cannot prove order survival, censoring,
    /// notification latency, or the absence of fills in the missing interval.
    pub fn inspect_history<F>(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        mut visit: F,
    ) -> Result<State>
    where
        F: FnMut(u64, &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_to(path, max_record, policy, None, &mut None, |s, _, _, b, e, a| visit(s, b, e, a))
    }
    /// Inspect the same Core event path through an exact durable chain cut.
    /// The cutoff record is validated and applied, but no subsequent frame is
    /// decoded. A later append or incomplete tail cannot change this result.
    /// This authenticates the supplied prefix; it says nothing about its tail.
    pub fn inspect_history_through<F>(
        path: &Path,
        max_record: usize,
        sequence: u64,
        chain_hash: [u8; 32],
        mut visit: F,
    ) -> Result<State>
    where
        F: FnMut(u64, &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_through_hashed(path, max_record, sequence, chain_hash, |s, _, b, e, a| visit(s, b, e, a))
    }
    /// Includes the verified chain hash of each visited record in the same pass.
    pub fn inspect_history_through_hashed<F>(path: &Path, max_record: usize, sequence: u64, chain_hash: [u8; 32], visit: F) -> Result<State>
    where F: FnMut(u64, [u8; 32], &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_through_position(path, max_record, sequence, chain_hash, &mut None, visit)
    }
    /// Capture the physical position of the verified cutoff on the initial pass.
    pub fn inspect_history_through_position<F>(path: &Path, max_record: usize, sequence: u64,
        chain_hash: [u8; 32], position: &mut Option<crate::journal::ReadPosition>, visit: F,
    ) -> Result<State>
    where F: FnMut(u64, [u8; 32], &State, &Event, &State) -> Result<()>,
    {
        let mut visit = visit;
        Self::inspect_history_through_bookmarks(path, max_record, sequence, chain_hash, position,
            |seq, hash, _, before, event, after| visit(seq, hash, before, event, after))
    }
    /// Emit the verified physical boundary of each record alongside its chain hash.
    pub fn inspect_history_through_bookmarks<F>(path: &Path, max_record: usize, sequence: u64,
        chain_hash: [u8; 32], position: &mut Option<crate::journal::ReadPosition>, visit: F,
    ) -> Result<State>
    where F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &State, &Event, &State) -> Result<()>,
    {
        if sequence == 0 {
            return Err("causal history cut precedes Core initialization".into());
        }
        Self::inspect_history_to(
            path,
            max_record,
            TailPolicy::Strict,
            Some((sequence, chain_hash)),
            position,
            visit,
        )
    }
    fn inspect_history_to<F>(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        cut: Option<(u64, [u8; 32])>,
        position: &mut Option<crate::journal::ReadPosition>,
        mut visit: F,
    ) -> Result<State>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &State, &Event, &State) -> Result<()>,
    {
        if let Some(gap) = crate::journal::gap(path)? {
            return Err(format!(
                "causal history unavailable: {}",
                gap.describe(path)
            ));
        }
        let mut reader = Journal::reader_with_policy(path, max_record, policy)?;
        let mut replay = Replay::scratch();
        while let Some(row) = reader.next() {
            let row = row?;
            let before = replay.state.clone();
            // Decoded once: the visitor and the replay read the same event.
            let event = unwire(replay.state.as_ref(), &row.payload)?;
            replay.visit_decoded(&row, &event)?;
            let after = replay
                .state
                .as_ref()
                .ok_or("core journal missing initialization")?;
            if let Some(before) = before.as_ref() {
                visit(row.sequence, reader.head().1, reader.position(), before, &event, after)?;
            }
            if let Some((sequence, expected_hash)) = cut
                && row.sequence == sequence
            {
                if reader.head().1 != expected_hash {
                    return Err("causal history cut belongs to a different Core WAL chain".into());
                }
                let (state, _) = replay.finish(reader.head())?;
                *position = Some(reader.position());
                return Ok(state);
            }
        }
        if cut.is_some() {
            return Err("causal history cut is not retained in the Core WAL".into());
        }
        replay.finish(reader.head()).map(|(state, _)| state)
    }
    /// Read-only continuation of committed history from a known state.
    /// `state` is the kernel state after record `after.0`, whose frame hash is
    /// `after.1`; every later durable record through `through` (inclusive) is
    /// applied to it and shown to `visit` with the states around it. The
    /// first record read must continue that exact chain. A record that is not
    /// on disk yet (accepted by the writer but not flushed), or one already
    /// archived, is an error: nothing is skipped or invented, and the caller
    /// may try again once the writer has committed. An incomplete final frame
    /// still being written ends the read and is never modified. Returns the
    /// state after `through` and the chain hash there.
    pub fn inspect_history_after<F>(
        path: &Path,
        max_record: usize,
        state: State,
        after: (u64, [u8; 32]),
        through: u64,
        mut visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_after_hashed(path, max_record, state, after, through,
            |sequence, _, before, event, current| visit(sequence, before, event, current))
    }
    /// As `inspect_history_after`, with the verified hash of each visited row.
    pub fn inspect_history_after_hashed<F>(
        path: &Path,
        max_record: usize,
        state: State,
        after: (u64, [u8; 32]),
        through: u64,
        visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, [u8; 32], &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_after_position(path, max_record, state, after, through, &mut None, visit)
    }
    /// Resume a consumer from its physical frame boundary and update that
    /// position only after the requested logical cut has been reached.
    pub fn inspect_history_after_position<F>(
        path: &Path,
        max_record: usize,
        state: State,
        after: (u64, [u8; 32]),
        through: u64,
        position: &mut Option<crate::journal::ReadPosition>,
        mut visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, [u8; 32], &State, &Event, &State) -> Result<()>,
    {
        Self::inspect_history_after_bookmarks(path, max_record, state, after, through, position,
            |seq, hash, _, before, event, after| visit(seq, hash, before, event, after))
    }
    /// Resume from a verified cut and expose each successor's physical boundary.
    pub fn inspect_history_after_bookmarks<F>(
        path: &Path,
        max_record: usize,
        state: State,
        after: (u64, [u8; 32]),
        through: u64,
        position: &mut Option<crate::journal::ReadPosition>,
        mut visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &State, &Event, &State) -> Result<()>,
    {
        if through < after.0 {
            return Err("requested WAL cut precedes the supplied replay state".into());
        }
        if through == after.0 {
            return Ok((state, after.1));
        }
        let mut replay = Replay {
            base: Some(after),
            state: Some(state),
            expected: after.0.checked_add(1).ok_or("journal sequence overflow")?,
            linked: false,
            replayed: 0,
            mismatch: None,
            target: false,
        };
        let mut reader = Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?;
        if let Some(saved) = *position {
            reader.seek_after(saved, after)?;
        }
        while let Some(row) = reader.next() {
            let row = row?;
            if replay.covers(row.sequence) {
                continue;
            }
            if row.sequence > through {
                break;
            }
            let before = replay.state.clone().ok_or("history continuation has no state")?;
            let event = unwire(Some(&before), &row.payload)?;
            replay.visit_decoded(&row, &event)?;
            let current = replay
                .state
                .as_ref()
                .ok_or("history continuation has no state")?;
            visit(row.sequence, reader.head().1, reader.position(), &before, &event, current)?;
            if row.sequence == through {
                // The chain hash after `through`, for a caller that holds
                // the cut it asked for.
                *position = Some(reader.position());
                let head = reader.head().1;
                return replay
                    .state
                    .take()
                    .map(|state| (state, head))
                    .ok_or_else(|| "history continuation has no state".into());
            }
        }
        Err(format!(
            "committed history through record {through} is not on disk yet or no longer retained"
        ))
    }
    /// The chain head after the last accepted record (its next sequence and
    /// frame hash), whether or not that record has been flushed.
    pub fn chain_head(&self) -> (u64, [u8; 32]) {
        self.journal.head()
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
            let mut replay = Replay::from(checkpoint)?;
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
        let mut replay = Replay::scratch();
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Work {
    Reconcile,
    ExpireUnsent {
        at_ns: u64,
    },
    /// `Event::WithdrawUnsent` for this unsent Maker command.
    Withdraw {
        command_id: u64,
    },
    RefreshPublicBook,
    RefreshHealth,
    RenewDeadman,
    /// A stop's venue sweep: cancel every ordinary (`algo` false) or
    /// conditional (`algo` true) open order of the symbol.
    CancelAllVenue {
        algo: bool,
    },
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
    /// Durable protection resumed after pending commands have resolved.
    ProtectiveCancel {
        plan: Plan,
        expires_ns: u64,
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
            && (!plan.commands.is_empty() || exit.disposal.is_some())
        {
            return Ok(Work::Emergency {
                plan: plan.clone(),
                exit: exit.clone(),
            });
        }
        let exit = exit.map(|(exit, _)| exit);
        // A stop of a session that could have orders at the venue (a
        // deadman was armed, or it ever had an order) sweeps the venue:
        // the kernel's own cancels above, then every ordinary and every
        // conditional order of the symbol, whoever placed them (§13.2).
        if sweeps(&self.state.halted)
            && (self.state.safety.confirmed.is_some() || !self.state.orders.is_empty())
        {
            if self.state.venue_sweep.ordinary_ns.is_none() {
                return Ok(Work::CancelAllVenue { algo: false });
            }
            if self.state.venue_sweep.algo_ns.is_none() {
                return Ok(Work::CancelAllVenue { algo: true });
            }
        }
        // Latched emergency with nothing to send now: report the residual.
        let idle = |exit: Option<SafeExit>| Work::Emergency {
            plan: Plan {
                commands: Vec::new(),
            },
            exit: exit.unwrap_or_default(),
        };
        if let Some(cancel_ttl_ns) = self.state.protective_cancel_ttl_ns {
            // Withdraw dependent unsent Maker children even when their parent
            // still awaits reconciliation. Venue obligations remain live.
            if let Some((id, _)) = self.state.commands.iter().find(|(_, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Waiting | CommandStatus::Prepared
                ) && matches!(
                    intent.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                )
            }) {
                return Ok(Work::Withdraw { command_id: *id });
            }
            // Keep cancellation progressing even when a different order
            // needs reconciliation. Never cancel a target with pending work.
            if let Some((&command_id, _)) = self.state.commands.iter().find(|(id, intent)| {
                matches!(intent.command.action, Action::Cancel { .. })
                    && self.state.safety_sendable(**id, now_ns)
            }) {
                return Ok(Work::Submit { command_id });
            }
            let headroom = self.state.pending_command_headroom()?;
            if headroom > 0 {
                let mut commands = self.state.resting_cancels(next_command_id)?;
                commands.truncate(headroom);
                if !commands.is_empty() {
                    return Ok(Work::ProtectiveCancel {
                        plan: Plan { commands },
                        expires_ns: now_ns
                            .checked_add(cancel_ttl_ns)
                            .ok_or("cancel deadline overflow")?,
                    });
                }
            }
        }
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
                        .unsent_maker_eligibility(command, now_ns)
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
        // A new observation or assessment can supersede a dependent child
        // before its predecessor resolves. Withdraw only the unsent child;
        // do not treat that as evidence about the predecessor at the venue.
        for (id, intent) in &self.state.commands {
            if intent.status == CommandStatus::Waiting
                && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                && self.state.unsent_maker_eligibility(intent, now_ns).is_err()
            {
                return Ok(Work::Withdraw { command_id: *id });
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
            // Committed source progress and execution changes can end a
            // hold before its timer. Covered silence alone cannot.
            let at_ns = match &self.state.last_continuous {
                Some(last)
                    if self.state.last_continuous_execution_signature.as_ref()
                        == Some(&crate::joint::qvi_runtime::feedback_execution_signature(
                            &self.state,
                        )?) =>
                {
                    artifact.model_deadline_ns(last.decision.next_review)?
                }
                Some(last) if last.now_ns == now_ns => now_ns
                    .checked_add(1)
                    .ok_or("feedback review clock exhausted")?,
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
        let _ = Journal::reader_with_policy(source, max_record, policy)?;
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
            let mut replay = Replay::from(checkpoint.clone())?;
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
                (Replay::from(checkpoint)?, journal)
            }
            None => (Replay::scratch(), Journal::create(destination, max_record)?),
        };
        replay.target = true;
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
            reason: WATCHDOG_TAKEOVER_HALT.into(),
        })?;
        Ok((engine, torn))
    }
}
