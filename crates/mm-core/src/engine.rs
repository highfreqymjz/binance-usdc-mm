//! Single-writer, exchange-neutral control/FSM/ledger/WAL transaction boundary.
//! Adapters consume durable commands and return evidence; this module never
//! authenticates, opens sockets, or derives facts from model predictions.
use crate::{
    Result,
    contracts::Contract,
    control::{
        execution::{ExecutionBelief, OrderFact},
        interval::Interval,
        market::{MarketState, Touch},
        model::{Model, ReplacementMarket},
        select::{Choice, ControlInputs, Decision},
        snapshot::ControlSnapshot,
    },
    joint::control::{Action, Command, OrderKey, Plan},
    journal::{Class, Durability, Journal, TailPolicy, TornTail},
    ledger::{Ledger, Trade},
    orders::{Order, Pending},
    risk::RiskMandate,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

struct SerializeIterator<I>(I);

// Preserve array serialization used by the previous fingerprints without allocating a Vec.
impl<I, T> Serialize for SerializeIterator<I>
where
    I: Iterator<Item = T> + Clone,
    T: Serialize,
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(None)?;
        for item in self.0.clone() {
            sequence.serialize_element(&item)?;
        }
        sequence.end()
    }
}

/// Halt latched when the core journal passes its soft byte watermark.
pub const WAL_BUDGET_HALT: &str = "wal_budget";
/// Current serialized State and replay-semantics identity. Older checkpoints
/// fail closed at the current loss-budget schema and decision semantics.
pub const STATE_VERSION: u32 = 182;
/// Longest operator note of an operator event (`Event::ClearRequestCooldown`).
pub const MAXIMUM_OPERATOR_NOTE_CHARS: usize = 1000;
/// Halt latched when a venue write response reports an account restriction.
pub const ACCOUNT_RESTRICTED_HALT: &str = "account_restricted";
/// Halts an operator may release offline (cf. `Event::ClearOperatorHalt`).
pub const OPERATOR_CLEARED_HALTS: [&str; 3] = ["external_algo_order", "margin_call", ACCOUNT_RESTRICTED_HALT];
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
    pub transport_valid_until_ns: u64,
    pub book_epoch: u64,
    pub book_sequence: u64,
}
impl AccountHealth {
    /// Any of its validities has ended: the engine refreshes health before
    /// it decides (`Engine::next_work`).
    pub fn expired(&self, now_ns: u64) -> bool {
        now_ns >= self.valid_until_ns
            || now_ns >= self.public_valid_until_ns
            || now_ns >= self.private_valid_until_ns
            || now_ns >= self.transport_valid_until_ns
    }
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

struct ControlAccountCut {
    obligations: BTreeMap<u64, OwnDisplay>,
    reachable: (i64, i64),
    funded_account: Option<(AccountHealth, AccountMargin, i64)>,
}

impl ControlAccountCut {
    fn margin(&self) -> Option<(AccountMargin, i64)> {
        self.funded_account.as_ref().map(|(_, margin, price)| (*margin, *price))
    }
}

impl AccountMargin {
    fn at_position(health: &AccountHealth, held_atoms: i64, mandate: &RiskMandate) -> Self {
        let eligible = mandate
            .capital_authorization
            .eligible_equity(health.equity)
            .saturating_sub(mandate.protected_product_atoms)
            .max(0);
        Self {
            equity: eligible,
            free_margin: health.free_margin.min(eligible),
            held_atoms: held_atoms.saturating_abs(),
        }
    }

    /// Free margin after the protected equity and reserved fees.
    pub(crate) fn free(&self) -> i128 {
        self.free_margin
    }
    pub(crate) fn reserve_fee(&mut self, fee: i128) -> Result<()> {
        self.equity = self
            .equity
            .checked_sub(fee)
            .ok_or("fee reserve equity overflow")?;
        self.free_margin = self
            .free_margin
            .checked_sub(fee)
            .ok_or("fee reserve margin overflow")?;
        Ok(())
    }

    fn check_obligations(
        &self,
        contract: &Contract,
        margin_price: i64,
        gross_atoms: i64,
        exit_price: i64,
        net_atoms: i64,
    ) -> Result<()> {
        let required = |gross, net| -> Result<i128> {
            contract.margin_requirement(contract.notional(margin_price, gross)?)?
                .checked_add(contract.exit_reserve(contract.notional(exit_price, net)?)?)
                .ok_or_else(|| "margin reserve overflow".into())
        };
        let margin = required(gross_atoms, net_atoms)?;
        let added_margin = required(
            gross_atoms.saturating_sub(self.held_atoms).max(0),
            net_atoms.saturating_sub(self.held_atoms).max(0),
        )?;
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
    Rejected,
    Abandoned,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    /// Originating immutable model/value and decision evidence. Required on
    /// the wire; protective commands explicitly carry None.
    #[serde(deserialize_with = "required_decision_certificate")]
    pub decision_certificate: Option<DecisionCertificate>,
    pub command: Command,
    pub status: CommandStatus,
    pub created_ns: u64,
    /// Local monotonic time of the durable send attempt. Creation/preparation
    /// is not an attempt; query causality is checked against this timestamp.
    #[serde(deserialize_with = "required_attempted_ns")]
    pub attempted_ns: Option<u64>,
    /// Local monotonic time at which the write was handed to its socket
    /// (`Event::Sent`): the origin of the command's clock at the venue.
    /// `attempted_ns` precedes it by the attempt's fsync and its re-check.
    /// None while unsent, and for a write whose worker never reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_ns: Option<u64>,
    pub expires_ns: u64,
    pub rule_version: u64,
    pub account_version: u64,
    pub resolved_evidence: Option<String>,
    pub receipt: Option<Receipt>,
    pub request_serial: Option<u64>,
    pub previous_price: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub economic_cancel_filled: Option<i64>,
    /// The valuation facts after preparation, excluding this command's
    /// local transition from Prepared to Attempted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_working_cut: Option<String>,
}
impl Intent {
    fn has_retired_send_state(&self) -> bool {
        matches!(self.status, CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned)
            && (self.prepared_working_cut.is_some() || self.economic_cancel_filled.is_some())
    }

    fn release_send_state(&mut self) {
        self.prepared_working_cut = None;
        self.economic_cancel_filled = None;
    }
}
fn required_attempted_ns<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(deserializer)
}
fn required_decision_certificate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<DecisionCertificate>, D::Error> {
    Option::<DecisionCertificate>::deserialize(deserializer)
}
/// The decision evidence a risk-increasing intent was prepared under: the
/// installed model, the control snapshot, the
/// decision record, and its review deadline. Checked again before every send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCertificate {
    pub model_sha256: String,
    pub basis_sha256: String,
    /// Binds the selected action and its full advantage interval in the Decision WAL event.
    pub decision_sha256: String,
    pub checked_ns: u64,
    pub expires_ns: u64,
    pub risk_increasing: bool,
}
/// One committed decision of the Trader (final design §9, §14.2): the
/// evaluated active set, the choice, the plan it prepared (if authorized to
/// send) and the review it is held to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    /// State sequence the decision was evaluated at.
    pub sequence: u64,
    pub decision: Decision,
    /// The plan the chosen candidate prepares; empty for Keep, Unknown or a
    /// session without send authorization.
    pub plan: Plan,
    pub certificate: Option<DecisionCertificate>,
    pub review_ns: u64,
    /// The session held send authorization when it decided.
    /// Fingerprint of the order and command facts at the decision.
    pub execution_signature: String,
    /// Fingerprint of the market and account facts relevant to quote valuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub economic_observation: Option<String>,
    /// At the source cut the complete legal ordinary action set was {Keep}.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_wait_admissible: Option<bool>,
    /// Published transition cut when this record authorizes a working change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_transition_cut: Option<String>,
    /// The sequence of the `ServiceIdentity` record of the run that decided:
    /// the source and the approved configuration it was decided under.
    #[serde(deserialize_with = "required_option")]
    pub service_identity_sequence: Option<u64>,
}
impl DecisionRecord {
    pub fn sha256(&self) -> Result<String> {
        crate::joint::controller::fingerprint(&self.decision)
    }
}
/// Accepted aggregate trades kept while no model is installed, in
/// application order. A first installation replays the ones applied after
/// the Learner's publication cut, so the analytic memory the Learner formed
/// at that cut is carried exactly to the installation cut (final design
/// §11): the live Core head moves on while a model is fitted and published.
///
/// Positions are `State::sequence` values (the kernel's applied-event
/// count), not journal record sequences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTradeBridge {
    /// Every accepted trade applied at a state sequence at or after this one
    /// is in `trades`, and no public history origin was taken since.
    pub from_sequence: u64,
    /// Receipt clock of the last trade accepted before `from_sequence`.
    #[serde(deserialize_with = "required_option")]
    pub prior_receive_ns: Option<u64>,
    /// (state sequence when applied, trade), oldest first.
    pub trades: imbl::Vector<(u64, crate::facts::PublicTrade)>,
}
impl PublicTradeBridge {
    /// Trades kept at most; older ones leave and move `from_sequence` up.
    pub const CAPACITY: usize = 8192;
    fn restart(&mut self, from_sequence: u64, prior_receive_ns: Option<u64>) {
        self.from_sequence = from_sequence;
        self.prior_receive_ns = prior_receive_ns;
        self.trades.clear();
    }
    fn record(&mut self, sequence: u64, trade: &crate::facts::PublicTrade) {
        if self.trades.len() >= Self::CAPACITY
            && let Some((dropped, old)) = self.trades.pop_front()
        {
            self.from_sequence = dropped.saturating_add(1);
            self.prior_receive_ns = Some(old.receive_ns);
        }
        self.trades.push_back((sequence, trade.clone()));
    }
    /// Whether every trade applied at or after state sequence `cut` is kept.
    pub fn covers(&self, cut: u64) -> bool {
        self.from_sequence <= cut
    }
    /// Receipt clock of the last trade accepted before `cut`, and the trades
    /// applied at or after it. None when `cut` is no longer covered.
    fn since(&self, cut: u64) -> Option<(Option<u64>, impl Iterator<Item = &crate::facts::PublicTrade>)> {
        if !self.covers(cut) {
            return None;
        }
        let split = self.trades.iter().take_while(|(sequence, _)| *sequence < cut).count();
        let prior = match split {
            0 => self.prior_receive_ns,
            n => self.trades.get(n - 1).map(|(_, trade)| trade.receive_ns),
        };
        Some((prior, self.trades.iter().skip(split).map(|(_, trade)| trade)))
    }
}
/// A retired epoch's public memory and the basis it is bound to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarriedMemory {
    pub beta: Vec<f64>,
    pub channels: Vec<(crate::joint::hawkes::EventKind, f64)>,
    pub time_origin_ns: u64,
    /// h[channel][basis] at `at_ns`.
    pub h: Vec<Vec<f64>>,
    pub at_ns: u64,
    pub formed_ns: u64,
    pub trades: u64,
    pub last_trade_receive_ns: Option<u64>,
}
impl CarriedMemory {
    /// Whether `law` shares the basis the memory was formed under.
    pub fn matches(&self, law: &crate::control::model::MarketLaw) -> bool {
        let p = &law.parameters;
        self.time_origin_ns == law.time_origin_ns
            && self.beta == p.beta
            && self.channels.len() == p.channels.len()
            && self
                .channels
                .iter()
                .zip(&p.channels)
                .all(|((kind, scale), channel)| *kind == channel.kind && *scale == channel.mark_scale)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// The connector's classified venue rule for a non-executed command,
    /// when the response identifies one. Kept separately from the evidence
    /// digest so models can distinguish GTX-crossing refusals from account,
    /// filter, and transport rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_rule: Option<String>,
    /// Authoritative cumulative order evidence in quantity atoms.
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    /// Exchange transaction time at which an accepted post or amendment became effective.
    /// Absent when the evidence does not establish that boundary.
    pub effective_ms: Option<u64>,
    /// Exchange time at which an accepted post or amendment put its
    /// generation in the book as its order record states it (a REST order).
    /// The private order event's `effective_ms` is the effect time; this one
    /// stands in only where that event is missing or late, so the two are
    /// kept apart and never conflict.
    pub placed_ms: Option<u64>,
    pub evidence: String,
}
/// An authoritative terminal may precede individual execution notifications.
/// This is a cumulative claim, never cash or a synthetic Fill. The ordinary
/// order/command remains unresolved until every reported execution is booked.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalReport {
    pub order: OrderKey,
    pub total: i64,
    pub filled: i64,
    pub status: String,
    #[serde(deserialize_with = "required_option")]
    pub receipt: Option<Receipt>,
    pub evidence: String,
    /// Exchange time of a native zero cumulative Cancel or Expire report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_zero_fill_ms: Option<u64>,
    /// Exchange time of a native terminal with positive cumulative execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_positive_fill_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct SettledNativeTerminal {
    pub order: OrderKey,
    pub transaction_ms: u64,
    pub filled: i64,
    pub fully_filled: bool,
}

impl TerminalReport {
    fn settled_native_terminal(&self) -> Option<SettledNativeTerminal> {
        Some(SettledNativeTerminal {
            order: self.order.clone(),
            transaction_ms: self.native_zero_fill_ms.or(self.native_positive_fill_ms)?,
            filled: self.filled,
            fully_filled: self.status == "FILLED",
        })
    }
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

/// Instantaneous self-financing slice for the next reduction selected by the
/// existing exit policy. All economics use settlement currency. The displayed
/// book is frozen and maximum possibly visible own depth is removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalDisposalDepth {
    pub book_epoch: u64,
    pub book_sequence: u64,
    pub book_receive_ns: u64,
    pub mark_receive_ns: u64,
    pub mark_price_atoms: i64,
    pub fee_schedule_sha256: String,
    pub action: Action,
    pub opening_position_atoms: i64,
    pub displayed_fill_atoms: i64,
    pub remaining_position_atoms: i64,
    pub unfilled_request_atoms: i64,
    pub fees: crate::control::interval::Interval,
    pub cash_change: crate::control::interval::Interval,
    pub marked_wealth_change: crate::control::interval::Interval,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSweepEvidence {
    prefix: crate::facts::SweepPrefix,
    cash_18_per_product_atom: i128,
    side: i8,
}

impl TerminalSweepEvidence {
    /// Gross cash and pre-fee marked wealth on the frozen external book,
    /// for exactly the supported fill quantity. The remaining position is
    /// still held at the opening Mark.
    pub fn displayed_fill_18(&self, filled_atoms: i64, mark_price_atoms: i64) -> Result<(i128, i128)> {
        if filled_atoms == 0 {
            return Ok((0, 0));
        }
        if mark_price_atoms <= 0 {
            return Err("terminal displayed fill requires a positive Mark".into());
        }
        let quote = self.prefix.quote(filled_atoms)?;
        if quote.filled != filled_atoms {
            return Err("booked reduction exceeds displayed depth at the request limit".into());
        }
        let side = i128::from(self.side);
        let gross = quote.gross_product_atoms.checked_mul(self.cash_18_per_product_atom)
            .and_then(|cash| cash.checked_mul(-side))
            .ok_or("terminal displayed gross cash overflow")?;
        let marked_change = (i128::from(mark_price_atoms) * i128::from(filled_atoms))
            .checked_sub(quote.gross_product_atoms)
            .and_then(|edge| edge.checked_mul(self.cash_18_per_product_atom))
            .and_then(|edge| edge.checked_mul(side))
            .ok_or("terminal displayed marked wealth overflow")?;
        Ok((gross, marked_change))
    }
}
/// Every record of the Core journal, and every transition of the state.
///
/// The type parameters are the values an event embeds whole and that are
/// encoded apart from the rest of its record: the control snapshot `C`,
/// the model of a switch `M`, the decision record `D`, the raw service
/// response `R` and the evidence frame `F`. `Event` is the enum with the
/// values themselves; the same definition with a placeholder in their
/// place (`ShellEvent`) gives the text around them in the record, and with
/// the frame in its journal form it reads evidence records back
/// (`JournaledEvidence`). One definition of the tags, fields and their
/// serde attributes serves all three.
pub type Event = EventOf<Arc<ControlSnapshot>, Arc<Model>, Arc<DecisionRecord>, Arc<str>, Arc<crate::input::Frame>>;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EventOf<C, M, D, R, F> {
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
    ReferenceTicker(crate::facts::Ticker),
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
        raw: R,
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
    Initialize {
        state_version: u32,
        config: Box<Config>,
    },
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
    EvidenceFrame(F),
    /// Network receive time remains inside the frame; only apply time advances
    /// the single-writer clock. A delayed cross-source record is not fresh data.
    EvidenceApplied {
        frame: F,
        applied_ns: u64,
        /// The frame arrived on the public connection and proves it alive at
        /// its receive time; the kernel then refreshes derived feed health.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        public_transport: bool,
    },
    ModelFault {
        reason: String,
    },
    /// Loss of market coverage under the installed model: the market state
    /// is degraded, the last decision is revoked and unsent new risk is
    /// abandoned. `MarketRecovered` re-forms the memory from current facts.
    ModelUnavailable {
        reason: String,
        now_ns: u64,
    },
    /// Coverage returned after `ModelUnavailable`: the analytic memory is
    /// re-formed from rest at `now_ns` and warms up on real trades before
    /// the model may support new risk again.
    MarketRecovered {
        now_ns: u64,
    },
    BookSnapshot(crate::facts::Snapshot),
    BookDelta(crate::facts::Delta),
    BookInvalid {
        reason: String,
    },
    /// Install a released model (market law, execution law, support): a new
    /// model epoch. `memory_cut` is the state sequence of the Core cut the
    /// model's memory initialization is bound to; the accepted trades
    /// applied since are replayed into that memory. Without it the market
    /// state is formed from rest at `now_ns`.
    InstallModel {
        model: M,
        now_ns: u64,
        #[serde(deserialize_with = "required_option")]
        memory_cut: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cuts_verified: bool,
    },
    /// Ends the installed model's epoch: the model, its market state, its
    /// control snapshot and its last decision leave the state; the public
    /// sources take a new history origin. Refused while an order or command
    /// is unresolved.
    RetireModel {
        reason: String,
        #[serde(deserialize_with = "required_option")]
        replacement_market: Option<ReplacementMarket>,
        now_ns: u64,
    },
    /// Install or replace the immutable control snapshot of the installed
    /// model (final design §11). Replaces no fact and prepares no command.
    InstallControl {
        snapshot: C,
        now_ns: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cuts_verified: bool,
    },
    /// The Learner withdrew control for the installed model.
    WithdrawControl {
        snapshot_sha256: String,
        now_ns: u64,
    },
    SwitchModel {
        model: M,
        snapshot: Option<C>,
        now_ns: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cuts_verified: bool,
    },
    /// One decision at the current cut (final design §9, §14.2): the
    /// evaluated active set and, when a candidate was chosen under send
    /// authorization, the plan it prepares with its certificate.
    Decision {
        record: D,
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
    FeedbackProtectionConfigured {
        cancel_ttl_ns: u64,
        now_ns: u64,
    },
    ProtectiveCancelRequested {
        cancel_ttl_ns: u64,
        now_ns: u64,
    },
    /// Advance a quiet committed clock past the terminal evaluation cutoff.
    TerminalCutoffPassed {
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
    AuthorizeHandback { promoted_sequence: u64 },
    Health(AccountHealth),
    /// Host-derived memory admission for the two K8 correction indexes.
    CalibrationIndexBudget { bytes_per_index: u32 },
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
        /// The budget request whose own response reported `used`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<String>,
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
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        check_command_evidence: bool,
    },
    Timeout {
        command_id: u64,
    },
    /// The order write of an attempted command was handed to its socket at
    /// `sent_ns` (the writer's clock at the handoff). A fact about a
    /// command already attempted: it changes no status and no obligation.
    Sent {
        command_id: u64,
        sent_ns: u64,
    },
    Receipt(Receipt),
    /// Authoritative transport receipt with the worker's acquisition clock.
    ReceiptObserved {
        receipt: Receipt,
        receive_ns: u64,
    },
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
        generation: Option<u64>,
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
    /// Final durable result after workers stop and Core records are committed.
    ServiceStopped { clean: bool },
    /// What this run of the service is: the source commit its binary was
    /// built from, whether that tree was clean, and the SHA-256 of the
    /// approved configuration file it loaded. Committed once at each start.
    ServiceIdentity {
        source_commit: String,
        source_clean: bool,
        approved_config_sha256: String,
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
/// The position's margin buffer crossed zero (own equity below its
/// requirement): latched, cleared only by the operator after review.
pub const MARGIN_CROSSING_HALT: &str = "margin_buffer_crossed";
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
#[derive(Debug, Clone, Default)]
struct OrderIndexes {
    active: imbl::OrdSet<u64>,
    terminal_pending: imbl::OrdSet<u64>,
}

impl OrderIndexes {
    fn update(&mut self, id: u64, order: Option<&ManagedOrder>) {
        if order.is_some_and(|managed| !managed.order.terminal) {
            self.active.insert(id);
        } else {
            self.active.remove(&id);
        }
        if order.is_some_and(|managed| managed.order.terminal && managed.order.pending != Pending::None) {
            self.terminal_pending.insert(id);
        } else {
            self.terminal_pending.remove(&id);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PendingCommandIndex {
    ids: imbl::OrdSet<u64>,
    by_order: imbl::OrdMap<u64, imbl::OrdSet<u64>>,
    generation_commands: imbl::OrdMap<u64, imbl::OrdSet<u64>>,
}

impl PendingCommandIndex {
    fn note_command(&mut self, command: &Command) {
        if let Action::Post { key, .. } | Action::Amend { key, .. } = &command.action {
            self.generation_commands.entry(key.id).or_default().insert(command.id);
        }
    }

    fn insert(&mut self, command_id: u64, order_id: u64) {
        self.ids.insert(command_id);
        self.by_order
            .entry(order_id)
            .or_default()
            .insert(command_id);
    }

    fn remove(&mut self, command_id: u64, order_id: u64) {
        self.ids.remove(&command_id);
        if let Some(ids) = self.by_order.get_mut(&order_id) {
            ids.remove(&command_id);
            if ids.is_empty() {
                self.by_order.remove(&order_id);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnDisplay {
    side: i64,
    prices: Vec<i64>,
    size: i128,
}

/// What the market covariates were last observed on (`State::refresh_market`):
/// the installed law, the canonical depth inside coverage, the own displayed
/// quantities, the reference imbalance and the public coverage. Equal inputs
/// give equal covariates, so they are not recomputed.
#[derive(Debug, Clone)]
struct MarketInputs {
    model: Arc<Model>,
    book: crate::facts::Book,
    own_displayed: Arc<BTreeMap<(i64, i64), i128>>,
    reference_imbalance: Option<f64>,
    gap: bool,
}

impl MarketInputs {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.model, &other.model)
            && self.book.shares_queue_depth(&other.book)
            && Arc::ptr_eq(&self.own_displayed, &other.own_displayed)
            && self.reference_imbalance.map(f64::to_bits) == other.reference_imbalance.map(f64::to_bits)
            && self.gap == other.gap
    }
}

#[derive(Debug, Clone, Default)]
struct OwnDisplayedIndex {
    orders: imbl::OrdMap<u64, OwnDisplay>,
    totals: Arc<BTreeMap<(i64, i64), i128>>,
    remaining_by_side: [i128; 2],
}

impl OwnDisplayedIndex {
    fn replace(&mut self, id: u64, next: Option<OwnDisplay>) -> Result<()> {
        if self.orders.get(&id) == next.as_ref() {
            return Ok(());
        }
        let totals = Arc::make_mut(&mut self.totals);
        if let Some(previous) = self.orders.remove(&id) {
            self.remaining_by_side[usize::from(previous.side < 0)] -= previous.size;
            for price in previous.prices {
                let key = (previous.side, price);
                let size = totals.get_mut(&key).ok_or("missing own displayed level")?;
                *size = size.checked_sub(previous.size).ok_or("own displayed size overflow")?;
                if *size == 0 {
                    totals.remove(&key);
                }
            }
        }
        if let Some(next) = next {
            let remaining = &mut self.remaining_by_side[usize::from(next.side < 0)];
            *remaining = remaining.checked_add(next.size).ok_or("own remaining quantity overflow")?;
            for &price in &next.prices {
                let size = totals.entry((next.side, price)).or_default();
                *size = size.saturating_add(next.size);
            }
            self.orders.insert(id, next);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityWatermarks {
    command: u64,
    order: u64,
}

impl IdentityWatermarks {
    fn note(&mut self, command: &Command) {
        self.command = self.command.max(command.id);
        if let Some(id) = Self::new_order(command) {
            self.order = self.order.max(id);
        }
    }

    fn new_order(command: &Command) -> Option<u64> {
        match &command.action {
            Action::Post { key, .. } => Some(key.id),
            Action::Reduce { .. } => Some(command.id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct ExecutionInputs {
    continuous_prints: Option<(u64, u64)>,
    depth_ms: Option<u64>,
    commands: imbl::OrdMap<u64, Intent>,
    orders: imbl::OrdMap<u64, ManagedOrder>,
    book: crate::facts::Book,
    tick: i64,
    lot: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Cleared by every subsequent mutation, including restart.
    #[serde(deserialize_with = "required_option")]
    pub service_stop: Option<ServiceStop>,
    /// Consumed from the final record of the preceding run by Restart.
    #[serde(deserialize_with = "required_option")]
    pub previous_service_stop: Option<ServiceStop>,
    /// The identity of the running service (`Event::ServiceIdentity`).
    #[serde(deserialize_with = "required_option")]
    pub service_identity: Option<ServiceIdentity>,
    pub source_epochs: BTreeMap<String, u64>,
    pub public_sources: imbl::OrdMap<String, crate::input::PublicCursor>,
    #[serde(deserialize_with = "required_option")]
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    #[serde(deserialize_with = "required_option")]
    pub funding_history: Option<crate::facts::FundingHistory>,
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
    /// Trained market law authenticated before retiring the prior basis.
    #[serde(deserialize_with = "required_option")]
    pub replacement_market: Option<ReplacementMarket>,
    /// Durable count of available -> unavailable transitions in this WAL.
    pub model_outages: u64,
    /// The test of the Post rejection bound on every real rejection (#407 K7).
    pub post_rejection_test: crate::control::fill::PostRejectionTest,
    /// Clock the installed model's market state was formed at.
    #[serde(deserialize_with = "required_option")]
    pub model_since_ns: Option<u64>,
    pub services: imbl::OrdMap<u64, crate::service::Record>,
    #[serde(deserialize_with = "required_option")]
    pub adapter_binding: Option<String>,
    /// Shared: Core copies its state for every transaction and the
    /// configuration changes only when the contract is replaced.
    pub config: Arc<Config>,
    #[serde(skip)]
    contract_identity: OnceLock<String>,
    #[serde(skip)]
    authorization_identity: OnceLock<String>,
    #[serde(skip)]
    complete_mandate: OnceLock<std::result::Result<(), String>>,
    pub ledger: Ledger,
    pub book: crate::facts::Book,
    pub orders: imbl::OrdMap<u64, ManagedOrder>,
    #[serde(skip)]
    order_indexes: OnceLock<OrderIndexes>,
    #[serde(skip)]
    own_displayed: OnceLock<Result<OwnDisplayedIndex>>,
    #[serde(skip)]
    execution_signature_cache: OnceLock<std::result::Result<String, String>>,
    #[serde(skip)]
    economic_observation_cache: OnceLock<(usize, std::result::Result<String, String>)>,
    #[serde(skip)]
    working_transition_cut_cache: OnceLock<Result<String>>,
    #[serde(skip)]
    surface_history: Arc<std::sync::Mutex<crate::control::select::SurfaceHistory>>,
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    #[serde(default, skip_serializing_if = "crate::ledger::cold::Index::is_empty")]
    settled_reports: crate::ledger::cold::Index<u64, TerminalReport>,
    #[serde(skip)]
    settled_native_terminals: Vec<SettledNativeTerminal>,
    #[serde(skip)]
    unsettled_terminal_ids: OnceLock<imbl::OrdSet<u64>>,
    pub commands: imbl::OrdMap<u64, Intent>,
    identity_watermarks: IdentityWatermarks,
    /// Derived from the durable command table. A decoded checkpoint rebuilds it once.
    #[serde(skip)]
    pending_command_index: OnceLock<PendingCommandIndex>,
    #[serde(deserialize_with = "required_option")]
    pub health: Option<AccountHealth>,
    #[serde(deserialize_with = "required_option")]
    pub system_health: Option<crate::health::SystemHealth>,
    /// WAL-ordered budget for new K8 samples. Legacy checkpoints start paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calibration_index_budget: Option<u32>,
    /// The installed released model (final design §10): shared, immutable.
    #[serde(deserialize_with = "required_option")]
    pub model: Option<Arc<Model>>,
    /// The public market state under the installed model: analytic Hawkes
    /// memory, covariates and coverage (`MarketState::apply`).
    #[serde(deserialize_with = "required_option")]
    pub market: Option<Arc<MarketState>>,
    #[serde(skip)]
    market_inputs: Option<MarketInputs>,
    /// The conditional execution belief over own orders (`ExecutionBelief::condition`).
    pub execution: ExecutionBelief,
    #[serde(skip)]
    execution_inputs: Option<ExecutionInputs>,
    /// The immutable control snapshot the decisions read (final design §11).
    #[serde(deserialize_with = "required_option")]
    pub control: Option<Arc<ControlSnapshot>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    model_cuts_verified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    control_cuts_verified: bool,
    /// Public training and scoring cuts from the latest verified installation.
    /// They are retained independently of the active model and control rights.
    #[serde(deserialize_with = "required_option")]
    market_cut_receipt: Option<MarketCutReceipt>,
    /// The preceding receipt, kept during the handoff between model publications.
    #[serde(deserialize_with = "required_option")]
    previous_market_cut_receipt: Option<MarketCutReceipt>,
    /// Publication time of the most recently withdrawn control snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_withdrawn_through_ns: Option<u64>,
    /// The last committed decision and the review it is held to.
    #[serde(deserialize_with = "required_option")]
    pub last_decision: Option<Arc<DecisionRecord>>,
    /// The analytic Hawkes memory of a retired epoch, kept for the next
    /// model whose exponential basis, mark maps and channel identities are
    /// the same (final design §11): only the baseline, excitation weights or
    /// mark law changed, so the memory is reused and no warm-up is repeated.
    #[serde(deserialize_with = "required_option")]
    pub carried_memory: Option<CarriedMemory>,
    /// Decayed Hawkes `memory_h` snapshot reused for repeated reads at the
    /// same cut (for example `decide` followed by `revalue_decision`). It
    /// holds the memory already decayed to `now_ns`, so a later read at an
    /// unchanged cut skips both the clone and the decay pass. Cleared by any
    /// market-memory mutation (trade excitation, time advance, model
    /// install/switch); purely an internal read cache, no economic semantics.
    #[serde(skip)]
    hawkes_decayed_cache: Arc<std::sync::Mutex<Option<(u64, Vec<Vec<f64>>)>>>,
    /// Accepted public trades since the last history origin while no model
    /// is installed; empty under an installed model.
    pub public_trade_bridge: PublicTradeBridge,
    /// Configured protective cancel lifetime, committed before evaluating actions.
    pub feedback_cancel_ttl_ns: u64,
    /// Durable cancel obligation retained across receipts and process restart.
    #[serde(deserialize_with = "required_option")]
    pub protective_cancel_ttl_ns: Option<u64>,
    /// Model epochs installed on this journal (`InstallModel`).
    pub model_epoch: u64,
    pub safety: crate::safety::Safety,
    /// The venue sweep of the current stop (final design §13.2: freeze new
    /// risk, then cancel every ordinary and conditional order of the symbol
    /// at the venue, then query and reconcile), and the conditional orders
    /// the last reconciliation saw open.
    pub venue_sweep: VenueSweep,
    pub halted: BTreeSet<String>,
    pub sequence: u64,
    pub clock_ns: u64,
    pub source_sequences: imbl::OrdMap<String, (u64, String)>,
    pub source_receive_ns: imbl::OrdMap<String, u64>,
    #[serde(deserialize_with = "required_option")]
    pub recovery: Option<crate::recovery::Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handback_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_opening: Option<OperatingOpening>,
    pub operating_ledger: crate::operating_ledger::OperatingLedger,
    pub transport_evidence: imbl::OrdMap<u64, String>,
    pub requests: crate::request_budget::ManagedRequests,
    #[serde(deserialize_with = "required_option")]
    pub last_public_trade: Option<crate::facts::PublicTrade>,
    #[serde(deserialize_with = "required_option")]
    pub last_ticker: Option<crate::facts::Ticker>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_reference_ticker: Option<crate::facts::Ticker>,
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
/// The release and approved configuration a service run declared at start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceIdentity {
    /// The Core state sequence its record produced (as `ServiceStop`):
    /// what decision records and operating reports cite.
    pub sequence: u64,
    pub source_commit: String,
    pub source_clean: bool,
    pub approved_config_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceStop {
    pub sequence: u64,
    pub clean: bool,
}

/// The authorized opening cut and its transfer-adjusted equity in 10^-18
/// settlement units. Subsequent reconciliations cannot reset this basis.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingOpening {
    pub reconciliation_sha256: String,
    pub completed_ns: u64,
    /// The ledger's trading wealth at the cut (`State::marked_trading_wealth`):
    /// capital-neutral exact cash, and the position valued at the Official
    /// Mark. A flat cut has no Mark and no position value.
    pub trading_cash_18: i128,
    pub position: i64,
    pub mark: Option<OperatingMark>,
    pub marked_position_18: i128,
    /// The venue's account at the same reconciliation, item by item.
    pub venue: VenueReconciliation,
    /// Assigned from the committed reconciliation frame, including on replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_anchor: Option<OperatingWalAnchor>,
}

impl OperatingOpening {
    /// Capital-neutral trading wealth at the cut, 10^-18 settlement units.
    pub fn trading_wealth_18(&self) -> Result<i128> {
        self.trading_cash_18.checked_add(self.marked_position_18)
            .ok_or_else(|| "operating cut wealth overflow".into())
    }

    /// The position value is that of `position` at `mark`, and a flat cut
    /// carries no Mark.
    pub fn validate(&self, contract: &crate::contracts::Contract) -> Result<()> {
        let expected = match (&self.mark, self.position) {
            (None, 0) => Some(0),
            (Some(mark), position) if position != 0 && mark.price_atoms > 0 => {
                let factor = 10i128.pow(u32::from(
                    crate::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)
                        .ok_or("money unit finer than the residual unit")?,
                ));
                i128::from(position).checked_mul(i128::from(mark.price_atoms))
                    .and_then(|value| value.checked_mul(contract.notional_multiplier().ok()?))
                    .and_then(|value| value.checked_mul(factor))
            }
            _ => None,
        };
        if expected != Some(self.marked_position_18) || self.completed_ns < self.mark.as_ref().map_or(0, |mark| mark.receive_ns) {
            return Err("operating cut position value differs from its position and Mark".into());
        }
        Ok(())
    }
}

/// The Official Mark an operating cut values its position at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingMark {
    pub price_atoms: i64,
    pub receive_ns: u64,
}

/// Ledger trading wealth at a Core cut (`State::marked_trading_wealth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedWealth {
    pub position: i64,
    pub mark: Option<OperatingMark>,
    pub trading_cash_18: i128,
    pub marked_position_18: i128,
}

impl MarkedWealth {
    pub fn trading_wealth_18(&self) -> Option<i128> {
        self.trading_cash_18.checked_add(self.marked_position_18)
    }
}

/// An operating cut's ledger against the venue account read in the same
/// reconciliation, 10^-18 settlement units, item by item. The ledger cash
/// here includes capital flows, as the venue wallet does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenueReconciliation {
    /// Cash: the ledger's exact cash and the venue's wallet less the
    /// position at its average entry price (`recovery::Snapshot::
    /// equivalent_cash`). The reconciliation accepted the cut only with
    /// their difference within `cash_tolerance_18` (rounded venue amounts,
    /// one money atom per own trade).
    pub ledger_cash_18: i128,
    pub venue_cash_18: i128,
    pub cash_tolerance_18: i128,
    /// Equity: from the account health granted on the same account read.
    /// None until that grant is committed.
    pub equity: Option<VenueEquity>,
}


/// The venue's margin balance (wallet plus unrealized PnL, rounded down to a
/// money atom) at an operating cut, the Mark it values the position at, and
/// what remains of it once each ledger item is taken off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenueEquity {
    pub observed_ns: u64,
    pub margin_balance_18: i128,
    pub venue_mark_price: i64,
    /// The venue's position value (margin balance less its cash item) less
    /// the ledger's position at the Official Mark: the two Marks' difference
    /// on the position and the venue's rounding.
    pub position_value_residual_18: i128,
    /// The margin balance less the ledger's cash and position value: the
    /// cash and position residuals together.
    pub equity_residual_18: i128,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingWalAnchor {
    pub sequence: u64,
    pub chain_sha256: String,
}
/// Halt latched once `MAXIMUM_REDUCE_REFUSALS` reduces have been refused as
/// not reducing: cancel-only from then on, inventory left to an operator.
pub const REDUCE_REFUSED_HALT: &str = "reduce_refused_repeatedly";
pub const MAXIMUM_REDUCE_REFUSALS: u32 = 3;
/// Backoff after the first refusal, doubled for each further one.
pub const REDUCE_REFUSAL_BACKOFF_NS: u64 = 1_000_000_000;
impl State {
    pub fn terminal_report(&self, id: u64) -> Result<Option<std::borrow::Cow<'_, TerminalReport>>> {
        if let Some(report) = self.terminal_reports.get(&id) {
            return Ok(Some(std::borrow::Cow::Borrowed(report)));
        }
        Ok(self.settled_reports.get(&id)?.map(std::borrow::Cow::Owned))
    }

    /// Recover the settled native boundary for an exact generation from the
    /// durable terminal index, including when its WAL record was compacted.
    pub fn settled_native_terminal(&self, key: &OrderKey) -> Result<Option<SettledNativeTerminal>> {
        Ok(self.settled_reports.get(&key.id)?
            .filter(|report| &report.order == key)
            .and_then(|report| report.settled_native_terminal()))
    }

    pub fn terminal_report_count(&self) -> usize {
        self.terminal_reports.len() + self.settled_reports.len()
    }

    pub(crate) fn validate_settled_reports(&self) -> Result<()> {
        self.settled_reports.visit(|id, report| {
            if self.terminal_reports.contains_key(id) || self.terminal_report_unsettled(*id, report) {
                return Err("archived terminal report conflicts with recovered order".into());
            }
            Ok(())
        })
    }

    pub(crate) fn archive_recovered_terminal_reports(&mut self) -> Result<()> {
        let reports = self.terminal_reports.clone();
        for (&id, report) in &reports {
            if !self.terminal_report_unsettled(id, report) {
                self.settled_reports.insert(&id, report)?;
                self.terminal_reports.remove(&id);
            }
        }
        Ok(())
    }

    pub(crate) fn release_recovered_send_state(&mut self) {
        for (&id, intent) in &self.commands.clone() {
            if intent.has_retired_send_state() {
                if let Some(current) = self.commands.get_mut(&id) {
                    current.release_send_state();
                }
            }
        }
    }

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
        let archived = if self.terminal_reports.contains_key(&id) { None }
            else { self.settled_reports.get(&id)? };
        if let Some(receipt) = &report.receipt {
            let intent = self
                .commands
                .get(&receipt.command_id)
                .ok_or("terminal command unknown")?;
            let repeated_receipt = self.terminal_reports.get(&id).or(archived.as_ref()).is_some_and(|old| {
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
                || Self::command_order_id(&intent.command) != id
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
        let mut archived = archived;
        if let Some(previous) = self.terminal_reports.get_mut(&id).or(archived.as_mut()) {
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
            let mut updated = false;
            if previous.receipt.is_none() && report.receipt.is_some() {
                previous.receipt = report.receipt;
                updated = true;
            }
            let new_native_time = previous.native_zero_fill_ms.is_none()
                && previous.native_positive_fill_ms.is_none()
                && (report.native_zero_fill_ms.is_some() || report.native_positive_fill_ms.is_some());
            if new_native_time {
                previous.native_zero_fill_ms = report.native_zero_fill_ms;
                previous.native_positive_fill_ms = report.native_positive_fill_ms;
                updated = true;
            }
            if updated && let Some(archived) = &archived {
                self.settled_reports.replace(&id, archived)?;
                if new_native_time && let Some(terminal) = archived.settled_native_terminal() {
                    self.settled_native_terminals.push(terminal);
                }
            }
        } else {
            self.terminal_reports.insert(id, report);
            self.refresh_order_indexes(id);
        }
        if has_missing_fills {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
        }
        self.settle_terminal_after_fact(id, joint_frame)
    }

    fn settle_terminal_after_fact(&mut self, id: u64, joint_frame: bool) -> Result<()> {
        if let Err(reason) = self.settle_terminal_report(id, joint_frame) {
            if reason.starts_with(crate::history_file::STORAGE_ERROR) {
                return Err(reason);
            }
            self.refresh_order_indexes(id);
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
        } else if let Some(report) = self.terminal_reports.get(&id)
            && !self.terminal_report_unsettled(id, report)
        {
            self.settled_reports.insert(&id, report)?;
            if let Some(terminal) = report.settled_native_terminal() {
                self.settled_native_terminals.push(terminal);
            }
            self.terminal_reports.remove(&id);
            self.refresh_order_indexes(id);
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


    /// Test `PostRejectionBound::BookEventBeforeAnswer` on a real Post
    /// rejection (`PostRejectionTest`): a public book event of the
    /// instrument committed after the decision cut.
    fn test_post_rejection(&mut self, command_id: u64, intent: &Intent, rejection_rule: Option<&str>) {
        if rejection_rule != Some("binance:-5022") {
            self.post_rejection_test.untested = self.post_rejection_test.untested.saturating_add(1);
            return;
        }
        let test = &mut self.post_rejection_test;
        let Some(cut_ns) = intent.decision_certificate.as_ref().map(|certificate| certificate.checked_ns) else {
            test.untested += 1;
            return;
        };
        let latest = ["public/depth", "public/aggTrade", "public/bookTicker"].into_iter()
            .filter_map(|source| self.public_sources.get(source).map(|cursor| cursor.last_receive_ns))
            .max().unwrap_or(0);
        if latest > cut_ns {
            test.consistent += 1;
        } else if test.refuted.is_none() {
            test.refuted = Some([command_id, cut_ns, self.clock_ns, latest]);
        }
    }

    fn interrupt_observation(&mut self, reason: &str) -> Result<()> {
        if self.model.is_some() && self.market.is_some() && self.model_unavailable.is_none() {
            self.apply_inner(&Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: self.clock_ns,
            })?;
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
        {
            return Err("invalid core resource bounds".into());
        }
        // The strategy ledger records self-financing gains and losses only.
        // Account equity and operating capital come from reconciled exchange
        // facts under the authorization's reference-equity contract.
        let ledger = Ledger::with_contract(&config.contract, 0)?;
        let requests = config.requests.clone();
        let safety = crate::safety::Safety::new(config.safety_policy.clone())?;
        let book = crate::facts::Book::new(*config.contract.units(), config.maximum_book_levels)?;
        let feedback_cancel_ttl_ns = config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("protective cancel lifetime overflow")?;
        Ok(Self {
            service_stop: None,
            previous_service_stop: None,
            service_identity: None,
            source_epochs: BTreeMap::new(),
            public_sources: imbl::OrdMap::new(),
            funding_forecast: None,
            funding_history: None,
            authority_sources: BTreeMap::new(),
            authority_faults: BTreeMap::new(),
            official_mark: None,
            reference_price: None,
            model_fault: None,
            model_unavailable: None,
            replacement_market: None,
            model_outages: 0,
            post_rejection_test: Default::default(),
            model_since_ns: None,
            carried_memory: None,
            hawkes_decayed_cache: Arc::new(std::sync::Mutex::new(None)),
            public_trade_bridge: PublicTradeBridge {
                from_sequence: 0,
                prior_receive_ns: None,
                trades: imbl::Vector::new(),
            },
            last_service_id: 0,
            services: imbl::OrdMap::new(),
            adapter_binding: None,
            config: Arc::new(config),
            contract_identity: OnceLock::new(),
            authorization_identity: OnceLock::new(),
            complete_mandate: OnceLock::new(),
            ledger,
            book,
            orders: imbl::OrdMap::new(),
            order_indexes: OnceLock::from(OrderIndexes::default()),
            own_displayed: OnceLock::from(Ok(OwnDisplayedIndex::default())),
            execution_signature_cache: OnceLock::new(),
            economic_observation_cache: OnceLock::new(),
            working_transition_cut_cache: OnceLock::new(),
            terminal_reports: imbl::OrdMap::new(),
            settled_reports: Default::default(),
            settled_native_terminals: Vec::new(),
            unsettled_terminal_ids: OnceLock::from(imbl::OrdSet::new()),
            commands: imbl::OrdMap::new(),
            identity_watermarks: IdentityWatermarks::default(),
            pending_command_index: OnceLock::from(PendingCommandIndex::default()),
            health: None,
            system_health: None,
            calibration_index_budget: None,
            model: None,
            market: None,
            execution: ExecutionBelief::default(),
            execution_inputs: None,
            market_inputs: None,
            control: None,
            model_cuts_verified: false,
            surface_history: Default::default(),
            control_cuts_verified: false,
            market_cut_receipt: None,
            previous_market_cut_receipt: None,
            control_withdrawn_through_ns: None,
            last_decision: None,
            feedback_cancel_ttl_ns,
            protective_cancel_ttl_ns: None,
            model_epoch: 0,
            safety,
            venue_sweep: VenueSweep::default(),
            halted: BTreeSet::from(["reconciliation_required".into()]),
            sequence: 0,
            clock_ns: 0,
            source_sequences: imbl::OrdMap::new(),
            source_receive_ns: imbl::OrdMap::new(),
            recovery: None,
            handback_sequence: None,
            operating_opening: None,
            operating_ledger: Default::default(),
            transport_evidence: imbl::OrdMap::new(),
            requests,
            last_public_trade: None,
            last_ticker: None,
            last_reference_ticker: None,
            position_confirmed: false,
            reduce_halts: BTreeSet::new(),
            reduce_refusals: 0,
            reduce_retry_ns: 0,
        })
    }

    fn contract_identity(&self) -> Result<&str> {
        if self.contract_identity.get().is_none() {
            let identity = crate::joint::controller::fingerprint(&self.config.contract)?;
            let _ = self.contract_identity.set(identity);
        }
        Ok(self.contract_identity.get().expect("contract identity initialized"))
    }

    fn authorization_identity(&self) -> Result<&str> {
        if self.authorization_identity.get().is_none() {
            let identity = crate::joint::controller::fingerprint(&self.config.mandate)?;
            let _ = self.authorization_identity.set(identity);
        }
        Ok(self.authorization_identity.get().expect("authorization identity initialized"))
    }

    fn check_complete_mandate(&self) -> Result<()> {
        if self.complete_mandate.get().is_none() {
            let result = self.config.mandate.complete().map_err(|reason| reason.to_string());
            let _ = self.complete_mandate.set(result);
        }
        self.complete_mandate
            .get()
            .expect("mandate validation initialized")
            .clone()
            .map_err(Into::into)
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
        self.public_seen(frame)
    }
    /// `public_duplicate` of a frame already validated for this instrument.
    fn public_seen(&self, frame: &crate::input::Frame) -> Result<bool> {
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
    /// Wealth the loss limits compare with E_ref: E_ref plus the trading
    /// wealth. The ledger books every account cash flow since inception
    /// and `Ledger::trading_wealth` leaves the capital flows out, so a
    /// funded account starts at trading wealth 0; transfers in or out
    /// neither widen nor use up the mandate. Before the first account
    /// reconciliation the ledger is empty and nothing is consumed.
    fn loss_wealth(&self, trading_wealth: i128) -> Result<i128> {
        // The anchor is the opening cut's trading wealth: its cash plus its
        // position at the Official Mark, so a cut with a position neither
        // consumes nor widens the loss budget.
        let opening_wealth = if let Some(opening) = &self.operating_opening {
            let (_, factor) = self.ledger.exact_trading_cash_ratio(self.config.contract.money_decimals)?;
            let wealth = opening.trading_wealth_18()?;
            // Round the opening wealth upward, preserving a conservative loss bound.
            wealth.div_euclid(factor)
                .checked_add(i128::from(wealth.rem_euclid(factor) != 0))
                .ok_or("authorization opening wealth overflow")?
        } else {
            0
        };
        let trading_wealth = trading_wealth.checked_sub(opening_wealth).ok_or("authorization wealth delta overflow")?;
        self.config
            .mandate
            .loss_reference_equity_product_atoms
            .checked_add(trading_wealth)
            .ok_or_else(|| "loss wealth overflow".into())
    }
    /// Loss already consumed at `mark`: it ratchets up and is never
    /// replenished (`Safety::consumed_loss`).
    fn consume_loss_at(&mut self, mark: i64) -> Result<()> {
        let wealth = self.loss_wealth(
            self.ledger
                .trading_wealth(mark, self.config.contract.money_decimals)?,
        )?;
        let loss = self
            .config
            .mandate
            .loss_reference_equity_product_atoms
            .checked_sub(wealth)
            .ok_or("loss overflow")?
            .max(0);
        self.safety.consumed_loss = self.safety.consumed_loss.max(loss);
        Ok(())
    }
    /// Upper bound on our visible size at each price. An unresolved amend
    /// can be visible at either price until the exchange confirms its effect.
    pub fn own_displayed_bounds(&self) -> Result<&BTreeMap<(i64, i64), i128>> {
        Ok(self.own_displayed_index()?.totals.as_ref())
    }

    fn own_displayed_index(&self) -> Result<&OwnDisplayedIndex> {
        self.own_displayed
            .get_or_init(|| {
                let mut index = OwnDisplayedIndex::default();
                for (&id, _) in self.active_orders() {
                    index.replace(id, self.own_displayed_contribution(id)?)?;
                }
                Ok(index)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn own_displayed_contribution(&self, id: u64) -> Result<Option<OwnDisplay>> {
        let Some(managed) = self.orders.get(&id).filter(|managed| !managed.order.terminal) else {
            return Ok(None);
        };
        let order = &managed.order;
        let size = i128::from(order.remaining_bound());
        if size == 0 {
            return Ok(None);
        }
        let mut prices = BTreeSet::from([managed.price]);
        if matches!(order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. }) {
            let (_, intent) = self
                .pending_commands_for_order(id)
                .find(|(_, intent)| {
                    matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown
                    ) && intent.previous_price.is_some()
                      && matches!(&intent.command.action, Action::Amend { key, .. }
                        if key.id == id && key.generation == managed.generation)
                })
                .ok_or("unresolved amend lacks price evidence")?;
            if let Action::Amend { price, .. } = &intent.command.action {
                prices.insert(
                    price
                        .checked_mul(self.config.contract.units().tick)
                        .ok_or("amend price overflow")?,
                );
                prices.insert(
                    intent.previous_price.ok_or("unresolved amend lacks previous price")?,
                );
            }
        }
        Ok(Some(OwnDisplay { side: order.side, prices: prices.into_iter().collect(), size }))
    }

    pub(crate) fn check_risk_horizon(&self, now: u64) -> Result<()> {
        // The explicit mandate first (§4.3): T, gross and holding limits.
        self.check_complete_mandate()?;
        self.check_horizon(now)?;
        Ok(())
    }
    fn check_horizon(&self, now: u64) -> Result<()> {
        let mandate = &self.config.mandate;
        if mandate.expires_ns.is_none_or(|t| now >= t) {
            return Err("risk mandate expired at its absolute T: no new risk".into());
        }
        Ok(())
    }
    /// Prefix exposure and visible exit liquidity need no private balance.
    /// They do not establish margin, reconciliation or whole-path safety.
    fn check_prefix_exposure(&self, obligations: &BTreeMap<u64, OwnDisplay>) -> Result<((i64, i64), i64)> {
        let mandate = &self.config.mandate;
        let active = self.active_orders();
        if active.len().max(obligations.len()) > self.config.maximum_orders {
            return Err("active order capacity exceeded".into());
        }
        let (low, high) = self.reachable_inventory_from(obligations)?;
        self.config.mandate.exposure_with_validated_mandate(low, high)?;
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
        let gross = i64::try_from(gross).map_err(|_| "funding quantity overflow")?;
        Ok(((low, high), gross))
    }

    /// All executable passive obligations, including commands waiting for
    /// dependencies. Amend generations are alternatives for one order, so
    /// reserve the largest residual and every old/prospective price.
    fn execution_obligations(&self) -> Result<BTreeMap<u64, OwnDisplay>> {
        let mut obligations = BTreeMap::new();
        for (&id, _) in self.active_orders() {
            if let Some(display) = self.own_displayed_contribution(id)? { obligations.insert(id, display); }
        }
        for (_, intent) in self.pending_commands() {
            match &intent.command.action {
                Action::Post { key, side, price, lots } if !self.orders.contains_key(&key.id) => {
                    let (price, quantity) = self.units(*price, *lots)?;
                    obligations.insert(key.id, OwnDisplay {
                        side: i64::from(*side), prices: vec![price], size: i128::from(quantity),
                    });
                }
                Action::Amend { key, price, total_lots, .. } => {
                    let managed = self.orders.get(&key.id).ok_or("pending amendment lacks an order")?;
                    if managed.order.terminal { continue; }
                    let (price, total) = self.units(*price, *total_lots)?;
                    let residual = total.checked_sub(managed.order.filled).ok_or("pending residual overflow")?.max(0);
                    let display = obligations.entry(key.id).or_insert_with(|| OwnDisplay {
                        side: managed.order.side, prices: vec![managed.price], size: 0,
                    });
                    display.size = display.size.max(i128::from(residual));
                    if !display.prices.contains(&price) { display.prices.push(price); }
                    if let Some(previous) = intent.previous_price {
                        if !display.prices.contains(&previous) { display.prices.push(previous); }
                    }
                }
                _ => {}
            }
        }
        Ok(obligations)
    }

    fn reachable_inventory_from(&self, obligations: &BTreeMap<u64, OwnDisplay>) -> Result<(i64, i64)> {
        let mut buy = 0i128;
        let mut sell = 0i128;
        for display in obligations.values() {
            let total = if display.side > 0 { &mut buy } else { &mut sell };
            *total = total.checked_add(display.size).ok_or("exposure overflow")?;
        }
        let position = i128::from(self.ledger.position);
        let low = i64::try_from(position.checked_sub(sell).ok_or("exposure overflow")?)
            .map_err(|_| "exposure overflow")?;
        let high = i64::try_from(position.checked_add(buy).ok_or("exposure overflow")?)
            .map_err(|_| "exposure overflow")?;
        Ok((low, high))
    }

    /// Inventory lattice for the Learner's frozen account cut. The legal
    /// domain for an individual quote is checked separately at its price.
    pub fn inventory_lattice(
        &self,
        now_ns: u64,
        maximum_inventory_lots: i64,
        maximum_gross_lots: u32,
    ) -> Result<std::ops::RangeInclusive<i64>> {
        let account = self.control_account_cut(now_ns)?;
        self.inventory_lattice_from(
            now_ns, maximum_inventory_lots, maximum_gross_lots, account.reachable, account.margin(),
        )
    }

    /// Use the reconciled funded lattice and all executable obligations to size the
    /// local path domain. This is evidence for valuation, never a new allocation.
    pub fn funded_continuation_domain(&self, now_ns: u64, model_limit: i64)
        -> Result<(std::ops::RangeInclusive<i64>, u32)> {
        let supported = u32::try_from(model_limit.min(i64::from(u32::MAX)))
            .map_err(|_| "invalid inventory support")?;
        let account = self.control_account_cut(now_ns)?;
        let lattice = self.inventory_lattice_from(
            now_ns, model_limit, supported, account.reachable, account.margin(),
        )?;
        let inventory = lattice.start().unsigned_abs().max(lattice.end().unsigned_abs());
        let lot = self.config.contract.units().lot;
        let outstanding = account.reachable.1.checked_sub(account.reachable.0)
            .ok_or("joint order quantity overflow")?;
        if lot <= 0 || outstanding < 0 || outstanding % lot != 0 {
            return Err("order portfolio is outside the funded lot lattice".into());
        }
        let gross = inventory.checked_add((outstanding / lot) as u64)
            .ok_or("funded gross support overflow")?.min(u64::from(supported));
        Ok((lattice, gross as u32))
    }

    fn inventory_lattice_from(
        &self,
        now_ns: u64,
        maximum_inventory_lots: i64,
        maximum_gross_lots: u32,
        (low, high): (i64, i64),
        account: Option<(AccountMargin, i64)>,
    ) -> Result<std::ops::RangeInclusive<i64>> {
        self.check_risk_horizon(now_ns)?;
        if !self.position_confirmed || self.unsettled_terminal_ids().iter().any(|id| {
            self.orders.get(id).is_none_or(|managed| {
                let report = &self.terminal_reports[id];
                report.order.generation != managed.generation
                    || report.filled.saturating_sub(managed.order.filled) > managed.order.remaining_bound()
            })
        }) {
            return Err("Unknown: inventory lattice requires confirmed inventory and bounded execution obligations".into());
        }
        let mandate = &self.config.mandate;
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        if lot <= 0 || low % lot != 0 || high % lot != 0 || self.ledger.position % lot != 0 {
            return Err("Unknown: account obligations outside the inventory lot lattice".into());
        }
        let (margin, price) = account
            .ok_or("Unknown: inventory lattice requires a reconciled private account")?;
        let outstanding = high.checked_sub(low).ok_or("inventory obligation overflow")? / lot;
        let net_extension = self.ledger.position.checked_sub(low)
            .zip(high.checked_sub(self.ledger.position))
            .map(|(sell, buy)| sell.max(buy) / lot)
            .ok_or("inventory extension overflow")?;
        let fixed_gross = mandate.max_gross_quantity_atoms.fixed();
        let gross_cap = fixed_gross
            .map_or(i64::from(maximum_gross_lots), |atoms| (atoms / lot).min(i64::from(maximum_gross_lots)));
        let net_cap = mandate.max_absolute_quantity_atoms
            .map_or(maximum_inventory_lots, |atoms| (atoms / lot).min(maximum_inventory_lots));
        if net_cap < 0 || gross_cap < 0 {
            return Err("invalid inventory lattice support".into());
        }
        let capacity = net_cap.min(gross_cap.saturating_sub(outstanding).max(0))
            .min(i64::MAX / lot - outstanding);
        let (mut funded, mut upper) = (0, capacity);
        while funded < upper {
            let middle = upper - (upper - funded) / 2;
            let gross = (middle + outstanding) * lot;
            let net = (middle + net_extension) * lot;
            if margin.check_obligations(contract, price, gross, price, net).is_ok() {
                funded = middle;
            } else {
                upper = middle - 1;
            }
        }
        // Retain actual and still executable obligations even after funding
        // shrinks, including the interval between the position and flat.
        let minimum = (low / lot).min(if mandate.allows_side(-1) { -funded } else { 0 });
        let maximum = (high / lot).max(if mandate.allows_side(1) { funded } else { 0 });
        if minimum < -maximum_inventory_lots || maximum > maximum_inventory_lots {
            return Err("Unknown: live inventory obligations exceed model support".into());
        }
        Ok(minimum..=maximum)
    }

    /// Price the currently selected protective reduction on the observed book.
    /// The same exit policy supplies IOC limits, quantities, refusal/backoff and
    /// outstanding-obligation gates. Receipt and future liquidity uncertainty
    /// still belong to the conditional execution kernel.
    pub fn terminal_disposal_depth(&self, maximum_age_ns: u64) -> Result<Option<TerminalDisposalDepth>> {
        let Some((exit, plan)) = self.protective_exit_plan(self.clock_ns, 0)? else {
            return Ok(None);
        };
        let Some(action) = plan.commands.iter().find_map(|command| {
            matches!(command.action, Action::Reduce { .. }).then_some(&command.action)
        }) else {
            return if self.ledger.position == 0 { Ok(None) } else {
                Err(format!("Unknown: terminal depth awaits {}",
                    exit.residual_reason.as_deref().unwrap_or("an applicable reduction")))
            };
        };
        self.terminal_reduction_depth_at(action, self.clock_ns, maximum_age_ns)
            .map(|(depth, _)| Some(depth))
    }

    /// Price an admitted reduce-only request on its pre-attempt facts.
    /// This returns displayed depth at the request limit and signed fee terms.
    pub fn terminal_reduction_depth_at(
        &self, action: &Action, now_ns: u64, maximum_age_ns: u64,
    ) -> Result<(TerminalDisposalDepth, Option<TerminalSweepEvidence>)> {
        self.reduction_depth_for_position(action, now_ns, maximum_age_ns, self.ledger.position)
    }

    fn reduction_depth_for_position(&self, action: &Action, now_ns: u64, maximum_age_ns: u64,
        position: i64) -> Result<(TerminalDisposalDepth, Option<TerminalSweepEvidence>)> {
        use crate::control::interval::Interval;
        let Action::Reduce { side, lots, limit } = action else {
            return Err("terminal depth action is not a reduction".into());
        };
        if now_ns < self.clock_ns || i64::from(*side) != -position.signum() || *lots <= 0 {
            return Err("Unknown: terminal depth request does not reduce the pre-attempt position".into());
        }
        let mark = self.official_mark.as_ref().ok_or("Unknown: terminal depth lacks Official Mark")?;
        if [self.book.receive_ns, mark.receive_ns].into_iter().any(|received| {
            now_ns.checked_sub(received).is_none_or(|age| age > maximum_age_ns)
        }) {
            return Err("Unknown: terminal depth book/Mark cut is stale or in the future".into());
        }
        let contract = &self.config.contract;
        let fees = contract.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(now_ns / 1_000_000))
            .ok_or("Unknown: terminal depth lacks an eligible signed fee schedule")?;
        fees.validate()?;
        let quantity = lots.checked_mul(contract.units().lot).ok_or("terminal depth quantity overflow")?;
        if quantity.unsigned_abs() > position.unsigned_abs() {
            return Err("Unknown: terminal depth request exceeds the pre-attempt position".into());
        }
        let limit_atoms = limit.map(|price| price.checked_mul(contract.units().tick)
            .ok_or("terminal depth limit overflow")).transpose()?;
        let depth = self.book.sweep_prefix(*side, quantity, limit_atoms, self.own_displayed_bounds()?)?;
        let sweep = depth.quote(quantity)?;
        let multiplier = contract.notional_multiplier()?;
        let notional = sweep.gross_product_atoms.checked_mul(multiplier)
            .ok_or("terminal depth notional overflow")?;
        let sweep_evidence = crate::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)
            .and_then(|scale| multiplier.checked_mul(10_i128.pow(u32::from(scale))))
            .map(|cash_18_per_product_atom| TerminalSweepEvidence {
                prefix: depth,
                cash_18_per_product_atom,
                side: *side,
            });
        let money_scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
        let gross = Interval::from_integer(notional).div_positive(money_scale)?;
        let fee = if fees.taker_fee_millibp == 0 || sweep.filled == 0 {
            Interval::point(0.0)
        } else {
            let exact = gross.mul(Interval::from_integer(i128::from(fees.taker_fee_millibp)))?
                .div_positive(Interval::from_integer(crate::contracts::FEE_RATE_DENOMINATOR))?;
            // Each positive fill contains at least one quantity atom. Enclose
            // venue rounding under arbitrary splitting at that precision.
            let rounding = Interval::from_integer(i128::from(sweep.filled))
                .div_positive(Interval::from_integer(10_i128.pow(u32::from(fees.rounding_scale))))?;
            let lower = exact.sub(rounding)?.lower.max(0.0);
            Interval::new(lower, exact.add(rounding)?.upper)?
        };
        let marked = contract.notional(mark.price_atoms, sweep.filled)?;
        let edge = marked.checked_sub(notional)
            .and_then(|value| value.checked_mul(i128::from(*side)))
            .ok_or("terminal depth marked wealth overflow")?;
        let remaining = position.checked_add(i64::from(*side).checked_mul(sweep.filled)
            .ok_or("terminal depth fill overflow")?).ok_or("terminal depth residual position overflow")?;
        Ok((TerminalDisposalDepth {
            book_epoch: self.book.epoch, book_sequence: self.book.sequence,
            book_receive_ns: self.book.receive_ns, mark_receive_ns: mark.receive_ns,
            mark_price_atoms: mark.price_atoms,
            fee_schedule_sha256: crate::joint::controller::fingerprint(fees)?, action: action.clone(),
            opening_position_atoms: position, displayed_fill_atoms: sweep.filled,
            remaining_position_atoms: remaining, unfilled_request_atoms: quantity - sweep.filled,
            fees: fee,
            cash_change: gross.mul(Interval::point(-f64::from(*side)))?.sub(fee)?,
            marked_wealth_change: Interval::from_integer(edge).div_positive(money_scale)?.sub(fee)?,
        }, sweep_evidence))
    }

    /// Construct the inventory boundary directly from authoritative facts.
    /// A settled, unfunded flat lattice has exactly zero future trading wealth,
    /// quadratic variation and Funding under its only admissible policy.
    pub fn local_continuation_from_facts(
        &self, model: &Model, now_ns: u64, through: &crate::control::model::Watermark,
        inputs: crate::control::snapshot::ContinuationInputs<'_>,
        started: std::time::Instant,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<crate::control::snapshot::LocalContinuation> {
        use crate::control::{
            interval::Interval,
            inventory::{InventoryBoundary, InventoryFunding, InventoryTerminal, SolverWork, reserve_solver_buffers},
            reward::ValueVector,
            snapshot::{ContinuationApproximation, LocalContinuation},
        };
        self.check_model_contract(model)?;
        through.validate()?;
        if now_ns != self.clock_ns || !model.evidence_covered_by(through) {
            return Err("Unknown: continuation must start at the committed account and model evidence cut".into());
        }
        let (lattice, maximum_gross_lots) = self.funded_continuation_domain(now_ns, model.support.maximum_inventory_lots)?;
        let settled_flat = lattice == (0..=0) && self.confirmed_flat_disposal(now_ns);
        let end = if settled_flat {
            model.expires_ns
        } else {
            let end = inputs.funding.as_ref().map_err(Clone::clone)?.operating_end_ns;
            if end <= now_ns || end > self.valuation_end(model, now_ns)? {
                return Err("Unknown: Funding horizon exceeds current local coverage".into());
            }
            end
        };
        let remaining = end.checked_sub(now_ns).filter(|&duration| duration > 0)
            .ok_or("Unknown: continuation operating horizon has elapsed")? as f64 / 1e9;
        // The account is reconciled at this cut. Its refresh deadline is input
        // freshness: each use rechecks the current account against the priced
        // lattice and gross domain, so it does not end the continuation.
        self.reconciled(now_ns)?;
        let valid_until_ns = end;
        if !settled_flat {
            let funding_refusal = inputs.funding.as_ref().err().cloned();
            let missing = [
                (inputs.official_mark.is_err(), inputs.official_mark.as_ref().err().map_or("conditional Official Mark risk", String::as_str)),
                (inputs.terminal.is_err(), inputs.terminal.as_ref().err().map_or("authorized conditional terminal exit law", String::as_str)),
            ];
            let missing = missing.iter().filter_map(|&(absent, name)| absent.then_some(name.to_owned())).collect::<Vec<_>>();
            let (Ok(mark), Ok((exit, rows)), Ok(funding_scope), solver) =
                (inputs.official_mark, inputs.terminal, inputs.funding, inputs.solver)
            else {
                let components = missing.iter().map(String::as_str)
                    .chain(funding_refusal.as_deref()).collect::<Vec<_>>().join(", ");
                return Err(format!("Unknown: inventory {}..={} lacks {components}", lattice.start(), lattice.end()));
            };
            let low = rows.first().ok_or("empty terminal exit evidence")?.inventory_lots;
            let high = rows.last().ok_or("empty terminal exit evidence")?.inventory_lots;
            let reachable = self.reachable_inventory_from(&self.execution_obligations()?)?;
            let lot = self.config.contract.units().lot;
            if !lattice.contains(&low) || !lattice.contains(&high) || low > 0 || high < 0
                || reachable.0 / lot < low || reachable.1 / lot > high
            {
                return Err("terminal evidence does not cover current reachable inventory".into());
            }
            let lattice = low..=high;
            solver.validate()?;
            let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(model, now_ns)?;
            // Structural ends only: the next official settlement window and
            // the clock proof that maps it. Forecast age is rechecked at use.
            let valid_until_ns = valid_until_ns
                .min(earliest_ns).min(clock.valid_until_ns.unwrap_or(now_ns));
            let model_sha = model.sha256()?;
            let cut_sha = self.working_transition_cut()?;
            let authorization_sha = self.authorization_identity()?.to_owned();
            if !through.covers(&mark.through)
                || !through.covers(&exit.through)
            {
                return Err("Unknown: continuation inputs exceed the committed evidence watermark".into());
            }
            if exit.model_sha256 != model_sha || exit.authorization_sha256 != authorization_sha
                || Some(exit.disposal_cutoff_ns) != self.config.mandate.disposal_cutoff_ns || exit.operating_end_ns != end
            {
                return Err("Unknown: terminal exit law does not match the current model, authorization and operating end".into());
            }
            // The propagated request total includes the authorized disposal policy.
            let request_horizon_ms = exit.disposal_cutoff_ns.checked_sub(now_ns)
                .ok_or("Unknown: disposal request horizon has elapsed")?.div_ceil(1_000_000);
            let maximum_command_attempts = self.config.requests.maximum_command_attempts(
                request_horizon_ms,
                clock.accounting_time_policy.ok_or("Unknown: request bound lacks its accounting-time policy")?,
            )?;
            funding_scope.through.validate()?;
            if !through.covers(&funding_scope.through) || funding_scope.model_sha256 != model_sha
                || funding_scope.authorization_sha256 != authorization_sha
                || funding_scope.valuation_cut_sha256 != cut_sha || funding_scope.operating_end_ns != end
                || !crate::control::model::is_sha256(&funding_scope.schedule_sha256)
            {
                return Err("Unknown: horizon Funding evidence does not match the valuation or operating horizon".into());
            }
            if funding_scope.first_excluded_earliest_ns <= end {
                return Err("Unknown: Funding calendar does not exclude another settlement through the operating end".into());
            }
            let valid_until_ns = valid_until_ns.min(funding_scope.valid_until_ns)
                .min(funding_scope.settlements.last().map_or(end, |next| next.earliest_ns));
            if valid_until_ns <= now_ns {
                return Err("Unknown: continuation order or Funding evidence has expired".into());
            }
            // The control is used only between its installation and its
            // validity end, which both count from this cut. A solve that
            // spends the whole window installs an expired control; spend at
            // most half of it, so the published control is usable for at
            // least as long as it took to solve.
            let mut work = crate::control::inventory::ResourceLimitedWork::new(solver.maximum_solver_work, check_solver_resources, started, crate::control::inventory::ResourceLimitedWork::budget(now_ns, valid_until_ns))?;
            let funding = if end < earliest_ns {
                let expected = Self::no_settlement_schedule_sha(through, forecast, clock, (earliest_ns, latest_ns), end)?;
                if !funding_scope.settlements.is_empty() || funding_scope.first_excluded_earliest_ns != earliest_ns
                    || funding_scope.schedule_sha256 != expected
                {
                    return Err("Unknown: empty Funding horizon does not match the committed next settlement".into());
                }
                Vec::new()
            } else {
                let next = funding_scope.settlements.last()
                    .filter(|next| next.earliest_ns > now_ns && next.earliest_ns <= earliest_ns && next.latest_ns >= latest_ns)
                    .ok_or("Unknown: horizon Funding evidence lacks the next official settlement")?;
                let forecast_rate = forecast.rate_interval()?;
                if next.rate.lower > forecast_rate.lower || next.rate.upper < forecast_rate.upper {
                    return Err("Unknown: horizon Funding rate does not enclose the current forecast".into());
                }
                let state_count = usize::try_from(i128::from(*lattice.end()) - i128::from(*lattice.start()) + 1)
                    .map_err(|_| "Funding inventory lattice size overflow")?;
                let count = funding_scope.settlements.len();
                let cash_count = state_count.saturating_mul(count);
                work.charge(cash_count.saturating_add(count))?;
                reserve_solver_buffers(&mut work, &[
                    (count, std::mem::size_of::<InventoryFunding>()),
                    (cash_count, std::mem::size_of::<Interval>()),
                ])?;
                work.reserve(1 << 16)?;
                let mut previous = None;
                let mut funding = Vec::with_capacity(count);
                for settlement in &funding_scope.settlements {
                    if !crate::control::model::is_sha256(&settlement.rate_evidence_sha256) {
                        return Err("Unknown: a Funding settlement lacks independent signed rate evidence".into());
                    }
                    if settlement.earliest_ns <= now_ns || settlement.earliest_ns > settlement.latest_ns
                        || settlement.latest_ns > end
                        || previous.is_some_and(|time| settlement.latest_ns >= time)
                    {
                        return Err("Unknown: Funding windows must be disjoint, ordered and within the operating horizon".into());
                    }
                    previous = Some(settlement.earliest_ns);
                    let cash_per_long_lot = self.inventory_funding_cash_per_long_lot(model, settlement.rate)?;
                    let cash_by_state = lattice.clone().map(|lots| {
                        cash_per_long_lot.mul(Interval::from_integer(i128::from(lots)))
                            .map(|support| support.hull(Interval::point(settlement.cash.at(lots))))
                    }).collect::<Result<Vec<_>>>()?;
                    funding.push(InventoryFunding {
                        earliest_ns: settlement.earliest_ns,
                        earliest_remaining_seconds: (end - settlement.earliest_ns) as f64 / 1e9,
                        settlement_ns: settlement.latest_ns,
                        remaining_seconds: (end - settlement.latest_ns) as f64 / 1e9,
                        cash_by_state,
                        cash: settlement.cash.clone(),
                    });
                }
                funding
            };
            let (terminal_exit, terminal) = crate::control::terminal::TerminalExitEvidence::evaluate(
                exit, rows, lattice.clone(), self.official_mark_support_money_per_lot(model)?,
                self.official_mark_point_money_per_lot()?, &mut work,
            )?;
            let boundary = InventoryBoundary {
                terminal, funding,
                poisson_tail_tolerance: solver.poisson_tail_tolerance,
                maximum_solver_work: solver.maximum_solver_work,
                maximum_command_attempts,
            };
            let evidence_sha256 = crate::joint::controller::fingerprint(&(
                "continuation-facts-v6", through, &cut_sha, &mark, &terminal_exit,
                &funding_scope, &boundary, now_ns, valid_until_ns,
            ))?;
            let continuation = LocalContinuation {
                evidence_sha256, market_parameters_sha256: model.market.parameters_sha256.clone(),
                operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
                maximum_remaining_seconds: remaining, maximum_gross_lots, maximum_order_portfolio_lots: maximum_gross_lots,
                approximation: ContinuationApproximation::ProvisionalRenewal,
                official_mark_risk: Some(mark), terminal_exit: Some(terminal_exit), inventory_boundary: boundary,
                funding_evidence: Some(funding_scope),
            };
            continuation.validate_inputs()?;
            self.check_official_mark_risk_units(&continuation)?;
            self.check_inventory_funding_at(model, &continuation, now_ns, lattice)?;
            return Ok(continuation);
        }
        // The exact flat policy has no event transitions and no
        // approximation error.
        let boundary = InventoryBoundary {
            terminal: vec![InventoryTerminal {
                lots: 0,
                disposal: ValueVector::zero(),
                arriving_potential_money: Interval::point(0.0),
                point: Some(ValueVector::zero()),
                wealth: Some(crate::control::inventory::TerminalWealthMoments {
                    mean: Interval::point(0.0),
                    second: Interval::point(0.0),
                    support: Interval::point(0.0),
                }),
            }],
            poisson_tail_tolerance: f64::EPSILON,
            maximum_solver_work: usize::MAX,
            maximum_command_attempts: 0,
            funding: Vec::new(),
        };
        let continuation = LocalContinuation {
            evidence_sha256: crate::joint::controller::fingerprint(&(
                through, self.working_transition_cut()?, &model.market.parameters_sha256,
                &boundary, now_ns, valid_until_ns, end,
            ))?,
            market_parameters_sha256: model.market.parameters_sha256.clone(),
            operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
            maximum_remaining_seconds: remaining, maximum_gross_lots: 0, maximum_order_portfolio_lots: 0,
            approximation: ContinuationApproximation::ExactSettledFlat,
            official_mark_risk: None, terminal_exit: None, funding_evidence: None, inventory_boundary: boundary,
        };
        continuation.validate()?;
        self.check_inventory_funding_at(model, &continuation, now_ns, lattice)?;
        Ok(continuation)
    }

    /// Enumerate the common quote geometry before applying lot-specific gates.
    /// The control inputs of the reference quote surface: the actual-cut
    /// caps do not apply at another inventory coordinate, each quote is
    /// gated later at its own price and reachable domain.
    fn reference_surface_inputs<'a>(
        &self,
        mut inputs: ControlInputs<'a>,
        model: &Model,
        lattice: &std::ops::RangeInclusive<i64>,
        continuation: &crate::control::snapshot::LocalContinuation,
    ) -> ControlInputs<'a> {
        let max = model.support.maximum_order_lots
            .min(lattice.end().saturating_sub(*lattice.start()))
            .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
            .min(i64::from(continuation.maximum_gross_lots));
        inputs.bid_lots = self.config.mandate.allows_side(1).then_some(max);
        inputs.ask_lots = self.config.mandate.allows_side(-1).then_some(max);
        inputs
    }

    fn inventory_reference_candidates(
        &self,
        inputs: ControlInputs<'_>,
        model: &Model,
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<(Vec<crate::control::select::Candidate>, [bool; 2])> {
        let (mut candidates, mut complete) = crate::control::select::quote_candidates_with_work(&inputs, model, work)?;
        candidates.retain(|candidate| {
            candidate.requests <= inputs.request_headroom
                && matches!(candidate.plan.commands.as_slice(), [command]
                    if matches!(command.action, Action::Post { .. }))
        });
        // The reference strategy only supplies a valid continuation bound:
        // any reference policy gives rigorous values, a better one gives
        // tighter values. Live decisions still search every legal size. At
        // each price the reference considers the smallest generated size,
        // the dyadic sizes and the largest one, so the scan grows with the
        // logarithm of the size range instead of the range itself. A side
        // whose sizes were thinned no longer claims a complete surface.
        let geometry = |candidate: &crate::control::select::Candidate| match candidate.kind {
            crate::control::select::CandidateKind::Post { side, price_ticks, lots } => Some((side, price_ticks, lots)),
            _ => None,
        };
        let mut kept = Vec::with_capacity(candidates.len());
        let mut thinned = [false; 2];
        for (index, candidate) in candidates.iter().enumerate() {
            let Some((side, price, lots)) = geometry(candidate) else { continue };
            let same_price = |other: Option<&crate::control::select::Candidate>| {
                other.and_then(geometry).is_some_and(|(s, p, _)| s == side && p == price)
            };
            let first = !same_price(index.checked_sub(1).and_then(|i| candidates.get(i)));
            let last = !same_price(candidates.get(index + 1));
            let keep = first || last || (lots > 0 && (lots as u64).is_power_of_two());
            if keep {
                kept.push(index);
            } else {
                thinned[usize::from(side > 0)] = true;
            }
        }
        if kept.len() < candidates.len() {
            let mut index = 0;
            let keep = kept.into_iter().collect::<std::collections::BTreeSet<_>>();
            candidates.retain(|_| { let k = keep.contains(&index); index += 1; k });
            for (covered, thinned) in complete.iter_mut().zip(thinned) {
                *covered &= !thinned;
            }
        }
        Ok((candidates, complete))
    }

    /// Solve the reference on the Learner's account cut (#407 K5/K6): the
    /// Wait law of every inventory and the cycle of every legal quote from
    /// one public review, the reference policy and its values
    /// (`InventoryPolicy::improve_reference_smdp`), and the queue service law
    /// of the same review. A provisional continuation comes back as the
    /// published local review; the exact settled flat one has none.
    pub fn solve_inventory_reference(
        &self,
        now_ns: u64,
        model: &Model,
        continuation: &crate::control::snapshot::LocalContinuation,
        through: &crate::control::model::Watermark,
        constraints: &crate::control::reward::OperatingConstraints,
        review_seconds: f64,
        certified_until_ns: u64,
        started: std::time::Instant,
        check_solver_resources: fn(usize) -> Result<()>,
        source: Option<&crate::control::snapshot::LocalContinuation>,
        improve: bool,
        cache: &mut crate::control::smdp::ReferenceSolveCache,
    ) -> Result<(Option<crate::control::snapshot::LocalContinuation>, crate::control::inventory::InventoryValues)> {
        use crate::control::inventory::{InventoryState, ResourceLimitedWork, SolverWork, WarmStart, reserve_solver_items};
        use crate::control::select::{reference_quotes, reference_review};
        use crate::control::snapshot::ContinuationApproximation;
        use crate::joint::controller::fingerprint;
        crate::control::performance::note(crate::control::performance::Operation::InventoryReference);
        check_solver_resources(0)?;
        let provisional_renewal = match &continuation.approximation {
            ContinuationApproximation::LocalReview { .. } =>
                return Err("Unknown: inventory solve requires fresh provisional inputs".into()),
            ContinuationApproximation::ProvisionalRenewal => true,
            ContinuationApproximation::ExactSettledFlat => false,
        };
        continuation.validate_inputs()?;
        self.check_model_contract(model)?;
        through.validate()?;
        if now_ns != self.clock_ns || !model.evidence_covered_by(through)
            || continuation.official_mark_risk.as_ref().is_some_and(|risk| !through.covers(&risk.through))
        {
            return Err("Unknown: inventory inputs exceed the committed account and model evidence cut".into());
        }
        self.check_official_mark_risk_units(continuation)?;
        if let Some(exit) = &continuation.terminal_exit
            && (exit.scope.model_sha256 != model.sha256()?
                || exit.scope.authorization_sha256 != self.authorization_identity()?
                || Some(exit.scope.disposal_cutoff_ns) != self.config.mandate.disposal_cutoff_ns
                || self.check_mark_valuation_domain(exit.opening_mark_money_per_lot).is_err()
                || !through.covers(&exit.scope.through))
        {
            return Err("Unknown: terminal exit evidence does not cover the current model, authorization, opening Mark domain or WAL cut".into());
        }
        if !continuation.applies(&model.market.parameters_sha256, model.expires_ns, now_ns) {
            return Err("Unknown: inventory continuation does not cover the model and current cut".into());
        }
        let valuation_cut_sha256 = self.working_transition_cut()?;
        self.check_model_available()?;
        let installed = self.model.as_ref().ok_or("Unknown: reference inventory has no installed model")?;
        if !model.market.shares_memory_basis(&installed.market) {
            return Err("Unknown: candidate model needs a new market memory epoch".into());
        }
        // The covariates are those of the committed facts (`refresh_market`).
        let market = self.market.as_deref().ok_or("Unknown: reference inventory lacks market state")?;
        if let Some(reason) = &market.degraded {
            return Err(format!("Unknown: reference inventory lacks covered market memory: {reason}"));
        }
        let account = self.control_account_cut(now_ns)?;
        let inputs = self.control_inputs_for_model(model, market, now_ns, &account)?;
        let lattice = self.inventory_lattice_from(
            now_ns, model.support.maximum_inventory_lots, continuation.maximum_gross_lots, account.reachable, account.margin(),
        )?;
        let low = continuation.inventory_boundary.terminal.first().ok_or("empty terminal boundary")?.lots;
        let high = continuation.inventory_boundary.terminal.last().ok_or("empty terminal boundary")?.lots;
        if !lattice.contains(&low) || !lattice.contains(&high)
            || inputs.reachable_inventory_lots.iter().any(|q| *q < low || *q > high) {
            return Err("reference inventory outside funded exit evidence".into());
        }
        let lattice = low..=high;
        if certified_until_ns <= now_ns || certified_until_ns > continuation.valid_until_ns {
            return Err("invalid inventory reference certification window".into());
        }
        let remaining = crate::control::interval::Interval::new(
            (continuation.operating_end_ns - certified_until_ns) as f64 / 1e9,
            (continuation.operating_end_ns - now_ns) as f64 / 1e9,
        )?;
        let review_duration_ns = (review_seconds * 1e9).ceil() as u64;
        let latest_review_ns = certified_until_ns.min(inputs.funding_review_limit_ns.saturating_sub(1));
        let review_end_ns = now_ns.saturating_add(review_duration_ns).min(latest_review_ns);
        if review_end_ns <= now_ns {
            return Err("Unknown: no reference review time remains before Funding or publication expiry".into());
        }
        // The longest review a live decision under this publication makes:
        // its reviews end by this one's end (`select::live_decision`'s
        // `latest_review_ns`), so the reads of V below a clock reach back at
        // most this far, then the queue law's reads after it. Not the
        // authorization's review time, which the certification and the next
        // Funding window cut.
        let review_window_seconds = (review_end_ns - now_ns) as f64 / 1e9;
        self.check_inventory_funding_at(model, continuation, now_ns, lattice.clone())?;
        let contract = &self.config.contract;
        let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
        let settlement = &continuation.inventory_boundary;
        // The published control is usable from its installation to the end
        // of this window, both counted from this cut: spend at most half of
        // it, so the control stays usable at least as long as it took.
        let mut work = ResourceLimitedWork::new(settlement.maximum_solver_work, check_solver_resources, started,
            ResourceLimitedWork::budget(now_ns, certified_until_ns))?;
        let count = usize::try_from(i128::from(*lattice.end()) - i128::from(*lattice.start()) + 1)
            .map_err(|_| "inventory lattice exceeds solver budget")?;
        work.charge(count)?;
        reserve_solver_items::<crate::control::inventory::InventoryState>(&mut work, count.saturating_mul(4))?;
        let mut review = reference_review(
            &inputs, model, continuation, review_end_ns, &mut cache.public_kernel, &mut work,
        )?;
        let factors = &mut cache.factors;
        // The queue service law of this review and its continuation, which
        // value every reference cycle and are published for the live
        // decision (#407 K6). The continuation covers the queue positions an
        // order at the touch can have: the displayed lots of the best level
        // of each side, or of the next one (the touch after it recedes), and
        // the largest own order behind them. The largest own order is the
        // largest the account can hold: the support and the exchange cap
        // bound it only above the funded gross domain of this continuation.
        // Without the law (no released removal law, no funded own order, or
        // the solve's resources) no reference cycle has a continuation
        // (final design §12: a missing base law is reported, not replaced):
        // every state waits, and that reference and its values are still
        // published with the reason.
        let in_flight_seconds = model.execution.confirmation_latency.as_ref()
            .map_or(0.0, |latency| latency.in_flight_seconds());
        // The calendar nodes at which each cycle is also cut
        // (`kernel::CycleTruncation`), read by the finite-horizon values
        // (`InventoryPolicy::finite_horizon_values`, final design §10), are
        // the queue service law's: from the one cell (0, horizon], each cell
        // halved while it moves a lot's law by more than the ranking
        // resolves, ending where every cycle has ended
        // (`kernel::CalendarRequest`). Before that law exists the stages are
        // estimated on the source law's nodes (the one cell without one).
        let horizon = continuation.maximum_remaining_seconds;
        let first_nodes: Vec<f64> = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { calendar, .. } => Some(calendar.seconds().to_vec()),
            _ => None,
        }).filter(|nodes| !nodes.is_empty()).unwrap_or_else(|| vec![horizon]);
        let lot = self.config.contract.units().lot;
        let own_lots = model.support.maximum_order_lots
            .min(self.config.contract.limits.max_quantity / lot)
            .min(i64::from(continuation.maximum_gross_lots));
        let deepest = |levels: &mut dyn Iterator<Item = (&i64, &i64)>| levels.take(2)
            .map(|(_, quantity)| *quantity / lot).max().unwrap_or(0).saturating_add(own_lots);
        // The positions the live decision asked of the source's queue law
        // (`QueueServiceLaw::requested_positions`, registered off its own
        // thread and solved by the Learner while that law serves) carry to
        // the new law: R3, background requests merged, the coverage still
        // applicable kept, so a law that replaces another does not drop them.
        let source_queue_law = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { queue_law: Some(law), .. } => Some(std::sync::Arc::clone(law)),
            _ => None,
        });
        let requested = source_queue_law.as_ref().map(|law| law.requested_positions());
        let position_limits = queue_position_limits(
            [deepest(&mut self.book.asks.iter()), deepest(&mut self.book.bids.iter().rev())], requested);
        // The others' displayed lots at each touch: the level the lots ahead
        // of a position leave from (`QueueRemovalLaw::ahead_rate`).
        let tick = self.config.contract.units().tick;
        let others_at = |best: Option<(&i64, &i64)>, side: i8| best.map_or(0, |(price, quantity)| {
            let own: i64 = self.execution.orders.values()
                .filter(|order| order.resting && order.side == side && order.price_ticks.checked_mul(tick) == Some(*price))
                .map(|order| order.remaining_lots).sum();
            (*quantity / lot - own).max(0)
        });
        let level_lots = [others_at(self.book.asks.iter().next(), -1), others_at(self.book.bids.iter().next_back(), 1)];
        // The time plan of the rest of the solve (`SolvePlan`), from here to
        // the solve's deadline: the review, done above (one pass over the
        // market law, the same the live decision builds at every decision),
        // and the quote surface give the sizes its estimates are made of. Each estimate is the work
        // the stage charges, in the solver's own units:
        // - the queue continuation: every position to its limits at the work
        //   of one position (`queue_continuation_work`);
        // - the Wait laws: one pass over the review's rows per state;
        // - the scan: per quote, the rows and the continuation of each lot;
        // - the improvement: per state and quote a legality search and a
        //   cycle law over its fills, for the improving round and the round
        //   that finds no state improving (a policy iteration has both);
        // - the materialization: one scan of one quote per state;
        // - each calendar evaluation (`calendar::calendar_values`): per
        //   segment between settlements, the calendar times until every
        //   cycle read has ended (about one per calendar node, past which
        //   the segment settles on its affine line), and the read window's,
        //   each over every state's node cells and fills;
        // - the opportunity law: band solves of the fills' width.
        let rows = review.row_count() as f64;
        // The quote surface the candidates visit, and the reference posts
        // kept of it (per price only some sizes), which the scan and the
        // improvement value (`select::quote_surface_size`).
        let surface_inputs = self.reference_surface_inputs(inputs.clone(), model, &lattice, continuation);
        let rejection = crate::control::fill::post_rejection_support(&model.execution, [], None).share;
        let bootstrap_wait = source.is_none() && rejection.lower != rejection.upper;
        let posts = if bootstrap_wait {
            0.0
        } else {
            crate::control::select::quote_surface_size(&surface_inputs, model).1
        };
        let states = count as f64;
        let fills = own_lots.max(1) as f64;
        // The stages after the queue continuation are estimated on its first
        // nodes here and again on the nodes its law chose (below); the
        // refinement is not known before it runs.
        // The queue stage: the tables to the displayed depth, without a
        // calendar. The queue calendar's own stage (solved near a boundary,
        // `inventory::ValueWindows::calendar`): the tables to the positions
        // the reference reads at the source calendar's nodes (here at most
        // the displayed depth; again below on the posts kept), the kernel's
        // own estimate of the solve its order starts from.
        let queue_work = model.execution.queue_removal.as_ref().filter(|_| own_lots >= 1)
            .and_then(|removal| review.queue_continuation_work(in_flight_seconds, 0, position_limits, removal, own_lots, level_lots))
            .unwrap_or(0.0);
        let calendar_stage_work = |need: [i64; 2]| model.execution.queue_removal.as_ref().filter(|_| own_lots >= 1)
            .and_then(|removal| review.queue_continuation_work(in_flight_seconds, first_nodes.len(), need, removal, own_lots, level_lots))
            .unwrap_or(0.0);
        let calendar_solve = calendar_stage_work(position_limits);
        let segments = (settlement.funding.len() + 1) as f64;
        // A reference cycle per post (`InventoryReview::reference_cycle_work`),
        // at the largest order behind the displayed depth, and each calendar
        // evaluation (`calendar::calendar_values`): per segment and calendar
        // time (the step's and the nodes'), every state's cells below it and
        // its fills.
        let estimates = |nodes: &[f64], review: &crate::control::kernel::InventoryReview| -> (f64, f64) {
            let cycle = review.reference_cycle_work(
                &model.execution, in_flight_seconds, nodes, own_lots, position_limits[0].max(position_limits[1]),
            ).unwrap_or(0.0);
            let count = nodes.len().max(1) as f64;
            (cycle, (segments + 1.0) * count * states * count * (fills + 1.0))
        };
        let (cycle_work, calendar) = estimates(&first_nodes, &review);
        // The source reference this solve starts from (#407 K5, 后台最小估值):
        // its published policy and choices, on the same lattice. With it the
        // published policy is first evaluated under this cut's laws (each
        // published quote and its runner-up valued at its own state) and
        // kept; improvement, when asked, then starts from that policy and
        // replaces it only with a higher value at the current inventory.
        let warm = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { policy, choices, .. }
                if source.inventory_boundary.terminal.iter().map(|state| state.lots).eq(lattice.clone())
                    && policy.len() == count && choices.len() == count => Some((policy.clone(), choices.clone())),
            _ => None,
        });
        let improve = improve || warm.is_none();
        let opportunity_work = states * (fills + 1.0) * (fills + 1.0);
        // The scan and the improvement are estimated again from the posts
        // actually kept.
        // The candidates are not a share of the plan (#660 C2(1)): every later
        // stage reads them and they are a small O(prices × sizes) pass, so
        // they take what they need within the solve's own deadline first,
        // and the stages of the solve's mode share the time left. Their
        // estimate is in units of the surface, not of the later stages'
        // work: as a share it gave them a fraction of a millisecond and a
        // cold solve no candidate at all.
        let mut stages = vec![("queue continuation", queue_work), ("waiting laws", states * rows)];
        if warm.is_some() {
            stages.extend([
                ("evaluation", 2.0 * states * (rows + fills)),
                ("evaluation queue calendar", calendar_solve),
                ("evaluation calendar values", calendar),
                ("evaluation calendar values of the reverted policy", calendar),
                ("evaluation opportunity law", opportunity_work),
            ]);
        }
        if improve {
            stages.extend([
                ("quote scan", posts * (rows + fills + cycle_work)),
                ("policy improvement", 2.0 * states * posts * (posts.max(1.0).log2() + 1.0 + fills)),
                ("materialization", 2.0 * states * (rows + fills + cycle_work)),
                ("queue calendar", calendar_solve),
                ("calendar values", calendar),
                ("calendar values of the reverted policy", calendar),
                ("opportunity law", opportunity_work),
            ]);
        }
        // The stages weighed by what they needed in the last solve as they
        // ran (#660 C2): its own estimates over- or under-state a stage by
        // factors the measure does not.
        let last_measures: &[crate::control::inventory::StageMeasure] = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { solve, .. } => Some(&solve.stages[..]),
            _ => None,
        }).unwrap_or(&[]);
        let mut plan = crate::control::inventory::SolvePlan::new(
            work.time_left().map(|left| std::time::Instant::now() + left), stages, last_measures,
        )?;
        eprintln!("inventory reference: plan from {} ms, estimated work {:?}", started.elapsed().as_millis(), plan.stages());
        // The candidates, on the solve's own budget. Past its deadline or its
        // resources the solve keeps what it can still value: with a source
        // reference, the posts of its published policy (each still judged
        // legal at its own state below), so that policy is evaluated under
        // this cut's laws as before; without one, no post, and every state
        // waits (reported: `ReferenceSolveReport::budget_stops`).
        // The point regenerative solver cannot materialize a Post on an
        // interval. Preserve the budget for publishing the initial Wait
        // values and the queue continuation consumed by Live.
        let enumerated = if bootstrap_wait {
            eprintln!("inventory reference: bootstrapping Wait; point Post cycles are unvalued on rejection support {rejection:?}");
            Ok((Vec::new(), [false; 2]))
        } else {
            self.inventory_reference_candidates(surface_inputs.clone(), model, &mut work)
        };
        let candidates_by_budget = matches!(&enumerated, Err(reason) if crate::control::inventory::solver_resource_exhausted(reason));
        let (candidates, surface_complete_by_side) = match enumerated {
            Ok(enumerated) => enumerated,
            Err(reason) if crate::control::inventory::solver_resource_exhausted(&reason) => {
                // Only the source posts this cut would itself generate
                // (final design §9: only legal generated candidates are
                // compared), each still judged legal at its own state below.
                let mut posts = Vec::new();
                for quote in warm.as_ref().map_or(&[][..], |(policy, _)| &policy[..]).iter().flatten() {
                    if crate::control::select::post_generated(&surface_inputs, model, quote.side, quote.price_ticks, quote.lots)? {
                        posts.push((quote.side, quote.price_ticks, quote.lots));
                    }
                }
                // The surface order: buys before sells, then price and size.
                posts.sort_unstable_by_key(|&(side, price, lots)| (std::cmp::Reverse(side), price, lots));
                posts.dedup();
                eprintln!("inventory reference: candidates stopped ({reason}); {} posts of the source policy this cut generates kept", posts.len());
                (posts.into_iter().map(|(side, price, lots)| crate::control::select::post_candidate(
                    side, price, lots, inputs.next_order_id, inputs.next_command_id,
                )).collect(), [false; 2])
            }
            Err(reason) => return Err(reason),
        };
        eprintln!("inventory reference: {} candidates over {} states (quote surface complete by side {:?}), {} ms since solve start",
            candidates.len(), count, surface_complete_by_side, started.elapsed().as_millis());
        let (health, base_margin, base_worst_price) = account.funded_account.as_ref()
            .ok_or("Unknown: reference quote requires reconciled account margin")?;
        // These gates depend on the frozen market, model and authorization cut.
        work.charge(candidates.len())?;
        reserve_solver_items::<&crate::control::select::Candidate>(&mut work, candidates.len())?;
        let mut reference_posts = Vec::with_capacity(candidates.len());
        reference_posts.extend(candidates.iter().filter(|candidate| {
            matches!(candidate.kind, crate::control::select::CandidateKind::Post { .. })
        }));
        // The scan and the improvement from the posts kept.
        let kept = reference_posts.len() as f64;
        // (A stage weighed by its last measure keeps that weight.)
        if plan.plans("quote scan") {
            plan.reestimate("quote scan", kept * (rows + fills + cycle_work))?;
            plan.reestimate("policy improvement", 2.0 * states * kept * (kept.max(1.0).log2() + 1.0 + fills))?;
        }
        // The surface emits buys before sells, then ascending prices and sizes.
        // Filtering keeps that order. Check it once before using binary searches.
        let post_key = |candidate: &crate::control::select::Candidate| match candidate.kind {
            crate::control::select::CandidateKind::Post { side, price_ticks, lots } =>
                Some((std::cmp::Reverse(side), price_ticks, lots)),
            _ => None,
        };
        work.charge(reference_posts.len())?;
        if reference_posts.windows(2).any(|pair| post_key(pair[0]) >= post_key(pair[1])) {
            return Err("reference posts are not strictly ordered by quote geometry".into());
        }
        // The SMDP scan visits quotes nearest each side's touch first, so a
        // state's share of the scan reaches the prices that can fill.
        work.charge(reference_posts.len().saturating_mul(usize::BITS as usize))?;
        reserve_solver_items::<usize>(&mut work, reference_posts.len())?;
        let mut reference_order: Vec<usize> = (0..reference_posts.len()).collect();
        reference_order.sort_by_key(|&at| match post_key(reference_posts[at]) {
            Some((std::cmp::Reverse(side), price, lots)) => {
                let away = if side > 0 { inputs.touch.bid_ticks - price } else { price - inputs.touch.ask_ticks };
                (away.unsigned_abs(), lots, side)
            }
            None => (u64::MAX, i64::MAX, 0),
        });
        let mark = inputs.touch.margin_mark_atoms;
        let buy_obligations = i128::from(account.reachable.1 / inputs.lot_atoms) - i128::from(inputs.inventory_lots);
        let sell_obligations = i128::from(inputs.inventory_lots) - i128::from(account.reachable.0 / inputs.lot_atoms);
        // What the reference's cycles read of the calendar
        // (`kernel::CalendarRequest`):
        // - per side, the deepest queue position a kept post reads: the
        //   others' displayed lots at its price plus its lots (a post behind
        //   its touch has no cycle);
        // - the total variation a cell may move a lot's law by: the ranking
        //   resolves one tick on one lot (the smallest reward between two
        //   adjacent price candidates), and a moved lot reads values across
        //   the range of the terminal disposal over the lattice, so a cell
        //   moves a value by at most its variation times that range. A
        //   variation is at most 1.
        let mut need = [0_i64; 2];
        // And per side, the positions each kept post's cycle reads: from the
        // first lot behind the others' displayed lots to its last.
        let mut reads: [Vec<(i64, i64)>; 2] = [Vec::new(), Vec::new()];
        for candidate in &reference_posts {
            let crate::control::select::CandidateKind::Post { side, price_ticks, lots } = candidate.kind else { continue };
            if if side > 0 { price_ticks < inputs.touch.bid_ticks } else { price_ticks > inputs.touch.ask_ticks } {
                continue;
            }
            if let Some(ahead) = crate::control::select::others_depth_lots(&inputs, side, price_ticks) {
                let at = usize::from(side > 0);
                let last = ahead.saturating_add(lots).min(position_limits[at]);
                need[at] = need[at].max(last);
                if ahead < last {
                    reads[at].push((ahead.saturating_add(1), last));
                }
            }
        }
        let resolution = contract.notional(inputs.tick_atoms, inputs.lot_atoms)? as f64 / money_scale;
        let terminal_scores: Vec<f64> = settlement.terminal.iter()
            .filter(|state| lattice.contains(&state.lots))
            .filter_map(|state| state.point.as_ref().and_then(|point| crate::control::inventory::point_score(constraints, point)))
            .collect();
        let terminal_range = terminal_scores.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - terminal_scores.iter().copied().fold(f64::INFINITY, f64::min);
        // The tables' stop target without a separate error target (`refine`):
        // the running mass that moves a value by one tick on one lot across
        // the terminal disposal's range.
        let first_target = if terminal_range.is_finite() && terminal_range > resolution { resolution / terminal_range } else { 1.0 };
        for stage in ["queue calendar", "evaluation queue calendar"] {
            if plan.plans(stage) {
                plan.reestimate(stage, calendar_stage_work(need))?;
            }
        }
        // One public review of this cut: every Wait law and every cycle, first
        // without a calendar. The calendar is solved only when a published
        // policy's values are near a boundary (`inventory::ValueWindows`):
        // far from every boundary they are the long-run reference within the
        // embedded chain's transient bound (`control::transient`).
        let queue_end = plan.begin("queue continuation", &work)?;
        let source_solve = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { solve, .. } => Some(std::sync::Arc::clone(solve)),
            _ => None,
        });
        let queue_law = match model.execution.queue_removal.as_ref() {
            _ if own_lots < 1 => Err("Unknown: the continuation funds no own order".to_owned()),
            Some(removal) => review.queue_service_law(
                in_flight_seconds, removal, own_lots, level_lots, position_limits, None,
                source_queue_law.as_deref(), &model.execution, queue_end, &mut work,
            ),
            None => Err("Unknown: no released law of the queue ahead leaving without a trade".to_owned()),
        };
        // At a renewal the source's calendar (the one its reference cycles
        // were solved on, `LocalReview::calendar`; the published queue law
        // carries none) starts the order and panels and its measured cost
        // bounds the first solve (`kernel::CalendarRequest::previous`).
        let source_calendar = source.and_then(|source| match &source.approximation {
            ContinuationApproximation::LocalReview { calendar, .. } if !calendar.seconds().is_empty() => Some(calendar.clone()),
            _ => None,
        });
        eprintln!("inventory reference: calendar request, if one is needed: need {need:?}, read ranges ask {:?} bid {:?}", reads[0], reads[1]);
        let queue_by_budget = queue_law.as_ref().is_ok_and(|law| law.continuation_ended_by_budget());
        let (queue_law, queue_law_unavailable) = match queue_law {
            Ok(law) => (Some(law), None),
            Err(reason) => {
                eprintln!("inventory reference: no queue service law, every state waits: {reason}");
                (None, Some(reason))
            }
        };
        plan.begin("waiting laws", &work)?;
        let previous_wait = cache.wait_rows.as_ref().filter(|rows| rows.matches(&review, constraints));
        let mut next_wait = crate::control::kernel::ReferenceWaitRows::new(
            &review, constraints, *lattice.start(), count, &mut work,
        )?;
        let mut states = Vec::with_capacity(count);
        for lots in lattice.clone() {
            work.charge(1)?;
            let index = settlement.terminal.binary_search_by_key(&lots, |state| state.lots)
                .map_err(|_| "Unknown: terminal disposal does not cover the reference lattice")?;
            let waiting_position = lots.checked_mul(inputs.lot_atoms)
                .ok_or("reference waiting exposure overflow")?;
            let waiting_capital_atoms = contract.position_margin_at_mark(waiting_position, mark)?;
            let waiting_money_units = 10_i128
                .checked_pow(u32::from(contract.money_decimals))
                .ok_or("reference waiting money scale overflow")?;
            let waiting_capital_bounds = Interval::from_integer(waiting_capital_atoms)
                .div_positive(Interval::from_integer(waiting_money_units))?;
            let waiting_capital = waiting_capital_atoms as f64 / money_scale;
            let wait_law = match previous_wait.and_then(|rows| {
                rows.get(lots, waiting_capital, waiting_capital_bounds)
            }) {
                Some(wait) => wait,
                None => review.wait_law(
                    lots,
                    waiting_capital,
                    waiting_capital_bounds,
                    constraints,
                    &mut work,
                )?,
            };
            if let Some(rows) = &mut next_wait {
                rows.push(waiting_capital, waiting_capital_bounds, wait_law);
            }
            states.push(InventoryState {
                lots,
                wait: wait_law.point,
                wait_rate_bounds: wait_law.rate_bounds,
                disposal: settlement.terminal[index].disposal.clone(),
                reference_action: None,
            });
        }
        let policy = settlement.on_lattice(&lattice, states, &mut work)?;
        cache.wait_rows = next_wait;
        eprintln!("inventory reference: waiting laws done at {} ms", started.elapsed().as_millis());
        for (slot, held) in review.reference_cancel.iter_mut().zip(&mut cache.cancel_flights) {
            if let Some(flights) = held.take()
                && work.reserve_memory(flights.retained_bytes()).is_ok()
            {
                *slot = Some(flights);
            }
        }
        // The review is shared by the scan, the cycles' length tail the
        // transient bound reads, and the calendar request near a boundary.
        let review = std::cell::RefCell::new(review);
        let calendar_law: std::cell::RefCell<Option<std::sync::Arc<crate::control::kernel::QueueServiceLaw>>> = std::cell::RefCell::new(None);
        // The real order's tail (`cycle_running_bound`: the model cycle's
        // from the Post's settlement, `TruncationError` (5)).
        let mut running_bound = |seconds: &[f64], work: &mut dyn SolverWork| -> Result<Vec<f64>> {
            review.borrow_mut().cycle_running_bound(&model.execution, in_flight_seconds, seconds, work)
        };
        // The model cycle's tail from the order's entry: the whole cycles'
        // read window (`calendar::CycleWindow`).
        let mut cycle_tail = |seconds: &[f64], work: &mut dyn SolverWork| -> Result<Vec<(f64, f64, f64)>> {
            review.borrow_mut().model_cycle_tail_parts(&model.execution, in_flight_seconds, seconds, work)
        };
        // Near a boundary the calendar the values need is solved by the
        // kernel's collocation (`kernel::CalendarRequest`): without a
        // separate error target (`refine`) the tables' error target is the
        // stop target, and the kernel raises the collocation's order until
        // its error estimate is within it. Its estimate and truncation are
        // published in the values' errors, inside the action difference's
        // budget (R3 §7, §11), so an advantage within them orders nothing.
        let refine: Option<f64> = None;
        let mut request_calendar = |deadline: Option<std::time::Instant>, work: &mut dyn SolverWork| -> Result<()> {
            // The raising of the order is bounded by the queue calendar's own
            // stage (`SolvePlan`: its share from the kernel's estimate of the
            // solve its order starts from, or what that stage took in the
            // last solve that ran it); the first solve runs whatever it
            // takes (the values near a boundary need a calendar), every
            // later one only if the last measured solve, scaled to it, fits
            // the stage's time and the solve's work.
            let removal = model.execution.queue_removal.as_ref()
                .ok_or("Unknown: no released law of the queue ahead leaving without a trade")?;
            let law = review.borrow_mut().queue_service_law(
                in_flight_seconds, removal, own_lots, level_lots, position_limits,
                Some(crate::control::kernel::CalendarRequest {
                    horizon: remaining.upper, need, stop_target: first_target, refine,
                    previous: source_calendar.as_ref(),
                    reads: [&reads[0], &reads[1]],
                }),
                queue_law.as_deref().or(source_queue_law.as_deref()), &model.execution, deadline, work,
            )?;
            eprintln!("inventory reference: queue service law chose {} calendar nodes (stop target {first_target:.3e}, refinement {refine:?}; error estimate reached {:?}: empirical, not a certificate)",
                law.calendar.seconds().len(), law.calendar.reached());
            if law.calendar.reached().is_none() {
                // No calendar finished by the stage's deadline: the review's
                // law goes back to the one without a calendar every cycle
                // read so far.
                review.borrow_mut().restore_reference_queue_law(queue_law.clone());
                return Err("Unknown: the calendar did not finish within its stage".into());
            }
            *calendar_law.borrow_mut() = Some(law);
            Ok(())
        };
        let value_windows = crate::control::inventory::ValueWindows {
            resolution, running: std::cell::RefCell::new(&mut running_bound), cycle_tail: std::cell::RefCell::new(&mut cycle_tail),
            calendar: std::cell::RefCell::new(&mut request_calendar),
            calendar_ready: std::cell::Cell::new(false), calendar_failed: std::cell::Cell::new(false),
        };
        let mut legal_quotes = Vec::with_capacity(64);
        // All three reference reads use the same account cut. Keep at most
        // one funding base per inventory point within the solver budget.
        const MAX_FUNDING_CACHE_BYTES: usize = 128 * 1024;
        type FundingSlot = Option<Option<FundedExposureBase>>;
        let mut slots = Vec::<FundingSlot>::new();
        if count.saturating_mul(std::mem::size_of::<FundingSlot>()) <= MAX_FUNDING_CACHE_BYTES
            && reserve_solver_items::<FundingSlot>(&mut work, count).is_ok()
            && slots.try_reserve_exact(count).is_ok()
        {
            slots.resize_with(count, || None);
        }
        let funding_bases = std::cell::RefCell::new(slots);
        let funding_base_at = |lots: i64| -> Result<Option<FundedExposureBase>> {
            let mut bases = funding_bases.borrow_mut();
            let slot = usize::try_from(i128::from(lots) - i128::from(*lattice.start())).ok()
                .and_then(|index| bases.get_mut(index));
            if let Some(Some(base)) = slot.as_ref() {
                return Ok(base.clone());
            }
            let base = self.reference_funding_base(now_ns, health, lots, &account.obligations)?;
            if let Some(slot) = slot {
                *slot = Some(base.clone());
            }
            Ok(base)
        };
        let cycles = &mut cache.cycles;
        cycles.synchronize(&model.contract_sha256, &model.execution, &mut work);
        let mut scan = |lots: i64, selected: Option<&crate::control::inventory::ReferenceQuote>, offset: usize, work: &mut dyn SolverWork| {
                if let Some(quote) = selected {
                    work.charge((usize::BITS - reference_posts.len().leading_zeros()) as usize + 1)?;
                    let key = Some((std::cmp::Reverse(quote.side), quote.price_ticks, quote.lots));
                    let position = reference_posts.binary_search_by_key(&key, |candidate| post_key(candidate))
                        .map_err(|_| "selected reference is outside the enumerated quote domain")?;
                    // The quote must be legal at its own inventory too.
                    if !self.check_inventory_reference_quote(
                        now_ns, &lattice, lots, continuation.maximum_gross_lots,
                        &account.obligations, account.reachable, *base_margin, *base_worst_price,
                        health, funding_base_at(lots)?.as_ref(),
                        &reference_posts[position].plan.commands[0].action,
                    )? {
                        return Err("selected reference quote is not legal at its own inventory".into());
                    }
                    return reference_quotes(&inputs, model, &mut review.borrow_mut(), lots, &[reference_posts[position]], cycles, work)
                        .map(|quotes| (quotes, None));
                }
                legal_quotes.clear();
                // A new Post widens the reachable interval by exactly its size.
                // The authoritative quote gate applies gross-capital and account
                // obligations per candidate, so this prefilter only uses lattice
                // reachability and cannot discard a legal quote.
                let buy_room = i128::from(*lattice.end()) - i128::from(lots) - buy_obligations;
                let sell_room = i128::from(lots) - i128::from(*lattice.start()) - sell_obligations;
                let end = offset.saturating_add(64).min(reference_posts.len());
                let funding_base = funding_base_at(lots)?;
                for &at in &reference_order[offset..end] {
                    let candidate = reference_posts[at];
                    work.charge(1)?;
                    let Some((std::cmp::Reverse(side), _, quantity)) = post_key(candidate) else {
                        return Err("reference post lost its geometry".into());
                    };
                    let room = if side > 0 { buy_room } else { sell_room };
                    if i128::from(quantity) > room {
                        continue;
                    }
                    if self.check_inventory_reference_quote(
                        now_ns, &lattice, lots, continuation.maximum_gross_lots,
                        &account.obligations, account.reachable, *base_margin, *base_worst_price,
                        health, funding_base.as_ref(),
                        &candidate.plan.commands[0].action,
                    )? {
                        legal_quotes.push(candidate);
                    }
                }
                let choices = match reference_quotes(&inputs, model, &mut review.borrow_mut(), lots, &legal_quotes, cycles, work) {
                    Ok(choices) => choices,
                    // A batch of one legal quote reports that quote's refusal
                    // (`reference_quotes`): for the scan it is one refused
                    // quote, not the end of the scan.
                    Err(reason) if legal_quotes.len() == 1
                        && !crate::control::inventory::solver_resource_exhausted(&reason) =>
                    {
                        eprintln!("inventory reference: quote refused in the scan: {reason}");
                        let Some((std::cmp::Reverse(side), price_ticks, quote_lots)) = post_key(legal_quotes[0]) else {
                            return Err("reference post lost its geometry".into());
                        };
                        vec![crate::control::inventory::ReferenceQuote {
                            inventory_lots: lots, side, price_ticks, lots: quote_lots, advantage: 0.0, cycle: None,
                        }]
                    }
                    Err(reason) => return Err(reason),
                };
                Ok((choices, (end < reference_posts.len()).then_some(end)))
            };
        // Legal at `lots`: the lattice room a new Post needs, then the
        // authoritative quote gate (funding, margin, obligations) at that
        // inventory, the same gate the scan applies at zero inventory.
        let mut legal = |lots: i64, quote: &crate::control::inventory::ReferenceQuote, work: &mut dyn SolverWork| -> Result<bool> {
                work.charge((usize::BITS - reference_posts.len().leading_zeros()) as usize + 1)?;
                let key = Some((std::cmp::Reverse(quote.side), quote.price_ticks, quote.lots));
                let Ok(position) = reference_posts.binary_search_by_key(&key, |candidate| post_key(candidate)) else {
                    return Ok(false);
                };
                let room = if quote.side > 0 {
                    i128::from(*lattice.end()) - i128::from(lots) - buy_obligations
                } else {
                    i128::from(lots) - i128::from(*lattice.start()) - sell_obligations
                };
                if i128::from(quote.lots) > room || !self.config.mandate.allows_side(quote.side.into()) {
                    return Ok(false);
                }
                let base = funding_base_at(lots)?;
                self.check_inventory_reference_quote(
                    now_ns, &lattice, lots, continuation.maximum_gross_lots,
                    &account.obligations, account.reachable, *base_margin, *base_worst_price,
                    health, base.as_ref(), &reference_posts[position].plan.commands[0].action,
                )
            };
        let horizon = continuation.maximum_remaining_seconds;
        let review_window = queue_law.as_ref().map_or(review_window_seconds, |law| {
            law.review_window_seconds(review_window_seconds)
        });
        // The evaluation of the source policy, kept whatever improvement does.
        // When improvement is asked, an evaluation without a result does not
        // stop it: improvement then starts from the source policy itself (and
        // from Wait where that has no evaluation here, final design §9: "else
        // a legal evaluable policy"), and the reason is reported.
        let evaluated = match &warm {
            Some((policy_geometry, choices)) => match policy.clone().improve_reference_smdp(
                horizon, remaining, review_window, constraints, &mut plan, &mut work, &mut scan, &mut legal,
                Some(&WarmStart { policy: policy_geometry, choices }), false, &value_windows,
                factors,
            ) {
                Ok(evaluated) => Ok(evaluated),
                Err(reason) if improve => Err(reason),
                Err(reason) => return Err(reason),
            },
            None => Err(String::new()),
        };
        let (policy, values, opportunities, mut solve, choices) = match evaluated {
            Ok(evaluated) if !improve => evaluated,
            evaluated => {
                let (evaluated, evaluation_failed) = match evaluated {
                    Ok(evaluated) => (Some(evaluated), None),
                    Err(reason) => (None, (!reason.is_empty()).then_some(reason)),
                };
                let start_geometry = evaluated.as_ref().map(|(policy, ..)| policy.geometry());
                let start = match (&evaluated, start_geometry.as_ref()) {
                    (Some((.., choices)), Some(geometry)) => Some(WarmStart { policy: geometry, choices }),
                    _ => warm.as_ref().map(|(policy_geometry, choices)| WarmStart { policy: policy_geometry, choices }),
                };
                let improved = policy.improve_reference_smdp(
                    horizon, remaining, review_window, constraints, &mut plan, &mut work, &mut scan, &mut legal, start.as_ref(), true,
                    &value_windows, factors,
                );
                drop(start);
                let mut chosen = match (evaluated, improved) {
                    (None, improved) => improved?,
                    // Improvement that did not finish leaves the evaluation.
                    (Some(mut evaluated), Err(reason)) => {
                        eprintln!("inventory reference: improvement after the evaluation ended without a policy: {reason}");
                        // Its coverage is lost: stopped at the resources, it
                        // is a stopped stage (`reference_not_cut_to_wait`).
                        if crate::control::inventory::solver_resource_exhausted(&reason) {
                            evaluated.3.budget_stops.push("policy improvement".into());
                        }
                        evaluated
                    }
                    // The improved policy replaces the evaluated one only with
                    // a higher value at the current inventory than both
                    // values' errors there (USDC totals). Without a value
                    // there to compare, the improved policy stands.
                    (Some(evaluated), Ok(improved)) => {
                        // Far from every boundary (`inventory::FarValues`) a
                        // value at the clock is g t + b + its class's
                        // constant, not computed: the two policies are
                        // compared by their gains over the time left, within
                        // their biases' difference, both windows' bounds and
                        // both gains' errors over that time.
                        let compared = match (evaluated.1.far_at(inputs.inventory_lots), improved.1.far_at(inputs.inventory_lots)) {
                            (Some(evaluated_far), Some(improved_far)) => match (evaluated_far, improved_far) {
                                (Ok((evaluated_gain, evaluated_bias, evaluated_bound, evaluated_gain_error, evaluated_constant)),
                                    Ok((improved_gain, improved_bias, improved_bound, improved_gain_error, improved_constant))) => {
                                    let left = remaining.upper;
                                    let gains = (evaluated_gain_error + improved_gain_error) * left + evaluated_bound + improved_bound;
                                    Some(match (evaluated_constant, improved_constant) {
                                        // Both values known at the clock.
                                        (Some(evaluated_constant), Some(improved_constant)) => (
                                            (improved_gain - evaluated_gain) * left + (improved_bias + improved_constant)
                                                - (evaluated_bias + evaluated_constant),
                                            gains),
                                        _ => ((improved_gain - evaluated_gain) * left, (improved_bias - evaluated_bias).abs() + gains),
                                    })
                                }
                                _ => None,
                            },
                            _ => match (evaluated.1.at_clock(inputs.inventory_lots), improved.1.at_clock(inputs.inventory_lots)) {
                                (Ok((evaluated_value, evaluated_error)), Ok((improved_value, improved_error))) =>
                                    Some((improved_value - evaluated_value, evaluated_error + improved_error)),
                                _ => None,
                            },
                        };
                        match compared {
                            Some((lead, error)) => {
                                eprintln!("inventory reference: improved minus evaluated value at {} lots {lead:.6} (error {error:.3e})",
                                    inputs.inventory_lots);
                                if lead > error {
                                    improved
                                } else {
                                    // The evaluated policy stands, with the
                                    // improvement's scan as its evidence (#660 C7).
                                    let mut evaluated = evaluated;
                                    evaluated.3.keep_improvement_coverage(&improved.3);
                                    evaluated
                                }
                            }
                            None => improved,
                        }
                    }
                };
                chosen.3.evaluation_failed = evaluation_failed;
                chosen
            }
        };
        cache.cancel_flights = std::mem::take(&mut review.borrow_mut().reference_cancel);
        solve.queue_law_unavailable = queue_law_unavailable;
        // The calendar, when one was solved (near a boundary): its precision
        // as requested and reached; far from every boundary, the source's.
        let calendar = calendar_law.borrow().clone();
        // A calendar that did not finish (the values near a boundary then
        // rest on the long-run reference) is a stopped stage too.
        // A calendar that did not finish at all (the values near a boundary
        // then rest on the long-run reference) is a stopped stage; a
        // refinement stopped short of its target is not.
        let calendar_by_budget = calendar.as_ref().is_some_and(|law| law.calendar.reached().is_none())
            || value_windows.calendar_failed.get();
        match calendar.as_ref().map(|law| law.calendar.reached()) {
            Some(reached) => {
                solve.calendar_estimate = reached;
                solve.calendar_value_error = (inputs.inventory_lots.saturating_sub(1)..=inputs.inventory_lots.saturating_add(1))
                    .filter_map(|lots| values.clock_error(lots).ok())
                    .reduce(f64::max);
            }
            None => {
                solve.calendar_estimate = source_solve.as_ref().and_then(|source| source.calendar_estimate);
                solve.calendar_value_error = source_solve.as_ref().and_then(|source| source.calendar_value_error);
            }
        }
        solve.windows_market_parameters_sha256 = match &calendar {
            Some(law) => Some(law.market_parameters_sha256.clone()),
            None => source_solve.as_ref().and_then(|source| source.windows_market_parameters_sha256.clone()),
        };
        if queue_by_budget {
            solve.budget_stops.insert(0, "queue continuation".into());
        }
        if calendar_by_budget {
            solve.budget_stops.insert(0, "calendar nodes".into());
        }
        if candidates_by_budget {
            solve.budget_stops.insert(0, "candidates".into());
        }
        // The shares of the stopped stages this function sees, then every
        // stage as it ran, published for the next solve's plan.
        if solve.budget_stops.iter().any(|stop| stop == "quote scan") {
            let total = reference_posts.len().max(1) as f64;
            plan.complete("quote scan", (solve.scanned_quotes + solve.refused_quotes) as f64 / total);
        }
        if queue_by_budget || calendar_by_budget {
            plan.complete("queue continuation", queue_law.as_ref().map_or(1.0, |law| law.solved_share()));
        }
        solve.stages = plan.measures(&work);
        eprintln!("inventory reference: improvement done at {} ms, {} of {} states quote, {solve:?}",
            started.elapsed().as_millis(), policy.reference_quotes().flatten().count(), count);
        if !provisional_renewal {
            return Ok((None, values));
        }
        // The live decision reads the queue value of every order remainder
        // from this review's queue service law and the continuation solved
        // on it (#407 K6/K7): the same law that valued the reference cycles.
        let execution_signature = self.execution_signature()?;
        let pending_command_headroom = self.pending_command_headroom()?;
        let mut certified = continuation.clone();
        certified.approximation = ContinuationApproximation::LocalReview {
            review_end_ns,
            inputs_sha256: continuation.renewal_inputs_sha256()?,
            cut_sha256: valuation_cut_sha256,
            valuation_inputs_sha256: self.local_review_inputs(&execution_signature, pending_command_headroom)?,
            values_sha256: fingerprint(&values)?,
            queue_law,
            // The calendar this solve's cycles were read on, else the
            // source's: the next renewal's starting order (not serialized).
            calendar: calendar.as_ref().map(|law| law.calendar.clone()).or(source_calendar).unwrap_or_default(),
            quota_values: std::sync::Arc::new(crate::control::quota::QuotaValues::publish(
                &opportunities, &self.requests, &mut work,
            )?),
            opportunities: std::sync::Arc::new(opportunities),
            policy: policy.geometry().into(),
            choices: choices.into(),
            solve: std::sync::Arc::new(solve),
        };
        certified.validate()?;
        Ok((Some(certified), values))
    }

    /// Whether the published queue law has a request its held table does
    /// not cover and no solve has completed at (`QueueServiceLaw::
    /// cover_requested`): what `solve_requested_queue_cover` would solve.
    pub fn queue_cover_requested(published: &crate::control::snapshot::LocalContinuation) -> bool {
        matches!(&published.approximation, crate::control::snapshot::ContinuationApproximation::LocalReview { queue_law: Some(law), .. }
            if law.cover_requested())
    }

    /// Solve the queue positions the live decision found missing from the
    /// published queue law's held table (#407 K7, final design §16: the
    /// decision worker reads only what is held and names what it lacks,
    /// `kernel::InventoryReview::request_queue_cover`; the solves run on the
    /// thread that owns them). True when a solve ran: false where the
    /// published continuation has no queue law, nothing new was asked for
    /// (`QueueServiceLaw::cover_requested`: a completed partial result
    /// counts, and a failed solve leaves the request pending), or the review has ended.
    /// Extend the published table using its original representative kernel.
    pub fn solve_requested_queue_cover(
        &self,
        now_ns: u64,
        model: &Model,
        published: &crate::control::snapshot::LocalContinuation,
        started: std::time::Instant,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<bool> {
        use crate::control::inventory::ResourceLimitedWork;
        use crate::control::snapshot::ContinuationApproximation;
        let (law, review_end_ns) = match &published.approximation {
            ContinuationApproximation::LocalReview { queue_law: Some(law), review_end_ns, .. } => (law, *review_end_ns),
            _ => return Ok(false),
        };
        if review_end_ns <= now_ns || !law.cover_requested() {
            return Ok(false);
        }
        if law.market_parameters_sha256 != model.market.parameters_sha256 {
            return Err("Unknown: the published queue law belongs to another market law".into());
        }
        check_solver_resources(0)?;
        // The solve may take at most half the time the publication has left,
        // as the reference solve does (`ResourceLimitedWork::budget`).
        let mut work = ResourceLimitedWork::new(published.inventory_boundary.maximum_solver_work, check_solver_resources, started,
            ResourceLimitedWork::budget(now_ns, review_end_ns))?;
        crate::control::kernel::InventoryReview::queue_continuation_requested(law, &mut work)?;
        Ok(true)
    }

    /// Check one passive reference quote at a counterfactual lot coordinate
    /// on the frozen account cut, retaining all executable order obligations.
    fn check_inventory_reference_quote(
        &self,
        now_ns: u64,
        lattice: &std::ops::RangeInclusive<i64>,
        inventory_lots: i64,
        maximum_gross_lots: u32,
        obligations: &BTreeMap<u64, OwnDisplay>,
        reachable: (i64, i64),
        base_margin: AccountMargin,
        base_worst_price: i64,
        health: &AccountHealth,
        base: Option<&FundedExposureBase>,
        action: &Action,
    ) -> Result<bool> {
        if !lattice.contains(&inventory_lots) {
            return Err("reference quote origin outside inventory lattice".into());
        }
        let contract = &self.config.contract;
        let mandate = &self.config.mandate;
        let lot = contract.units().lot;
        if lot <= 0 {
            return Err("invalid reference quote lot size".into());
        }
        let position = inventory_lots.checked_mul(lot).ok_or("reference inventory overflow")?;
        let Action::Post { key, side, price, lots } = action else {
            return Err("expected a new passive reference quote".into());
        };
        if !contract.capabilities.post_only || self.orders.contains_key(&key.id)
            || obligations.contains_key(&key.id) || !matches!(*side, -1 | 1)
        {
            return Err("invalid reference post".into());
        }
        let side = i64::from(*side);
        let (price, additional) = self.units(*price, *lots)?;
        contract.limits.check(price, additional, false)?;
        if obligations.len().max(self.active_orders().len()).saturating_add(1)
            > self.config.maximum_orders
        {
            return Ok(false);
        }
        let (actual_low, actual_high) = reachable;
        let shift = i128::from(position) - i128::from(self.ledger.position);
        let low = i64::try_from(i128::from(actual_low) + shift - if side < 0 { i128::from(additional) } else { 0 })
            .map_err(|_| "reference low exposure overflow")?;
        let high = i64::try_from(i128::from(actual_high) + shift + if side > 0 { i128::from(additional) } else { 0 })
            .map_err(|_| "reference high exposure overflow")?;
        if mandate.exposure_with_validated_mandate(low, high).is_err() {
            return Ok(false);
        }
        if low % lot != 0 || high % lot != 0 || !lattice.contains(&(low / lot)) || !lattice.contains(&(high / lot)) {
            return Ok(false);
        }
        let gross = i128::from(high) - i128::from(low) + i128::from(position).abs();
        if gross > i128::from(maximum_gross_lots) * i128::from(lot)
            || mandate.max_gross_quantity_atoms.fixed().is_some_and(|limit| gross > i128::from(limit))
            || matches!(mandate.max_gross_quantity_atoms, crate::risk::GrossQuantityLimit::Unauthorized)
        {
            return Ok(false);
        }
        let mut margin = base_margin;
        margin.reserve_fee(contract.execution_fee_reserve(price, additional, false, now_ns)?)?;
        // The position's funding base with every existing obligation is
        // shared by all quotes at this inventory; a failed base fails them all.
        let Some(base) = base else { return Ok(false) };
        let candidate = OwnDisplay { side, prices: vec![price], size: i128::from(additional) };
        let mut base = base.clone();
        if base.add_obligation(self, now_ns, key.id, &candidate).is_err() {
            return Ok(false);
        }
        Ok(base.check(
            self, now_ns, health, (low, high),
            crate::risk::GrossQuantityLimit::funding_quantity(position, low, high)?, margin,
            price.max(base_worst_price),
        ).is_ok())
    }

    /// The funding base of reference quotes at one inventory coordinate:
    /// the position at that coordinate with every existing obligation.
    fn reference_funding_base(
        &self, now_ns: u64, health: &AccountHealth, inventory_lots: i64, obligations: &BTreeMap<u64, OwnDisplay>,
    ) -> Result<Option<FundedExposureBase>> {
        let position = inventory_lots.checked_mul(self.config.contract.units().lot).ok_or("reference inventory overflow")?;
        let Ok(mut base) = self.funded_exposure_base(now_ns, health, position) else { return Ok(None) };
        for (&id, order) in obligations {
            if base.add_obligation(self, now_ns, id, order).is_err() {
                return Ok(None);
            }
        }
        Ok(Some(base))
    }

    fn funded_margin_and_price_from(
        &self,
        health: &AccountHealth,
        now: u64,
        obligations: &BTreeMap<u64, OwnDisplay>,
    ) -> Result<(AccountMargin, i64)> {
        let contract = &self.config.contract;
        let mut margin =
            AccountMargin::at_position(health, self.ledger.position, &self.config.mandate);
        let mut worst_price = health.mark_price;
        for (&id, display) in obligations {
            let reduce_only = self.orders.get(&id).is_some_and(|order| order.reduce_only);
            let quantity = i64::try_from(display.size).map_err(|_| "obligation quantity overflow")?;
            let mut fee = 0;
            for &open_price in &display.prices {
                worst_price = worst_price.max(open_price);
                let mut price = open_price;
                if reduce_only && !matches!(self.commands.get(&id).map(|intent| &intent.command.action),
                    Some(Action::Reduce { side: 1, limit: Some(_), .. }))
                { price = contract.limits.max_price; }
                fee = fee.max(contract.execution_fee_reserve(price, quantity, reduce_only, now)?);
            }
            margin.reserve_fee(fee)?;
        }
        Ok((margin, worst_price))
    }

    fn control_account_cut(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let obligations = self.execution_obligations()?;
        let reachable = self.reachable_inventory_from(&obligations)?;
        let funded_account = if self.health.is_some() {
            let health = self.marked(self.reconciled(now_ns)?)?;
            let (margin, price) = self.funded_margin_and_price_from(&health, now_ns, &obligations)?;
            Some((health, margin, price))
        } else {
            None
        };
        Ok(ControlAccountCut { obligations, reachable, funded_account })
    }

    pub fn check_risk(&self, now: u64) -> Result<()> {
        let obligations = self.execution_obligations()?;
        self.check_risk_from(now, &obligations)
    }

    fn check_risk_from(&self, now: u64, obligations: &BTreeMap<u64, OwnDisplay>) -> Result<()> {
        self.check_risk_horizon(now)?;
        let h = self.marked(self.healthy(now)?)?;
        let (reachable, gross) = self.check_prefix_exposure(obligations)?;
        let (funding, price) = self.funded_margin_and_price_from(&h, now, obligations)?;
        self.check_funded_exposure(now, &h, self.ledger.position, reachable, gross, funding, price,
            obligations.iter().map(|(&id, order)| (id, order)))
    }

    fn check_maker_send_risk(&self, action: &Action, now_ns: u64) -> Result<()> {
        let obligations = self.execution_obligations()?;
        self.check_risk_from(now_ns, &obligations)?;
        self.quote_gate_for_model(action, now_ns, self.model.as_deref(), Some(&obligations))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_funded_exposure<'a>(
        &self,
        now: u64,
        health: &AccountHealth,
        position: i64,
        bounds: (i64, i64),
        gross: i64,
        funding: AccountMargin,
        price: i64,
        obligations: impl Iterator<Item = (u64, &'a OwnDisplay)>,
    ) -> Result<()> {
        let mut base = self.funded_exposure_base(now, health, position)?;
        for (id, display) in obligations {
            base.add_obligation(self, now, id, display)?;
        }
        base.check(self, now, health, bounds, gross, funding, price)
    }

    /// The candidate-independent part of the funded-exposure gate at one
    /// position: its margin, the trading wealth and loss, the stress band
    /// and the held position's stress loss. Obligations are added one by
    /// one; the result equals evaluating them all in one pass.
    fn funded_exposure_base(&self, _now: u64, health: &AccountHealth, position: i64) -> Result<FundedExposureBase> {
        let contract = &self.config.contract;
        let mandate = &self.config.mandate;
        let mark = health.mark_price;
        let position_notional = self.config.contract.notional(
            mark, position.checked_abs().ok_or("position overflow")?,
        )?;
        let (own, needed) = self.position_margin(health, position_notional)?;
        if own < needed {
            return Err("position equity below its margin requirement".into());
        }
        // Trading wealth: transfers in or out neither widen nor use up the
        // mandate (`Ledger::trading_wealth`).
        let wealth = self.loss_wealth(
            self.ledger
                .trading_wealth(mark, contract.money_decimals)?,
        )?;
        let loss = mandate
            .loss_reference_equity_product_atoms
            .checked_sub(wealth)
            .ok_or("wealth overflow")?
            .max(0);
        if wealth < mandate.protected_product_atoms
            || loss > mandate.maximum_loss_product_atoms
        {
            return Err("wealth loss mandate exceeded".into());
        }
        let stress = mandate.operating.as_ref().and_then(|a| a.operating_stress);
        if !self.position_confirmed || self.has_unsettled_terminal_reports()
            || self.safety.health.is_none()
            || self.ledger.missing_fees() != 0
        {
            return Err("contingent loss requires reconciled inventory, orders and fees".into());
        }
        let move_atoms = i64::try_from(crate::contracts::ratio_ceil(
            i128::from(mark), i128::from(stress.map_or(0, |scenario| scenario.price_move_bps)), 10_000,
        )?).map_err(|_| "stress price move overflow")?;
        let lower_mark = mark.checked_sub(move_atoms).filter(|price| *price > 0)
            .ok_or("stress price band has no positive lower endpoint")?;
        let upper_mark = mark.checked_add(move_atoms).ok_or("stress price overflow")?;
        let held = position.checked_abs().ok_or("position overflow")?;
        let held_loss = if move_atoms == 0 { 0 } else { contract.notional(move_atoms, held)? };
        let endpoint_loss = if position >= 0 { [held_loss, 0] } else { [0, held_loss] };
        Ok(FundedExposureBase {
            wealth, current_loss: loss, stress, lower_mark, upper_mark, position, held,
            endpoint_loss, endpoint_price_loss: endpoint_loss,
        })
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
    pub fn next_command_id(&self) -> Result<u64> {
        // A protective Reduce uses its command ID as its order ID.
        self.identity_watermarks.command.max(self.identity_watermarks.order)
            .checked_add(1).ok_or_else(|| "command id overflow".into())
    }

    fn next_order_id(&self) -> Result<u64> {
        self.identity_watermarks.order
            .checked_add(1).ok_or_else(|| "order id overflow".into())
    }

    fn check_new_identities(&self, plan: &Plan) -> Result<()> {
        let mut ids = self.identity_watermarks;
        for command in &plan.commands {
            if command.id <= ids.command || IdentityWatermarks::new_order(command).is_some_and(|id| id <= ids.order) {
                return Err("command or new order identity is below the durable allocation frontier".into());
            }
            ids.note(command);
        }
        Ok(())
    }

    /// Side-effect-free FSM/prefix compilation for the controller. Does not
    /// admit a send, consume a request token or mutate the authoritative state.
    pub fn preview_plan(&self, plan: &Plan, now_ns: u64, expires_ns: u64) -> Result<Self> {
        self.validate_plan_prefix(plan, now_ns, expires_ns)?;
        let mut next = self.clone();
        next.prepare_validated(plan, now_ns, expires_ns)?;
        Ok(next)
    }
    /// Every new command occupies a pending record, including commands that
    /// will wait for an acknowledgement before activation.
    pub(crate) fn pending_command_headroom(&self) -> Result<usize> {
        let pending = self.pending_command_index().ids.len();
        self.config
            .maximum_commands
            .checked_sub(pending)
            .ok_or_else(|| "pending command capacity exceeded".into())
    }

    fn validate_plan_prefix(&self, plan: &Plan, now: u64, expires: u64) -> Result<()> {
        if now < self.clock_ns {
            return Err("core monotonic clock regression".into());
        }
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
        Ok(())
    }

    fn prepare(&mut self, plan: &Plan, now: u64, expires: u64) -> Result<()> {
        self.validate_plan_prefix(plan, now, expires)?;
        self.prepare_validated(plan, now, expires)
    }

    fn prepare_validated(&mut self, plan: &Plan, now: u64, expires: u64) -> Result<()> {
        self.clock_ns = now;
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
            if let Some(index) = self.pending_command_index.get_mut() {
                let order_id = Self::command_order_id(command);
                index.note_command(command);
                index.insert(command.id, order_id);
            }
            self.identity_watermarks.note(command);
            self.commands.insert(
                command.id,
                Intent {
                    decision_certificate: None,
                    command: command.clone(),
                    status: CommandStatus::Waiting,
                    created_ns: now,
                    attempted_ns: None,
                    sent_ns: None,
                    expires_ns: expires,
                    rule_version: self.config.contract.identity.rules_version,
                    account_version: version,
                    resolved_evidence: None,
                    receipt: None,
                    request_serial: None,
                    previous_price: None,
                    economic_cancel_filled: None,
                    prepared_working_cut: None,
                },
            );
        }
        self.activate_ready(now)?;
        self.invalidate_decision_inputs();
        if let Some(reason) = plan.commands.iter().find_map(|c| {
            self.commands
                .get(&c.id)
                .filter(|i| i.status == CommandStatus::Abandoned)
                .map(|i| i.resolved_evidence.clone().unwrap_or_default())
        }) {
            return Err(
                format!("control plan contains an illegal execution prefix: {reason}").into(),
            );
        }
        Ok(())
    }
    fn activate_ready(&mut self, now: u64) -> Result<()> {
        let ids: Vec<_> = self
            .pending_commands()
            .filter(|(_, intent)| intent.status == CommandStatus::Waiting)
            .map(|(id, _)| id)
            .collect();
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
                self.remove_pending_command(id);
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
            if (maker
                && (self.healthy(now).is_err()
                    || self.quote_gate(&intent.command.action, now).is_err()))
                || (matches!(intent.command.action, Action::Reduce { .. })
                    && !self.position_confirmed)
            {
                continue;
            }
            // A fact event must never be rejected because a subsequent command
            // is now illegal. Activation failures abandon only the unsent child.
            match self.activate_prechecked(&intent, now) {
                Ok(()) => {
                    self.commands.get_mut(&id).ok_or("missing intent")?.status =
                        CommandStatus::Prepared;
                }
                Err(reason) => {
                    let item = self.commands.get_mut(&id).ok_or("missing intent")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason);
                    self.remove_pending_command(id);
                }
            }
        }
        Ok(())
    }
    pub fn model_cuts_verified(&self) -> bool {
        self.model_cuts_verified
    }

    pub fn control_cuts_verified(&self) -> bool {
        self.control_cuts_verified
    }

    /// The installed model binds the current contract and authorization end.
    pub(crate) fn check_model_contract(&self, model: &Model) -> Result<()> {
        self.check_model_contract_identity(model)
    }

    fn check_model_contract_identity(&self, model: &Model) -> Result<()> {
        if model.contract_sha256 != self.contract_identity()? {
            return Err("model money-contract identity does not match current contract".into());
        }
        if model.market.instrument != self.config.contract.identity.instrument {
            return Err("model belongs to another instrument".into());
        }
        if Some(model.expires_ns) != self.config.mandate.expires_ns {
            return Err("model authorization end differs from the mandate's T".into());
        }
        Ok(())
    }
    /// The control snapshot binds the installed model and the authorization.
    pub(crate) fn check_control_contract(&self, snapshot: &ControlSnapshot) -> Result<()> {
        let model = self.model.as_ref().ok_or("control snapshot without an installed model")?;
        self.check_control_binding(model, snapshot)
    }
    fn check_control_binding(&self, model: &Model, snapshot: &ControlSnapshot) -> Result<()> {
        snapshot.validate()?;
        let continuation = snapshot.active_continuation();
        self.check_official_mark_risk_units(continuation)?;
        if let Some(response) = continuation.price_response() {
            if response.market_parameters_sha256 != model.market.parameters_sha256 {
                return Err("conditional price response belongs to another market parameter version".into());
            }
            let operator = response.operator(&model.market.parameters)?;
            if !operator.defect.is_finite() {
                return Err("conditional price response operator has no finite defect".into());
            }
        }
        if let Some(exit) = &continuation.terminal_exit {
            if Some(exit.scope.disposal_cutoff_ns) != self.config.mandate.disposal_cutoff_ns {
                return Err("Unknown: terminal exit evidence uses a different authorized disposal cutoff".into());
            }
            self.check_mark_valuation_domain(exit.opening_mark_money_per_lot)?;
        }
        if snapshot.active_model_sha256() != model.sha256()?
            || snapshot.market_scope_sha256 != ControlSnapshot::market_scope(model)?
        {
            return Err("control snapshot belongs to another model".into());
        }
        if snapshot.authorization_sha256
            != self.authorization_identity()?
        {
            return Err("control snapshot belongs to another authorization".into());
        }
        if snapshot.expires_ns != model.expires_ns {
            return Err("control snapshot anchors another authorization end".into());
        }
        if !model.evidence_covered_by(snapshot.active_evidence_through()) {
            return Err("control snapshot does not cover the model evidence cut".into());
        }
        let operating = self.config.mandate.operating.as_ref()
            .ok_or("control snapshot without operating authorization")?;
        if snapshot.review_seconds != operating.review_seconds
            || !continuation.applies(
                &model.market.parameters_sha256,
                model.expires_ns,
                continuation.valid_from_ns,
            )
        {
            return Err("control snapshot review horizon or continuation coverage does not match the operating cut".into());
        }
        // Cache the identity on installation or recovery, before the first Live decision.
        snapshot.sha256()?;
        Ok(())
    }

    fn check_official_mark_risk_units(&self, continuation: &crate::control::snapshot::LocalContinuation) -> Result<()> {
        if continuation.official_mark_risk.as_ref().is_some_and(|risk| risk.tick_atoms != self.config.contract.units().tick) {
            return Err("Unknown: Official Mark risk uses a different price tick".into());
        }
        Ok(())
    }

    fn has_model_input_gap(&self) -> bool {
        let needs_reference = self.model.as_ref().is_some_and(|model| {
            model.market.features.contains(&crate::control::model::MarketFeature::ReferenceImbalance)
        });
        self.public_sources.iter().any(|(source, cursor)| cursor.identified_gap()
            && (needs_reference || source != crate::input::PublicStream::ReferenceBookTicker.source()))
    }

    /// Official eligibility and execution safety for a quote, rechecked at
    /// activation and send. Economic action selection belongs to the controller.
    pub(crate) fn check_model_available(&self) -> Result<()> {
        if let Some(reason) = self
            .model_fault
            .as_ref()
            .or(self.model_unavailable.as_ref())
        {
            return Err(format!("ModelUnavailable: {reason}"));
        }
        if self.has_model_input_gap()
        {
            return Err("ModelUnavailable: public observation history gap".into());
        }
        Ok(())
    }



    /// `MarketState::apply` at the committed facts: the covariates from the
    /// canonical book without own displayed quantity, or the reason the
    /// coordinates cannot support new risk. Recomputed only when one of its
    /// inputs changed (`MarketInputs`). Trades excite the memory where they
    /// are applied (`Event::PublicTrade`); its decay is analytic, so each
    /// consumer advances a copy to its own clock and the state is not
    /// decayed at every frame.
    fn refresh_market(&mut self) -> Result<()> {
        let Some(model) = self.model.clone() else {
            self.market_inputs = None;
            return Ok(());
        };
        if self.market.is_none() || self.model_unavailable.is_some() {
            self.market_inputs = None;
            return Ok(());
        }
        let inputs = MarketInputs {
            reference_imbalance: self.reference_imbalance(self.clock_ns, model.support.maximum_market_age_ns),
            own_displayed: self.own_displayed_index()?.totals.clone(),
            book: self.book.clone(),
            gap: self.has_model_input_gap(),
            model,
        };
        let market = self.market.as_ref().ok_or("market state missing")?;
        if market.degraded.is_none()
            && self.market_inputs.as_ref().is_some_and(|last| last.same(&inputs))
        {
            return Ok(());
        }
        let market = Arc::make_mut(self.market.as_mut().ok_or("market state missing")?);
        if inputs.book.invalid.is_some() {
            market.degrade("canonical book invalid");
        } else if inputs.gap {
            market.degrade("identified public history gap");
        } else {
            market.observe_book(&inputs.model.market, &inputs.book, &inputs.own_displayed, inputs.reference_imbalance)?;
        }
        self.market_inputs = Some(inputs);
        Ok(())
    }
    /// `ExecutionBelief::condition` on the authoritative order and command
    /// facts (final design §5).
    /// The exchange time at which generation `generation` of order `id` took
    /// effect: that of the accepted Post that created it or amendment that
    /// requested it. Until its private order event has arrived, the
    /// generation's entry in the book as its order record states it.
    fn generation_receipt(&self, id: u64, generation: u64) -> Option<&Receipt> {
        self.order_generation_commands(id).find_map(|intent| {
            let creates = match &intent.command.action {
                Action::Post { key, .. } => key.id == id && key.generation == generation,
                Action::Amend { key, new_generation, .. } => key.id == id && *new_generation == generation,
                _ => false,
            };
            intent.receipt.as_ref().filter(|receipt| creates && receipt.outcome == ReceiptOutcome::Accepted)
        })
    }

    fn generation_effective_ms(&self, id: u64, generation: u64) -> Option<u64> {
        self.generation_receipt(id, generation).and_then(|r| r.effective_ms.or(r.placed_ms))
    }

    fn refresh_execution(&mut self) -> Result<()> {
        let units = *self.config.contract.units();
        if self.execution_inputs.as_ref().is_some_and(|inputs| {
            inputs.continuous_prints == self.execution.continuous_prints
                && inputs.depth_ms == self.execution.depth_ms
                && !self.execution.depth_rebased
                && inputs.orders.ptr_eq(&self.orders)
                && inputs.commands.ptr_eq(&self.commands)
                && inputs.book.shares_queue_depth(&self.book)
                && inputs.tick == units.tick
                && inputs.lot == units.lot
        }) {
            return Ok(());
        }
        let mut facts = Vec::with_capacity(self.active_order_ids().len());
        for (&id, managed) in self.active_orders() {
            let unacknowledged =
                matches!(managed.order.pending, Pending::Place | Pending::UnknownPlace);
            let receipt = self.generation_receipt(id, managed.generation);
            facts.push(OrderFact {
                order_id: id,
                generation: managed.generation,
                side: managed.order.side as i8,
                price_atoms: managed.price,
                remaining_atoms: managed.order.remaining_bound(),
                filled_atoms: managed.order.filled,
                resting: !unacknowledged,
                command_pending: managed.order.pending != Pending::None,
                reduce_only: managed.reduce_only,
                effective_ms: receipt.and_then(|r| r.effective_ms.or(r.placed_ms)),
                effect_confirmed: receipt.is_some_and(|r| r.effective_ms.is_some()),
                pending_amend: self.pending_commands_for_order(id).find_map(|(_, intent)| match &intent.command.action {
                    Action::Amend { key, new_generation, price, .. } if key.id == id && key.generation == managed.generation
                        && matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared
                            | CommandStatus::Attempted | CommandStatus::Unknown) =>
                        price.checked_mul(units.tick).map(|price_atoms| (*new_generation, price_atoms)),
                    _ => None,
                }),
            });
        }
        // The privately calibrated odds of the removal allocation; the
        // uniform base allocation without a released law (final design §6).
        let removal_odds = self.model.as_ref().and_then(|model| model.execution.queue_removal.as_ref())
            .map_or(1.0, |law| law.ahead_odds);
        self.execution
            .condition(facts, &self.book, units.tick, units.lot, removal_odds)?;
        self.execution_inputs = Some(ExecutionInputs {
            continuous_prints: self.execution.continuous_prints,
            depth_ms: self.execution.depth_ms,
            commands: self.commands.clone(),
            orders: self.orders.clone(),
            book: self.book.clone(),
            tick: units.tick,
            lot: units.lot,
        });
        Ok(())
    }
    /// The model's calibrated market support (final design §14.3): a post or
    /// amend outside it is `OutOfDomain`.
    fn support_gate(&self, model: &Model, action: &Action, now_ns: u64) -> Result<()> {
        let support = &model.support;
        let (kind, lots) = match action {
            Action::Post { lots, .. } => ("post", *lots),
            Action::Amend { total_lots, .. } => ("amend", *total_lots),
            _ => return Ok(()),
        };
        if lots <= 0 || lots > support.maximum_order_lots {
            return Err(format!(
                "OutOfDomain: {kind} of {lots} lots outside the model support"
            ));
        }
        if model.market.features.contains(&crate::control::model::MarketFeature::ReferenceImbalance)
            && self.reference_imbalance(now_ns, support.maximum_market_age_ns).is_none()
        {
            return Err("reference market ticker outside the model freshness".into());
        }
        let touch = self.external_touch()?;
        let spread = touch.spread_ticks();
        if spread < support.minimum_spread_ticks || spread > support.maximum_spread_ticks {
            return Err("OutOfDomain: spread outside the model support".into());
        }
        if touch.mark_floor_ticks < support.minimum_mark_ticks || touch.mark_floor_ticks > support.maximum_mark_ticks {
            return Err("OutOfDomain: mark outside the model support".into());
        }
        Ok(())
    }
    /// Fresh reference futures top-of-book quantity imbalance.
    pub fn reference_imbalance(&self, now_ns: u64, maximum_age_ns: u64) -> Option<f64> {
        use crate::input::PublicStream;
        self.config.contract.identity.reference_market.as_ref()?;
        let ticker = self.last_reference_ticker.as_ref()?;
        let stream = PublicStream::ReferenceBookTicker;
        let cursor = self.public_sources.get(stream.source())?;
        if cursor.identified_gap() || cursor.last_receive_ns != ticker.receive_ns {
            return None;
        }
        if now_ns.checked_sub(ticker.receive_ns)? > maximum_age_ns
            || ticker.bid_quantity <= 0 || ticker.ask_quantity <= 0
        {
            return None;
        }
        let bid = ticker.bid_quantity as f64;
        let ask = ticker.ask_quantity as f64;
        Some((bid - ask) / (bid + ask))
    }

    /// The external touch of the canonical book at the latest official mark.
    pub fn external_touch(&self) -> Result<Touch> {
        let units = self.config.contract.units();
        let mark = self
            .official_mark
            .as_ref()
            .ok_or("official mark evidence missing")?;
        let own = self.own_displayed_bounds()?;
        Touch::of_book(&self.book, own, mark, units.tick, units.lot)
    }
    /// Everything the controller reads at `now_ns`, from committed facts.
    pub fn control_inputs(&self, now_ns: u64) -> Result<ControlInputs<'_>> {
        let model = self.model.as_deref().ok_or("no installed model")?;
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = self.control_account_cut(now_ns)?;
        self.control_inputs_for_model(model, market, now_ns, &account)
    }

    /// Invalidates the cached decayed Hawkes memory so the next cut reads
    /// fresh from `market.memory`. Purely an internal read cache; no
    /// economic semantics.
    fn clear_hawkes_decayed_cache(&self) {
        let _ = self.hawkes_decayed_cache.lock().ok().map(|mut cache| *cache = None);
    }

    fn control_inputs_for_model(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        account: &ControlAccountCut,
    ) -> Result<ControlInputs<'_>> {
        if let Some(reason) = market.degraded.as_ref().or(self.model_unavailable.as_ref()) {
            return Err(format!("market coordinates unavailable: {reason}"));
        }
        if now_ns < self.clock_ns {
            return Err("decision clock regression".into());
        }
        let contract = &self.config.contract;
        let units = contract.units();
        units.validate()?;
        let age = model.support.maximum_market_age_ns;
        let mark = self
            .official_mark
            .as_ref()
            .ok_or("official mark evidence missing")?;
        for (name, received) in [("book", self.book.receive_ns), ("mark", mark.receive_ns)] {
            if received > now_ns || now_ns - received > age {
                return Err(format!("canonical {name} outside the model freshness"));
            }
        }
        if model.market.features.contains(&crate::control::model::MarketFeature::ReferenceImbalance)
            && self.reference_imbalance(now_ns, age).is_none()
        {
            return Err("reference market ticker outside the model freshness".into());
        }
        let touch = self.external_touch()?;
        let spread = touch.spread_ticks();
        let support = &model.support;
        if spread < support.minimum_spread_ticks
            || spread > support.maximum_spread_ticks
            || touch.mark_floor_ticks < support.minimum_mark_ticks
            || touch.mark_floor_ticks > support.maximum_mark_ticks
        {
            return Err("market outside the model support".into());
        }
        let memory_h = {
            let mut cached = None;
            if let Ok(cache) = self.hawkes_decayed_cache.lock() {
                if let Some((ns, h)) = cache.as_ref() {
                    if *ns == now_ns {
                        cached = Some(h.clone());
                    }
                }
            }
            cached
        };
        let memory_h = match memory_h {
            Some(h) => h,
            None => {
                let mut memory = market.memory.clone();
                memory.advance(&model.market.parameters, model.model_time(now_ns)?)?;
                let _ = self
                    .hawkes_decayed_cache
                    .lock()
                    .ok()
                    .map(|mut cache| *cache = Some((now_ns, memory.h.clone())));
                memory.h
            }
        };
        if self.ledger.position % units.lot != 0 {
            return Err("position is not a lot multiple".into());
        }
        let inventory_lots = self.ledger.position / units.lot;
        if inventory_lots.unsigned_abs() > support.maximum_inventory_lots as u64 {
            return Err("inventory outside the model support".into());
        }
        let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
        let money_per_lot_tick = contract.notional(units.tick, units.lot)? as f64 / money_scale;
        contract
            .fee_schedule
            .as_ref()
            .filter(|schedule| schedule.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule")?;
        // Capacity before checking each candidate's price and minimum notional.
        let (low, high) = account.reachable;
        let current_gross_atoms = crate::risk::GrossQuantityLimit::funding_quantity(
            self.ledger.position,
            low,
            high,
        )?;
        let legal = |side: i8| -> Result<Option<i64>> {
            let Some(room) = self.config.mandate.quote_capacity_lots(
                side,
                account.reachable,
                current_gross_atoms,
                units.lot,
                support.maximum_inventory_lots,
            )? else {
                return Ok(None);
            };
            let max_lots = room
                .min(support.maximum_order_lots)
                .min(contract.limits.max_quantity / units.lot);
            self.margin_headroom_lots(account, side, max_lots.max(0))
        };
        let bid_lots = legal(1)?;
        let ask_lots = legal(-1)?;
        let (_, funding_clock, (earliest_funding_ns, latest_funding_ns)) = self.current_inventory_funding(model, now_ns)?;
        let funding_review_limit_ns = earliest_funding_ns.min(funding_clock.valid_until_ns.unwrap_or(now_ns));
        let seconds_to_expiry = model.expires_ns.saturating_sub(now_ns) as f64 / 1e9;
        let next_command_id = self.next_command_id()?;
        let next_order_id = self.next_order_id()?;
        let operating_end_ns = self.risk_send_deadline_ns()?;
        let continuation = self.control.as_deref().map(ControlSnapshot::active_continuation);
        Ok(ControlInputs {
            now_ns,
            official_mark: mark,
            operating_end_ns,
            official_mark_risk: continuation.and_then(|value| value.official_mark_risk.as_ref()),
            funding_horizon: continuation.and_then(|value| value.funding_evidence.as_ref()),
            mark_domain_ticks: self.valuation_mark_ticks(model)?,
            inventory_lots,
            touch,
            venue_passive_touch_atoms: self.passive_touch_atoms(now_ns).ok(),
            venue_quote_bounds_atoms: self.venue_quote_bounds_atoms(now_ns).ok(),
            book: &self.book,
            contract,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            memory_h: memory_h,
            features: market.features.clone(),
            orders: self.execution.orders.values().cloned().collect(),
            pending: self.pending_commands().filter_map(|(command_id, intent)| {
                use crate::control::model::CommandOperation;
                let (key, operation, new_generation, post, amend) = match &intent.command.action {
                    Action::Post { key, side, price, lots } => {
                        (key, CommandOperation::Post, None, Some((*side, *price, *lots)), None)
                    }
                    Action::Cancel { key } => (key, CommandOperation::Cancel, None, None, None),
                    Action::Amend { key, new_generation, price, total_lots } => {
                        (key, CommandOperation::Amend, Some(*new_generation), None, Some((*price, *total_lots)))
                    }
                    Action::Reduce { .. } => return None,
                };
                let managed = self.orders.get(&key.id);
                let side = post.map(|(side, _, _)| side)
                    .or_else(|| managed.and_then(|order| i8::try_from(order.order.side).ok()));
                let Some(side @ (-1 | 1)) = side else {
                    return Some(Err("pending economic command has no Core order side"));
                };
                let waiting_after_ack = if intent.status == CommandStatus::Waiting {
                    use crate::control::kernel::joint_fill::MAX_COMMAND_DEPENDENCIES;
                    let mut outstanding = [0; MAX_COMMAND_DEPENDENCIES];
                    let mut count = 0;
                    for dependency in &intent.command.after_ack {
                        match self.commands.get(dependency).map(|prior| prior.status) {
                            Some(CommandStatus::Confirmed) => continue,
                            Some(CommandStatus::Rejected | CommandStatus::Abandoned) => return None,
                            Some(_) => {}
                            None => return Some(Err("waiting economic command has no Core predecessor")),
                        }
                        let Some(slot) = outstanding.get_mut(count) else {
                            return Some(Err("waiting economic command exceeds the joint dependency support"));
                        };
                        *slot = *dependency;
                        count += 1;
                    }
                    outstanding.sort_unstable();
                    Some(outstanding)
                } else {
                    None
                };
                Some(Ok(crate::control::select::PendingCommand {
                    command_id,
                    order_id: key.id,
                    operation,
                    side,
                    booked_filled_lots: managed.map_or(0, |order| order.order.filled / units.lot),
                    fully_filled_generation: managed.filter(|order| {
                        order.order.terminal && order.order.filled == order.order.total
                    }).map(|order| order.generation),
                    order_generation: key.generation,
                    new_generation,
                    decision_ns: intent.decision_certificate.as_ref()
                        .map_or(intent.created_ns, |decision| decision.checked_ns),
                    attempted_ns: intent.attempted_ns,
                    sent_ns: intent.sent_ns,
                    waiting_after_ack,
                    post,
                    amend,
                }))
            }).collect::<std::result::Result<Vec<_>, _>>()?,
            reachable_inventory_lots: [low / units.lot, high / units.lot],
            own_price_bounds: account.obligations.values().flat_map(|order| {
                order.prices.iter().map(|price| (order.side as i8, price / units.tick))
            }).collect(),
            unallocated: self.unallocated_inventory_lots().map_err(|reason| reason.to_string()),
            bid_lots,
            ask_lots,
            amend_allowed: contract.capabilities.amend_loses_priority,
            cancel_allowed: contract.capabilities.cancel,
            money_per_lot_tick,
            request_headroom: self.pending_command_headroom()?.min(u32::MAX as usize) as u32,
            request_windows: {
                // The cost of one economic Post, Cancel and Amend in a
                // dimension; a dimension none of them spends needs no
                // baseline (it constrains no economic command).
                let costs = |dimension: &str| ["place", "cancel", "amend"].map(|kind| self.requests.command_costs.get(kind)
                    .and_then(|costs| costs.get(dimension)).copied().unwrap_or(0));
                self.requests.budget.window_states(|dimension| costs(dimension) != [0; 3])
                    .map(|states| states.into_iter().map(|state| {
                        crate::control::select::RequestWindow { costs: costs(&state.dimension), state }
                    }).collect()).map_err(|reason| reason.to_string())
            },
            funding_review_limit_ns,
            funding_time_support_ns: [earliest_funding_ns, latest_funding_ns],
            seconds_to_expiry,
            next_order_id,
            next_command_id,
        })
    }
    /// Incremental opening-margin ceiling for one signed side. Reducing
    /// orders consume no new capital until their fills cross through flat;
    /// candidate and combined-order legality are checked at their actual prices.
    fn margin_headroom_lots(
        &self,
        account: &ControlAccountCut,
        side: i8,
        maximum_lots: i64,
    ) -> Result<Option<i64>> {
        let Some((margin, price)) = account.margin() else {
            return Ok(None);
        };
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        let position = self.ledger.position;
        let (mut lower, mut upper) = (0, maximum_lots);
        while lower < upper {
            let middle = upper - (upper - lower) / 2;
            let quantity = middle.checked_mul(lot).ok_or("margin headroom quantity overflow")?;
            let need = contract.opening_order_margin(position, side, quantity, price)?;
            if need == 0 || need <= margin.free() {
                lower = middle;
            } else {
                upper = middle - 1;
            }
        }
        Ok(Some(lower))
    }
    /// Modeled economic margin of the booked position and known working
    /// orders, in money atoms. A pending change leaves the venue state
    /// ambiguous and cannot qualify a realized capital-dual observation.
    pub fn occupied_margin_at(&self, price: i64) -> Result<Option<i128>> {
        if self.pending_commands().next().is_some() || !self.position_confirmed
            || self.unallocated_inventory_lots()? != [0, 0]
        {
            return Ok(None);
        }
        let contract = &self.config.contract;
        let position = self.ledger.position;
        let mut margin = contract.position_margin_at_mark(position, price)?;
        let mut seen = [false; 2];
        for (_, managed) in self.active_orders() {
            let order = &managed.order;
            if order.pending != Pending::None { return Ok(None); }
            if managed.reduce_only { continue; }
            if std::mem::replace(&mut seen[usize::from(order.side > 0)], true) { return Ok(None); }
            let reserve = contract.opening_order_margin(position, order.side as i8, order.total - order.filled, managed.price)?;
            margin = margin.checked_add(reserve).ok_or("economic margin overflow")?;
        }
        Ok(Some(margin))
    }
    /// Whether the command spends the authorization's request rate: an
    /// economic Post, Amend or Cancel. A protective Reduce is sent under the
    /// independent protection authority and is not a priced request.
    pub fn is_economic_command(&self, command_id: u64) -> Result<bool> {
        let intent = self.commands.get(&command_id).ok_or("unknown command")?;
        Ok(!matches!(intent.command.action, Action::Reduce { .. }))
    }
    /// Resolve the current published action at this cut. Without a current
    /// economic control nothing is quoted.
    pub fn decide(&self, now_ns: u64, check_solver_resources: fn(usize) -> Result<()>) -> Result<DecisionRecord> {
        let started = std::time::Instant::now();
        let model = self.model.as_ref().ok_or("no installed model")?;
        self.check_model_contract(model)?;
        self.check_model_available()?;
        if !self.model_cuts_verified {
            return Err("Unknown: installed model requires WAL cut verification".into());
        }
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = self.control_account_cut(now_ns)?;
        let execution_signature = self.execution_signature()?;
        let pending_command_headroom = self.pending_command_headroom()?;
        let economic_observation = self.economic_observation_with_headroom(pending_command_headroom)?;
        if !self.control_cuts_verified {
            return Err("Unknown: installed control requires WAL cut verification".into());
        }
        let inputs = self.control_inputs_for_model(model, market, now_ns, &account)?;
        let (mut decision, decision_working_cut) = {
            let published = self.control.as_deref()
                .ok_or("Unknown: no published local continuation evidence")?;
            let needs_working_cut = matches!(
                &published.continuation.approximation,
                crate::control::snapshot::ContinuationApproximation::LocalReview { .. }
            );
            let working_cut = needs_working_cut
                .then(|| self.working_transition_cut_from(
                    &execution_signature,
                    &economic_observation,
                ))
                .transpose()?;
            let control = self.economic_control(now_ns)?;
            let deadline = Self::economic_review_deadline(control, model, inputs.funding_review_limit_ns);
            let review_ns = now_ns.saturating_add((control.review_seconds * 1e9).ceil() as u64).min(deadline);
            let decision = crate::control::select::optimize_live_quotes(
                &inputs, model, control, review_ns, started, check_solver_resources,
                |plan, review_ns| {
                    if plan.commands.is_empty() {
                        return Err("live plan has no executable command".into());
                    }
                    for command in &plan.commands {
                        if matches!(command.action, Action::Post { .. } | Action::Amend { .. })
                            && self.config.mandate.operating.is_none()
                        {
                            return Err("ordinary risk requires operating authorization".into());
                        }
                        self.quote_gate_for_model(
                            &command.action,
                            now_ns,
                            Some(model),
                            Some(&account.obligations),
                        )?;
                    }
                    let preview = self.preview_plan(plan, now_ns, review_ns)?;
                    if plan.commands.iter().any(|command| preview.commands.get(&command.id)
                        .is_none_or(|intent| intent.status != CommandStatus::Prepared))
                    {
                        return Err("candidate command could not activate under current order obligations".into());
                    }
                    Ok(())
                },
                None, Some(&self.surface_history),
            )?;
            (decision, working_cut)
        };
        decision.retain_execution_evidence();
        let review_ns = decision.review_ns.min(model.expires_ns);
        let mut plan = Plan::default();
        let mut certificate = None;
        if let Choice::Candidate(index) = decision.choice {
            let chosen = &decision.evaluated[index];
            let selected_plan = &chosen.candidate.plan;
            let eligible = !chosen.candidate.risk_increasing
                || model.economic_valid_until(now_ns).is_some();
            if eligible {
                plan = selected_plan.clone();
                certificate = Some(DecisionCertificate {
                    model_sha256: decision.model_sha256.clone(),
                    basis_sha256: decision.basis_sha256.clone(),
                    decision_sha256: crate::joint::controller::fingerprint(&decision)?,
                    checked_ns: now_ns,
                    expires_ns: review_ns,
                    risk_increasing: chosen.candidate.risk_increasing,
                });
            }
        }
        let working_transition_cut = if !plan.commands.is_empty() {
            Some(match decision_working_cut {
                Some(cut) => cut,
                None => self.working_transition_cut_from(&execution_signature, &economic_observation)?,
            })
        } else {
            None
        };
        let economic_observation = Some(economic_observation);
        let only_wait_admissible = if matches!(decision.choice, Choice::Baseline) {
            // Resting orders still need fresh market-conditioned fill forecasts.
            (!inputs.orders.iter().any(|order| order.remaining_lots > 0)
                && inputs.only_wait_is_admissible()?).then_some(true)
        } else {
            None
        };
        Ok(DecisionRecord {
            sequence: self.sequence,
            decision,
            plan,
            certificate,
            review_ns,
            execution_signature,
            economic_observation,
            working_transition_cut,
            only_wait_admissible,
            service_identity_sequence: self.service_identity.as_ref().map(|identity| identity.sequence),
        })
    }
    /// Value again, at this state's cut, the baseline (Keep or Wait) and
    /// the one action `record` chose there, under `model` and `control`
    /// (#409 M4, final design §12 and §17 "自身反馈"): the same live
    /// valuation the decision ran (`select::optimize_live_quotes`) with the
    /// model and publication replaced, at the decision's own clock and
    /// review deadline. This state must be the one the decision was made
    /// on. Returns the least net advantage in money. Nothing is
    /// sent and nothing is recorded.
    pub fn revalue_decision(
        &self, record: &DecisionRecord, model: &Model, control: &ControlSnapshot,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<f64> {
        let crate::control::select::Choice::Candidate(index) = record.decision.choice else {
            return Err("only a decision that chose an action is revalued".into());
        };
        let candidate = &record.decision.evaluated.get(index)
            .ok_or("decision lacks its chosen candidate")?.candidate;
        let now_ns = record.decision.now_ns;
        self.check_model_contract(model)?;
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = self.control_account_cut(now_ns)?;
        let inputs = self.control_inputs_for_model(model, market, now_ns, &account)?;
        let decision = crate::control::select::optimize_live_quotes(
            &inputs, model, control, record.decision.review_ns, std::time::Instant::now(), check_solver_resources,
            |_, _| Err("a revaluation sends nothing".into()), Some(candidate), None,
        )?;
        if let crate::control::select::Choice::Unknown(reason) = &decision.choice {
            return Err(reason.clone());
        }
        decision.revaluation.ok_or_else(|| "the revaluation did not reach the live valuation".into())
    }

    fn economic_review_deadline(control: &ControlSnapshot, model: &Model, funding_limit_ns: u64) -> u64 {
        control.active_valid_until_ns().min(model.expires_ns)
            .min(funding_limit_ns.saturating_sub(1))
    }

    /// Ordinary quoting is ready when the installed model is current, so its
    /// structural market, FIFO, command and exit laws apply, and a current
    /// economic control with a nonflat gross domain is installed for it.
    pub fn economic_control_ready(&self, now_ns: u64) -> bool {
        self.applicable_installed_control(now_ns)
            .is_ok_and(|control| control.active_continuation().maximum_gross_lots > 0)
    }

    fn economic_control(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.current_publication(now_ns)
    }

    fn current_publication(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        let control = self.control.as_deref().ok_or("Unknown: no published continuation")?;
        if control.review_expired(now_ns) {
            return Err("Unknown: local review expired".into());
        }
        if !control.covers(now_ns) {
            return Err("Unknown: local operating publication expired or not yet active".into());
        }
        let model = self.model.as_deref().ok_or("Funding validation lacks an installed model")?;
        self.check_control_applicability(model, control, now_ns)?;
        Ok(control)
    }

    /// The applicability domain of a control snapshot at the current cut.
    ///
    /// A snapshot's validity ends only at structural facts: the operating
    /// end, the next Funding window it does not price, the official clock
    /// proof, its model and market law, and the review cadence. The facts
    /// it priced are its domain, and each use checks the current facts,
    /// under their own freshness checks, against it:
    /// - Funding: the next official window lies inside the priced window,
    ///   the current forecast rate inside the priced signed rate, and no
    ///   unpriced settlement starts inside the priced Funding-free time;
    /// - inventory and account: the reachable inventory lattice funded by
    ///   the current reconciled account and obligations lies inside the
    ///   priced value lattice for the snapshot's gross domain;
    /// - model and market law: checked by the callers' model identity;
    /// - order set: every reviewed order and command is checked by the
    ///   shared kernel against the continuation's price and gross domain.
    ///
    /// Outside the domain the control is Unknown: no new risk, protection
    /// unchanged, and the solve host schedules a new solve.
    pub fn check_control_applicability(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.check_inventory_funding_current(model, control, now_ns)?;
        let lattice = self.inventory_lattice(
            now_ns, model.support.maximum_inventory_lots, control.active_continuation().maximum_gross_lots,
        )?;
        control.inventory_values.require_lattice_coverage(&lattice).map_err(|reason| {
            format!("Unknown: the current inventory and account domain left the priced lattice: {reason}")
        })
    }

    /// Applicability of the installed continuation before WAL verification.
    /// Recovery uses this to select the payload to reauthenticate.
    pub fn applicable_installed_control(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.check_model_available()?;
        let model = self.model.as_deref().ok_or("no installed model")?;
        let market = self.market.as_deref().filter(|market| market.degraded.is_none())
            .ok_or("Unknown: installed continuation lacks covered market memory")?;
        let control = self.current_publication(now_ns)?;
        if model.expires_ns <= now_ns || control.active_model_sha256() != market.model_sha256.as_str() {
            return Err("installed continuation does not cover the current model".into());
        }
        Ok(control)
    }

    /// Check the publication order shared by control installation and model switches.
    pub fn check_control_publication_order(&self, snapshot: &ControlSnapshot, now_ns: u64) -> Result<()> {
        let publication_time = snapshot.active_published_at_ns();
        if !snapshot.covers(now_ns) || snapshot.review_expired(now_ns)
            || self.control_withdrawn_through_ns.is_some_and(|time| publication_time <= time)
            || self.control.as_ref().is_some_and(|installed| {
                publication_time < installed.active_published_at_ns()
                    || !snapshot.active_evidence_through().covers(installed.active_evidence_through())
            })
        {
            return Err("control snapshot is stale or uncommitted".into());
        }
        Ok(())
    }

    /// Tie the next published settlement to the current official forecast.
    /// The schedule encloses the cash over the whole certified mark domain.
    pub fn check_inventory_funding(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.check_inventory_funding_at(
            model, control.active_continuation(), now_ns, control.inventory_values.lots().iter().copied(),
        )
    }

    fn check_inventory_funding_current(
        &self, model: &Model, control: &ControlSnapshot, now_ns: u64,
    ) -> Result<()> {
        let continuation = control.active_continuation();
        if matches!(&continuation.approximation,
            crate::control::snapshot::ContinuationApproximation::ExactSettledFlat)
        {
            return if continuation.inventory_boundary.funding.is_empty() {
                Ok(())
            } else {
                Err("exact settled flat policy must have no Funding nodes".into())
            };
        }
        self.check_funding_domain(model, continuation, now_ns).map(|_| ())
    }

    pub fn current_inventory_funding(&self, model: &Model, now_ns: u64)
        -> Result<(&crate::facts::FundingForecast, &crate::input::AuthorityObservation, (u64, u64))>
    {
        let forecast = self.funding_forecast.as_ref()
            .ok_or("Unknown: Funding forecast unavailable at the decision cut")?;
        let age = now_ns.checked_sub(forecast.receive_ns)
            .ok_or("Unknown: Funding forecast received after the decision cut")?;
        if age > model.support.maximum_market_age_ns {
            return Err("Unknown: Funding forecast outside model freshness".into());
        }
        let endpoint = "/fapi/v1/time";
        let clock = self.authority_sources.get(endpoint)
            .filter(|proof| !self.authority_faults.contains_key(endpoint)
                && proof.receive_ns <= now_ns
                && proof.valid_until_ns.is_some_and(|until| now_ns < until))
            .ok_or("Unknown: Funding requires a current official clock proof")?;
        let bounds = clock.exchange_clock_bounds_ns(forecast.next_funding_ms)
            .ok_or("Unknown: Funding settlement clock is unbounded")?;
        if bounds.0 <= now_ns {
            return Err("Unknown: the next Funding settlement may already have occurred".into());
        }
        Ok((forecast, clock, bounds))
    }

    fn no_settlement_schedule_sha(
        through: &crate::control::model::Watermark, forecast: &crate::facts::FundingForecast,
        clock: &crate::input::AuthorityObservation, next_window_ns: (u64, u64), operating_end_ns: u64,
    ) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            "funding-before-next-official-settlement-v3", through, forecast, clock, next_window_ns, operating_end_ns,
        ))
    }

    /// The end of the valuation (final design §10: "生产决策的目标是现行授权
    /// 期限的净价值"; §4: Funding and the authorization end are real
    /// calendar boundaries, no pseudo TTL): the authorized operating end T
    /// and the model's own economic end, which is that same mandate end
    /// (the model expires with the authorization). Neither the clock
    /// proof's validity nor the authorized review step ends the valuation:
    /// the proof only gates sending and the freshness of the decision cut
    /// (the continuation's `valid_until_ns`), and the review step is the
    /// length of one decision's review, not the horizon of the value. The
    /// account and the Funding forecast must be valid at this cut; their
    /// refresh deadlines are input freshness, rechecked at every use.
    pub fn valuation_end(&self, model: &Model, now: u64) -> Result<u64> {
        self.reconciled(now)?;
        self.current_inventory_funding(model, now)?;
        let model_end = model.economic_valid_until(now).ok_or("Unknown: no current economic model horizon")?;
        let end = model_end.min(self.config.mandate.expires_ns.ok_or("missing operating mandate end")?);
        if end <= now { return Err("Unknown: no positive local evaluation horizon".into()); }
        Ok(end)
    }

    /// The Funding calendar of the valuation (final design §10, §4): every
    /// regular settlement before the valuation end with a point law and a
    /// support (`predictions`, in settlement order, the first the venue's
    /// next settlement), mapped to the local clock by the current official
    /// clock proof. The valued horizon stops just before the first
    /// settlement without such a law; past the valuation end the next
    /// settlement is the first excluded one. The clock proof maps the
    /// calendar but does not end it: its validity bounds the published
    /// control's applicability (`valid_until_ns`), not the valuation.
    pub fn funding_horizon_from_facts(
        &self, model: &Model, through: &crate::control::model::Watermark,
        predictions: &[crate::facts::LocalFundingPrediction],
    ) -> Result<crate::control::snapshot::HorizonFundingEvidence> {
        let now_ns = self.clock_ns;
        let mut operating_end_ns = self.valuation_end(model, now_ns)?;
        if operating_end_ns <= now_ns || !model.evidence_covered_by(through) {
            return Err("Funding valuation on a live horizon at a committed model evidence cut".into());
        }
        let history = self.funding_history.as_ref().filter(|history| history.complete)
            .ok_or("complete Funding settlement history")?;
        let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(model, now_ns)
            .map_err(|reason| reason.strip_prefix("Unknown: ").unwrap_or(&reason).to_owned())?;
        // The regular cadence; without one (a Special settlement or an
        // irregular history) only the time before the next settlement is
        // valued.
        let cadence = history.following_regular_settlement_ms(forecast.next_funding_ms)
            .map(|following| following - forecast.next_funding_ms);
        let mut settlements = Vec::new();
        let mut first_excluded = earliest_ns;
        let mut window = (earliest_ns, latest_ns);
        for steps in 0u64.. {
            if window.0 > operating_end_ns {
                break;
            }
            // Without a regular calendar the settlement after the next is
            // unknown, and so is the time a valued next settlement leaves
            // Funding-free: value only the time before the next one.
            let Some(cadence) = cadence else {
                operating_end_ns = earliest_ns.checked_sub(1).ok_or("Funding clock underflow")?;
                break;
            };
            let target_ms = forecast.next_funding_ms.checked_add(steps.checked_mul(cadence).ok_or("Funding calendar overflow")?)
                .ok_or("Funding calendar overflow")?;
            if steps > 0 {
                window = clock.exchange_clock_bounds_ns(target_ms).ok_or("Funding settlement clock is unbounded")?;
                if window.0 > operating_end_ns {
                    first_excluded = window.0;
                    break;
                }
            }
            first_excluded = window.0;
            let Some(prediction) = predictions.get(steps as usize).filter(|prediction| prediction.target_ms == target_ms
                && crate::control::model::is_sha256(&prediction.evidence_sha256))
                .filter(|_| window.1 <= operating_end_ns)
            else {
                operating_end_ns = window.0.checked_sub(1).ok_or("Funding clock underflow")?;
                break;
            };
            prediction.rate.validate()?;
            prediction.cash.validate()?;
            if !prediction.rate.contains(prediction.point_rate) {
                return Err("Funding point rate outside its prediction support".into());
            }
            // The next settlement's support also holds the venue's current
            // forecast, which each use checks against it.
            let rate = if steps == 0 { prediction.rate.hull(forecast.rate_interval()?) } else { prediction.rate };
            settlements.push(crate::control::snapshot::HorizonFundingSettlement {
                earliest_ns: window.0, latest_ns: window.1, rate,
                point_rate: prediction.point_rate,
                cash: prediction.cash.clone(),
                point_data_weight: prediction.point_data_weight,
                rate_evidence_sha256: prediction.evidence_sha256.clone(),
            });
            // The settlement after the last valued one is the first excluded.
            let following = target_ms.checked_add(cadence).ok_or("Funding calendar overflow")?;
            first_excluded = clock.exchange_clock_bounds_ns(following)
                .filter(|&(earliest, _)| earliest > window.1)
                .ok_or("following Funding settlement clock is unbounded or overlapping")?.0;
        }
        if first_excluded <= operating_end_ns {
            operating_end_ns = first_excluded.checked_sub(1).ok_or("Funding clock underflow")?;
        }
        // Settlements are published latest first.
        settlements.reverse();
        // The forecast is fresh here and is checked again at every use
        // against the priced settlement window and rate.
        let valid_until_ns = operating_end_ns;
        if valid_until_ns <= now_ns {
            return Err("Funding horizon with positive remaining validity".into());
        }
        Ok(crate::control::snapshot::HorizonFundingEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: self.authorization_identity()?.to_owned(),
            schedule_sha256: if settlements.is_empty() {
                Self::no_settlement_schedule_sha(through, forecast, clock, (earliest_ns, latest_ns), operating_end_ns)?
            } else {
                crate::joint::controller::fingerprint(&("local-regular-funding-calendar-v3", through,
                    &self.funding_history, forecast, clock, &settlements, first_excluded, operating_end_ns))?
            },
            first_excluded_earliest_ns: first_excluded,
            valuation_cut_sha256: self.working_transition_cut()?,
            operating_end_ns,
            valid_until_ns,
            settlements,
        })
    }

    fn inventory_funding_cash_per_long_lot(
        &self, model: &Model, rate: crate::control::interval::Interval,
    ) -> Result<crate::control::interval::Interval> {
        rate.validate()?;
        self.official_mark_support_money_per_lot(model)?.mul(rate)?.scale(-1.0)
    }

    /// The native-precision Official Mark expressed in money per lot.
    /// Terminal disposal uses the same closing coordinate as its cashflows.
    pub fn official_mark_point_money_per_lot(&self) -> Result<Option<f64>> {
        let contract = &self.config.contract;
        let Some(mark) = &self.official_mark else { return Ok(None) };
        let (price, denominator) = mark.exact_ticks(contract.units().tick)?;
        let money_per_lot_tick = contract.notional(contract.units().tick, contract.units().lot)? as f64
            / 10_f64.powi(i32::from(contract.money_decimals));
        Ok(Some(price as f64 / denominator as f64 * money_per_lot_tick))
    }

    /// The Official Mark domain, in money per lot, that valuations price:
    /// the current Official Mark within the authorized operating stress move
    /// (the price shock the risk checks already assume), inside the model's
    /// market support. Without an authorized stress scenario it is the whole
    /// support. A valuation applies while the current Official Mark lies in
    /// the domain it priced (`check_mark_valuation_domain`).
    pub fn official_mark_support_money_per_lot(
        &self, model: &Model,
    ) -> Result<crate::control::interval::Interval> {
        use crate::control::interval::Interval;

        let contract = &self.config.contract;
        let units = contract.units();
        let money_scale = 10_i128.checked_pow(u32::from(contract.money_decimals))
            .ok_or("Official Mark money scale overflow")?;
        let mut minimum_mark = i128::from(model.support.minimum_mark_ticks) * i128::from(units.tick);
        // Market support uses floored ticks. Valuation uses every exact
        // Official Mark in those ticks: the closure of the last tick.
        let mut maximum_mark = (i128::from(model.support.maximum_mark_ticks) + 1) * i128::from(units.tick);
        let stress = self.config.mandate.operating.as_ref().and_then(|scope| scope.operating_stress);
        if let Some(stress) = stress {
            let mark_ticks = i128::from(self.official_mark.as_ref()
                .ok_or("Unknown: valuation needs a current Official Mark")?.floor_ticks(units.tick)?);
            let low_ticks = mark_ticks - crate::contracts::ratio_ceil(mark_ticks, i128::from(stress.price_move_bps), 10_000)?;
            let high_ticks = mark_ticks + 1 + crate::contracts::ratio_ceil(mark_ticks + 1, i128::from(stress.price_move_bps), 10_000)?;
            minimum_mark = minimum_mark.max(low_ticks * i128::from(units.tick));
            maximum_mark = maximum_mark.min(high_ticks * i128::from(units.tick));
            if minimum_mark > maximum_mark {
                return Err("Unknown: current Official Mark lies outside the model market support".into());
            }
        }
        let mark = Interval::from_integer(minimum_mark).hull(Interval::from_integer(maximum_mark));
        let money = Interval::from_integer(contract.notional(1, units.lot)?)
            .div_positive(Interval::from_integer(money_scale))?;
        mark.mul(money)
    }

    /// The Official Mark ticks valuations price: the current Official Mark
    /// within the authorized operating stress move, inside the model's market
    /// support (the same domain as `official_mark_support_money_per_lot`).
    pub fn valuation_mark_ticks(&self, model: &Model) -> Result<crate::control::interval::Interval> {
        use crate::control::interval::Interval;
        let support = model.support.mark_ticks_interval()?;
        let Some(stress) = self.config.mandate.operating.as_ref().and_then(|scope| scope.operating_stress) else {
            return Ok(support);
        };
        let mark_ticks = i128::from(self.official_mark.as_ref()
            .ok_or("Unknown: valuation needs a current Official Mark")?.floor_ticks(self.config.contract.units().tick)?);
        let low = mark_ticks - crate::contracts::ratio_ceil(mark_ticks, i128::from(stress.price_move_bps), 10_000)?;
        let high = mark_ticks + 1 + crate::contracts::ratio_ceil(mark_ticks + 1, i128::from(stress.price_move_bps), 10_000)?;
        let domain = Interval::from_integer(low).hull(Interval::from_integer(high));
        let lower = domain.lower.max(support.lower);
        let upper = domain.upper.min(support.upper);
        if lower > upper {
            return Err("Unknown: current Official Mark lies outside the model market support".into());
        }
        Interval::new(lower, upper)
    }

    /// The current Official Mark lies in a priced valuation domain.
    pub fn check_mark_valuation_domain(&self, priced: crate::control::interval::Interval) -> Result<()> {
        use crate::control::interval::Interval;
        let contract = &self.config.contract;
        let units = contract.units();
        let money_scale = 10_i128.checked_pow(u32::from(contract.money_decimals))
            .ok_or("Official Mark money scale overflow")?;
        // The exact Official Mark in price atoms.
        let exact = self.official_mark.as_ref()
            .ok_or("Unknown: valuation needs a current Official Mark")?.exact_atoms()?;
        let mark = Interval::from_integer(exact).div_positive(Interval::from_integer(
            10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE))))?;
        let current = mark.mul(Interval::from_integer(contract.notional(1, units.lot)?)
            .div_positive(Interval::from_integer(money_scale))?)?;
        if current.lower < priced.lower || current.upper > priced.upper {
            return Err("Unknown: the current Official Mark left the priced valuation domain".into());
        }
        Ok(())
    }

    fn check_inventory_funding_at(
        &self,
        model: &Model,
        continuation: &crate::control::snapshot::LocalContinuation,
        now_ns: u64,
        inventory: impl IntoIterator<Item = i64>,
    ) -> Result<()> {
        use crate::control::interval::Interval;

        let boundary = &continuation.inventory_boundary;
        if matches!(&continuation.approximation, crate::control::snapshot::ContinuationApproximation::ExactSettledFlat) {
            if !boundary.funding.is_empty() {
                return Err("exact settled flat policy must have no Funding nodes".into());
            }
            return Ok(());
        }
        let (forecast, _, (earliest_ns, latest_ns)) =
            self.check_funding_domain(model, continuation, now_ns)?;
        let next = boundary.funding.iter()
            .filter(|cash| cash.settlement_ns > now_ns).min_by_key(|cash| cash.settlement_ns);
        if earliest_ns > continuation.operating_end_ns {
            if next.is_some() { return Err("Unknown: published Funding precedes the official next settlement".into()); }
            return Ok(());
        }
        let cash = next.filter(|cash| cash.earliest_ns > now_ns
            && cash.earliest_ns <= earliest_ns && cash.settlement_ns >= latest_ns)
            .ok_or("Unknown: inventory continuation lacks the next Funding boundary")?;
        let cash_per_long_lot = self.inventory_funding_cash_per_long_lot(model, forecast.rate_interval()?)?;
        let scope = continuation.funding_evidence.as_ref()
            .ok_or("Unknown: inventory continuation lacks signed Funding evidence")?;
        for (settlement, cash) in scope.settlements.iter().zip(&boundary.funding) {
            let signed_cash_per_lot = self.inventory_funding_cash_per_long_lot(model, settlement.rate)?;
            for (terminal, published) in boundary.terminal.iter().zip(&cash.cash_by_state) {
                let lots = Interval::from_integer(i128::from(terminal.lots));
                if *published != signed_cash_per_lot.mul(lots)?.hull(Interval::point(settlement.cash.at(terminal.lots))) {
                    return Err("Unknown: Funding cash differs from its signed rate and inventory support".into());
                }
            }
        }
        let mut inventory = inventory.into_iter().peekable();
        let Some(&first) = inventory.peek() else { return Ok(()) };
        let start = boundary.terminal.partition_point(|state| state.lots < first);
        let mut published = boundary.terminal.iter().zip(&cash.cash_by_state).skip(start);
        for lots in inventory {
            let (_, bound) = published.find(|(state, _)| state.lots >= lots)
                .filter(|(state, _)| state.lots == lots)
                .ok_or("Unknown: no Funding cash bound for the inventory coordinate")?;
            let expected = cash_per_long_lot.mul(Interval::from_integer(i128::from(lots)))?;
            if bound.lower > expected.lower || bound.upper < expected.upper {
                return Err("Unknown: inventory Funding cash does not enclose current rate and mark support".into());
            }
        }
        Ok(())
    }

    fn check_funding_domain(
        &self,
        model: &Model,
        continuation: &crate::control::snapshot::LocalContinuation,
        now_ns: u64,
    ) -> Result<(
        &crate::facts::FundingForecast,
        &crate::input::AuthorityObservation,
        (u64, u64),
    )> {
        let history = self.funding_history.as_ref()
            .ok_or("Unknown: Funding history evidence unavailable")?;
        if !history.complete {
            return Err("Unknown: Funding history evidence is incomplete".into());
        }
        let (forecast, clock, window) = self.current_inventory_funding(model, now_ns)?;
        let scope = continuation.funding_evidence.as_ref()
            .ok_or("Unknown: inventory continuation lacks horizon Funding evidence")?;
        if !crate::control::model::is_sha256(&scope.schedule_sha256) {
            return Err("Unknown: horizon Funding evidence lacks its schedule identity".into());
        }
        // The priced calendar is the applicability domain. A newer forecast
        // or clock proof applies while the next official window lies inside
        // the priced window and its rate inside the priced signed rate.
        // Settlements are priced latest first; the last one is the next.
        let first_excluded = match scope.settlements.split_last() {
            None => window.0,
            Some((next, later)) => {
                if window.0 < next.earliest_ns || window.1 > next.latest_ns {
                    return Err("Unknown: the next official Funding window left the priced settlement window".into());
                }
                let rate = forecast.rate_interval()?;
                if rate.lower < next.rate.lower || rate.upper > next.rate.upper {
                    return Err("Unknown: the current Funding forecast left the priced settlement rate".into());
                }
                let following_ms = history.following_regular_settlement_ms(forecast.next_funding_ms)
                    .ok_or("Unknown: regular Funding calendar lacks a positive settlement interval")?;
                let cadence = following_ms - forecast.next_funding_ms;
                // Each later priced settlement is the regular one its place
                // in the calendar names, on the current clock.
                for (steps, priced) in later.iter().rev().enumerate() {
                    let at = (steps as u64 + 1).checked_mul(cadence)
                        .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                        .ok_or("Unknown: Funding calendar overflow")?;
                    let (earliest, latest) = clock.exchange_clock_bounds_ns(at)
                        .ok_or("Unknown: a priced Funding settlement clock is unbounded")?;
                    if earliest < priced.earliest_ns || latest > priced.latest_ns {
                        return Err("Unknown: a later official Funding window left its priced settlement window".into());
                    }
                }
                let after = (scope.settlements.len() as u64).checked_mul(cadence)
                    .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                    .ok_or("Unknown: Funding calendar overflow")?;
                clock.exchange_clock_bounds_ns(after)
                    .filter(|&(earliest, _)| earliest > scope.settlements[0].latest_ns)
                    .ok_or("Unknown: following Funding settlement clock is unbounded or overlapping")?.0
            }
        };
        // Exit and clearance paths were priced Funding-free through the
        // earlier of the disposal cutoff and the first excluded settlement,
        // and never before the operating end. No settlement the valuation
        // does not price may start inside that time.
        let funding_free_through = scope.first_excluded_earliest_ns.saturating_sub(1)
            .min(self.config.mandate.disposal_cutoff_ns.unwrap_or(u64::MAX))
            .max(scope.operating_end_ns);
        if first_excluded <= funding_free_through {
            return Err("Unknown: an unpriced Funding settlement may start inside the priced Funding-free time".into());
        }
        Ok((forecast, clock, window))
    }

    pub(crate) fn decision_basis_sha256(&self, now_ns: u64) -> Result<String> {
        self.economic_control(now_ns)?.sha256()
    }
    /// Apply a committed decision record at `now_ns`.
    fn apply_decision(&mut self, record: &Arc<DecisionRecord>, now_ns: u64) -> Result<()> {
        self.clock(now_ns)?;
        let model = self.model.clone().ok_or("decision without an installed model")?;
        let execution_signature = self.execution_signature_like(&record.execution_signature)?;
        // A decision evaluated off the event thread binds the earlier cut it
        // was evaluated at: no order or command changed since (same execution
        // signature), the cut is no older than the model's market freshness,
        // and the record's own economic and working cuts stand for that cut.
        // Every account, risk and legality check below uses the current state.
        let evaluated_ns = record.decision.now_ns;
        let deferred = evaluated_ns < now_ns;
        if deferred && (record.sequence > self.sequence
            || now_ns - evaluated_ns > model.support.maximum_market_age_ns)
        {
            return Err(format!("deferred decision is stale or ahead of the state: age {} ms of {} ms, sequence {} of {}",
                now_ns.saturating_sub(evaluated_ns) / 1_000_000, model.support.maximum_market_age_ns / 1_000_000,
                record.sequence, self.sequence));
        }
        let economic_observation = record.economic_observation.as_ref()
            .map(|_| self.economic_observation()).transpose()?;
        let working_transition_cut = if deferred {
            record.working_transition_cut.clone()
        } else {
            record.working_transition_cut.as_ref().map(|_| {
                self.working_transition_cut_from(
                    &execution_signature,
                    economic_observation.as_deref().ok_or("economic cut identity missing")?,
                )
            }).transpose()?
        };
        let unbound = if !deferred && record.sequence != self.sequence {
            Some("sequence")
        } else if evaluated_ns > now_ns {
            Some("evaluation time")
        } else if record.decision.model_sha256 != model.sha256()? {
            Some("model")
        } else if record.review_ns <= now_ns {
            Some("review elapsed")
        } else if record.review_ns != record.decision.review_ns.min(model.expires_ns) {
            Some("review")
        } else if record.execution_signature != execution_signature {
            Some("execution signature")
        } else if !deferred && record.economic_observation.as_ref().is_some_and(|expected| {
            economic_observation.as_ref() != Some(expected)
        }) {
            Some("economic observation")
        } else {
            None
        };
        if let Some(part) = unbound {
            return Err(format!("decision does not bind the current cut: {part}").into());
        }
        let control = self.economic_control(now_ns)?;
        if record.decision.basis_sha256 != control.sha256()? || record.review_ns > control.active_valid_until_ns() {
            return Err("decision does not bind the current cut: control".into());
        }
        if self
            .last_decision
            .as_ref()
            .is_some_and(|last| record.decision.now_ns <= last.decision.now_ns)
        {
            return Err("decision did not advance physical time".into());
        }
        match &record.certificate {
            Some(certificate) => {
                let Choice::Candidate(index) = record.decision.choice else {
                    return Err("certificate without a chosen candidate".into());
                };
                let chosen = record.decision.evaluated.get(index).ok_or("decision candidate index is invalid")?;
                if chosen.candidate.plan != record.plan
                    || certificate.checked_ns != evaluated_ns
                    || certificate.expires_ns != record.review_ns
                    || certificate.model_sha256 != record.decision.model_sha256
                    || certificate.basis_sha256 != record.decision.basis_sha256
                    || certificate.decision_sha256
                        != crate::joint::controller::fingerprint(&record.decision)?
                    || certificate.risk_increasing != chosen.candidate.risk_increasing
                {
                    return Err("decision certificate does not describe its plan".into());
                }
                {
                    let inputs = self.control_inputs(now_ns)?;
                    if record.review_ns > Self::economic_review_deadline(control, &model, inputs.funding_review_limit_ns) {
                        return Err("economic decision exceeds its review deadline".into());
                    }
                    if record.decision.selected_plan(&inputs)? != record.plan {
                        return Err("economic plan does not match the committed desired state".into());
                    }
                    let risk_increasing = record.plan.commands.iter().any(|command| {
                        matches!(command.action, Action::Post { .. } | Action::Amend { .. })
                    });
                    if certificate.risk_increasing != risk_increasing {
                        return Err("economic certificate misclassifies command risk".into());
                    }
                    if record.plan.commands.len() > 2 || record.plan.commands.iter().any(|command| {
                        matches!(command.action, Action::Reduce { .. })
                    }) {
                        return Err("economic quote plan has an unsupported command set".into());
                    }
                    let paired_posts = if let [first, second] = record.plan.commands.as_slice() {
                        matches!((&first.action, &second.action),
                            (Action::Post { side: first_side, .. }, Action::Post { side: second_side, .. })
                                if first_side != second_side)
                    } else {
                        false
                    };
                    if record.plan.commands.len() == 2 && !paired_posts {
                        return Err("multi-command economic plan must be a two-sided Post pair".into());
                    }
                    let protective = record.plan.commands.len() == 1
                        && matches!(record.plan.commands[0].action, Action::Cancel { .. })
                        && record.decision.protective_cancel_matches(chosen);
                    if working_transition_cut.is_none()
                        || record.working_transition_cut.as_ref() != working_transition_cut.as_ref()
                        || !(record.decision.economic_admission_matches(chosen) || protective)
                    {
                        return Err("economic command lacks a positive live advantage estimate".into());
                    }
                }
                if certificate.risk_increasing {
                    if self.config.mandate.operating.is_none() {
                        return Err("missing operating authorization".into());
                    }
                    if model.economic_valid_until(now_ns).is_none_or(|end| record.review_ns > end) {
                        return Err("economic decision exceeds its model's economic horizon".into());
                    }
                }
                let deadline = record.review_ns.min(self.risk_send_deadline_ns()?);
                self.prepare(&record.plan, now_ns, deadline)?;
                if working_transition_cut.is_some() {
                    // Bind the order belief after incorporating this command's own preparation.
                    self.refresh_execution()?;
                }
                for command in &record.plan.commands {
                    if let Action::Cancel { key } = &command.action {
                        let filled = self.orders.get(&key.id).ok_or("economic cancel target missing")?.order.filled;
                        self.commands.get_mut(&command.id).ok_or("missing decided cancel")?
                            .economic_cancel_filled = Some(filled);
                    }
                    if matches!(command.action, Action::Post { .. } | Action::Amend { .. } | Action::Cancel { .. }) {
                        let prepared_working_cut = working_transition_cut
                            .as_ref()
                            .map(|_| self.prepared_working_cut(command.id))
                            .transpose()?;
                        let intent = self
                            .commands
                            .get_mut(&command.id)
                            .ok_or("missing decided intent")?;
                        intent.expires_ns = intent.expires_ns.min(deadline);
                        intent.decision_certificate = Some(certificate.clone());
                        intent.prepared_working_cut = prepared_working_cut;
                    }
                }
                self.protective_cancel_ttl_ns = None;
            }
            None => {
                if !record.plan.commands.is_empty() {
                    return Err("a plan without a certificate cannot be prepared".into());
                }
                // Keep or Unknown: resting orders stay
                // while the independent risk check admits their reachable
                // exposure; otherwise protection withdraws them (§14.3).
                self.protective_cancel_ttl_ns = if !self.active_order_ids().is_empty()
                    && self.check_risk(now_ns).is_err()
                {
                    Some(self.feedback_cancel_ttl_ns)
                } else {
                    None
                };
            }
        }
        self.last_decision = Some(Arc::clone(record));
        Ok(())
    }
    pub fn quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        self.quote_gate_for_model(action, now_ns, self.model.as_deref(), None)
    }

    fn quote_gate_for_model(
        &self,
        action: &Action,
        now_ns: u64,
        model: Option<&Model>,
        obligations: Option<&BTreeMap<u64, OwnDisplay>>,
    ) -> Result<()> {
        if matches!(action, Action::Post { .. } | Action::Amend { .. }) {
            self.check_model_available()?;
            let model = model.ok_or("OutOfDomain: no model declares a support")?;
            self.support_gate(model, action, now_ns)?;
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
        self.passive_quote_eligibility_from(action, now_ns, obligations)?;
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
                != self.contract_identity()?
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
        if self.config.contract.price_band.is_none() {
            return Ok(());
        }
        let Some((side, price)) = self.quote_side_price(action)? else {
            return Ok(());
        };
        let [minimum_ask, maximum_bid] = self.venue_quote_bounds_atoms(now_ns)?;
        let price = i128::from(price.checked_mul(self.config.contract.units().tick).ok_or("price overflow")?);
        if side == 0 || price <= 0 {
            return Err("invalid price band check".into());
        }
        if (side > 0 && price > maximum_bid) || (side < 0 && price < minimum_ask) {
            return Err("quote outside the venue price band around the official mark".into());
        }
        Ok(())
    }

    fn venue_quote_bounds_atoms(&self, now_ns: u64) -> Result<[i128; 2]> {
        let Some(band) = &self.config.contract.price_band else {
            return Ok([1, i128::from(i64::MAX)]);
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
        if now_ns.checked_sub(mark.receive_ns).is_none_or(|age| age > maximum_age_ns) {
            return Err("official mark too old for the price band: new quotes withheld".into());
        }
        band.quote_bounds(mark.price_atoms, gate.safety_margin_bp)
    }

    fn passive_quote_eligibility_from(
        &self,
        action: &Action,
        now_ns: u64,
        obligations: Option<&BTreeMap<u64, OwnDisplay>>,
    ) -> Result<()> {
        let Some((side, price_ticks)) = self.quote_side_price(action)? else {
            return Ok(());
        };
        self.config
            .contract
            .fee_schedule
            .as_ref()
            .filter(|schedule| schedule.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule: new quotes withheld")?;
        let price = price_ticks
            .checked_mul(self.config.contract.units().tick)
            .ok_or("quote price overflow")?;
        if self.book.invalid.is_some() {
            return Err("passive quote requires valid canonical book".into());
        }
        let current_obligations;
        let obligations = match obligations {
            Some(obligations) => obligations,
            None => {
                current_obligations = self.execution_obligations()?;
                &current_obligations
            }
        };
        if obligations.values().any(|order| order.side != side
            && order.prices.iter().any(|&own| if side > 0 { price >= own } else { price <= own }))
        { return Err("quote crosses a reachable opposite own order".into()); }
        let (bid, ask) = self.passive_touch_atoms(now_ns)?;
        if (side > 0 && price >= ask) || (side < 0 && price <= bid) {
            return Err("post-only quote at or through opposite touch".into());
        }
        Ok(())
    }

    fn passive_touch_atoms(&self, now_ns: u64) -> Result<(i64, i64)> {
        if self.book.invalid.is_some() {
            return Err("passive quote requires valid canonical book".into());
        }
        let depth_bid = *self
            .book
            .bids
            .last_key_value()
            .ok_or("missing canonical bid")?
            .0;
        let depth_ask = *self
            .book
            .asks
            .first_key_value()
            .ok_or("missing canonical ask")?
            .0;
        let source = crate::input::PublicStream::BookTicker.source();
        let ttl_ns = self
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("public health TTL overflow")?;
        let (bid, ask) = self
            .last_ticker
            .as_ref()
            .filter(|ticker| {
                ticker.receive_ns >= self.book.receive_ns
                    && now_ns
                        .checked_sub(ticker.receive_ns)
                        .is_some_and(|age| age < ttl_ns)
                    && self.public_sources.get(source).is_some_and(|cursor| {
                        !cursor.identified_gap() && cursor.last_receive_ns == ticker.receive_ns
                    })
            })
            .map_or((depth_bid, depth_ask), |ticker| (ticker.bid, ticker.ask));
        if bid <= 0 || bid >= ask {
            return Err("post-only quote at or through opposite touch".into());
        }
        Ok((bid, ask))
    }
    /// Activate after `activate_ready` has checked current quote gates.
    fn activate_prechecked(&mut self, intent: &Intent, now: u64) -> Result<()> {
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
                    || self.active_orders().len() >= self.config.maximum_orders
                    || self.orders.contains_key(&key.id)
                {
                    return Err("unsupported post or reused order identity".into());
                }
                let (price, quantity) = self.units(*price, *lots)?;
                self.config.contract.limits.check(price, quantity, false)?;
                self.activate_maker_order(
                    key.id,
                    ManagedOrder {
                        order: Order::new(i64::from(*side), quantity)?,
                        generation: key.generation,
                        price,
                        reduce_only: false,
                    },
                    None,
                    now,
                )?;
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
                let mut order = self.orders.get(&key.id).ok_or("unknown amend order")?.clone();
                if order.generation != key.generation || *new_generation <= key.generation {
                    return Err("stale amend generation".into());
                }
                let previous_price = order.price;
                order.order.begin(Pending::Amend {
                    new_total: quantity,
                })?;
                // Reserve both old and prospective price until definitive outcome.
                order.price = order.price.max(price);
                self.activate_maker_order(key.id, order, Some((intent.command.id, previous_price)), now)?;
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
                self.refresh_order_indexes(intent.command.id);
            }
        }
        Ok(())
    }

    fn activate_maker_order(
        &mut self,
        order_id: u64,
        order: ManagedOrder,
        amendment: Option<(u64, i64)>,
        now: u64,
    ) -> Result<()> {
        let previous_amendment_price = if let Some((command_id, price)) = amendment {
            let intent = self.commands.get_mut(&command_id).ok_or("missing amendment intent")?;
            intent.previous_price.replace(price)
        } else {
            None
        };
        let previous_order = self.orders.insert(order_id, order);
        self.refresh_order_membership(order_id);
        // Risk reads tentative obligations directly. Commit the display cache
        // only after admission so it needs no rollback.
        if let Err(reason) = self.check_risk(now) {
            if let Some(previous) = previous_order {
                self.orders.insert(order_id, previous);
            } else {
                self.orders.remove(&order_id);
            }
            if let Some((command_id, _)) = amendment {
                self.commands.get_mut(&command_id).expect("amendment intent was staged").previous_price =
                    previous_amendment_price;
            }
            self.refresh_order_membership(order_id);
            return Err(reason);
        }
        self.refresh_own_displayed(order_id);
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
        for (id, managed) in self.active_orders() {
            if *id == own_order {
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
    /// Whether an attempted write (admitted, not yet handed to
    /// its socket) still passes, at `now_ns` and on this state, every check
    /// its `Event::Attempt` made: the intent unexpired under the same rules;
    /// a reduce still opposing confirmed inventory; a post or amend within
    /// the risk mandate on reconciled, usable facts, with official fee eligibility
    /// and the price band at the current book and mark, not crossing the
    /// current canonical book (post-only), with the independent health and
    /// deadman gate armed and loss budget left. Nothing is reserved again.
    /// A cancel must still target the same live order generation.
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
        self.check_current_command_evidence(intent)?;
        let action = &intent.command.action;
        match action {
            Action::Cancel { .. } => return self.check_cancel_intent(intent, now_ns),
            Action::Reduce { side, lots, .. } => {
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                return self.check_reduce(command_id, *side, quantity);
            }
            Action::Post { .. } | Action::Amend { .. } => {}
        }
        self.check_maker_commitment(intent, now_ns)?;
        let model = self.model.as_ref().ok_or("risk intent lacks its model")?;
        model.market.memory_error_at(self.model_since_ns, now_ns)?;
        self.check_maker_send_risk(action, now_ns)?;
        let mut safety = self.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if !safety.healthy(self.config.contract.identity.rules_version) || !safety.armed() {
            return Err("independent health/deadman gate is not armed".into());
        }
        Ok(())
    }
    fn check_cancel_target(&self, command: &Command) -> Result<()> {
        let Action::Cancel { key } = &command.action else {
            return Err("cancel audit requires a pure cancel".into());
        };
        let order = self.orders.get(&key.id).ok_or("cancel target absent")?;
        if order.generation != key.generation
            || order.order.pending != Pending::Cancel
            || order.order.terminal
        {
            return Err("cancel target no longer matches its live generation".into());
        }
        Ok(())
    }
    fn check_cancel_intent(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        self.check_cancel_target(&intent.command)?;
        self.check_prepared_working_cut(intent)?;
        if let Some(filled_at_decision) = intent.economic_cancel_filled {
            let order_id = Self::command_order_id(&intent.command);
            if self.orders.get(&order_id).is_none_or(|order| order.order.filled != filled_at_decision) {
                return Err("economic cancel target filled after valuation".into());
            }
            let certificate = intent.decision_certificate.as_ref()
                .ok_or("economic cancel lacks its publication certificate")?;
            let control = self.current_publication(now_ns)?;
            if now_ns >= certificate.expires_ns
                || control.sha256()? != certificate.basis_sha256
            {
                return Err("economic cancel publication is no longer applicable".into());
            }
        }
        Ok(())
    }
    /// Shared by the scheduler and the durable withdrawal event. A waiting
    /// child has no prepared order mutation to undo; exchange eligibility
    /// is checked upon activation, not against an unconfirmed predecessor.
    fn unsent_maker_eligibility(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        self.check_maker_commitment(intent, now_ns)?;
        if intent.status == CommandStatus::Prepared {
            self.quote_gate(&intent.command.action, now_ns)?;
        }
        Ok(())
    }
    fn check_current_command_evidence(&self, intent: &Intent) -> Result<()> {
        let needs_evidence = intent.economic_cancel_filled.is_some()
            || (matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                && intent.decision_certificate.is_some());
        let maker = matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. });
        if (maker && !self.model_cuts_verified) || (needs_evidence && !self.control_cuts_verified) {
            return Err("command requires verified installation evidence".into());
        }
        Ok(())
    }
    fn check_maker_commitment(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        self.check_prepared_working_cut(intent)?;
        if now_ns < intent.created_ns
            || now_ns >= self.feedback_review_deadline_ns(intent.command.id)?
        {
            return Err("Maker attempt is outside its originating feedback review".into());
        }
        let certificate = intent
            .decision_certificate
            .as_ref()
            .ok_or("risk intent lacks its originating decision certificate")?;
        let model = self.model.as_ref().ok_or("risk intent lacks its model")?;
        self.check_model_contract(model)?;
        // A decision evaluated off the event thread is checked at its
        // evaluation time, no later than the intent and within the model's
        // market freshness of it (`apply_decision`).
        if !certificate.risk_increasing
            || certificate.model_sha256 != model.sha256()?
            || certificate.checked_ns > intent.created_ns
            || intent.created_ns - certificate.checked_ns > model.support.maximum_market_age_ns
            || certificate.expires_ns < intent.expires_ns
        {
            return Err(
                "risk intent decision belongs to another model/value or expired authorization"
                    .into(),
            );
        }
        if self.config.mandate.operating.is_none() {
            return Err("missing operating authorization".into());
        }
        if model.economic_valid_until(now_ns).is_none() {
            return Err("operating model has no current economic horizon".into());
        }
        // Revalidate the publication of the command's economic evidence.
        let control = self.current_publication(now_ns)?;
        if control.sha256()? != certificate.basis_sha256 {
            return Err("operating intent was decided under another control snapshot".into());
        }
        Ok(())
    }
    /// Fingerprint of the own order and command facts a decision was taken
    /// on: a change ends the hold on the decision before its review.
    /// Identity of the own orders, commands and venue sweep a decision acts
    /// on. Version 2 leaves out when conditional orders were last read: the
    /// light refresh renews that every few seconds without changing what
    /// exists, and its freshness is enforced by account health instead.
    pub fn execution_signature(&self) -> Result<String> {
        self.execution_signature_cache
            .get_or_init(|| {
                let sweep = &self.venue_sweep;
                self.execution_fingerprint(&(sweep.ordinary_ns, sweep.algo_ns, sweep.open_algo_orders))
                    .map(|fingerprint| format!("active-v2:{fingerprint}"))
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(Into::into)
    }

    /// The signature in the version a committed record was written with.
    pub(crate) fn execution_signature_like(&self, recorded: &str) -> Result<String> {
        if recorded.starts_with("active-v1:") {
            return self.execution_fingerprint(&self.venue_sweep)
                .map(|fingerprint| format!("active-v1:{fingerprint}"));
        }
        self.execution_signature()
    }

    fn execution_fingerprint(&self, sweep: &impl Serialize) -> Result<String> {
        let orders = SerializeIterator(self.active_orders().map(|(id, order)| (
            *id, order.generation, order.price, order.order.total, order.order.filled,
            order.order.pending,
        )));
        let commands = SerializeIterator(self.pending_commands().map(|(id, intent)| (id, intent.status)));
        crate::joint::controller::fingerprint(&(orders, commands, sweep))
    }

    /// The market and account facts a decision binds (`DecisionRecord::
    /// economic_observation`), as of this state.
    pub fn economic_observation(&self) -> Result<String> {
        let headroom = self.pending_command_headroom()?;
        self.economic_observation_with_headroom(headroom)
    }

    fn economic_observation_with_headroom(&self, pending_command_headroom: usize) -> Result<String> {
        if let Some((cached_headroom, result)) = self.economic_observation_cache.get()
            && *cached_headroom == pending_command_headroom
        {
            return result.clone().map_err(Into::into);
        }
        let result = crate::joint::controller::fingerprint(&(
            (self.book.epoch, self.book.sequence, self.book.receive_ns, &self.book.invalid),
            (&self.last_ticker, &self.last_public_trade, &self.last_reference_ticker),
            (&self.official_mark, &self.reference_price, &self.funding_forecast),
            (&self.health, self.position_confirmed, self.ledger.position, self.ledger.cash_product_atoms),
            pending_command_headroom,
        )).map_err(|error| error.to_string());
        let _ = self.economic_observation_cache.set((pending_command_headroom, result.clone()));
        result.map_err(Into::into)
    }

    fn normalized_valuation_facts(&self) -> Result<impl Serialize + '_> {
        let ticker = |value: &crate::facts::Ticker| {
            (value.bid, value.bid_quantity, value.ask, value.ask_quantity)
        };
        let account = self.health.as_ref().map(|health| {
            (health.mark_price, health.equity, health.free_margin,
                health.position_equity, health.reconciled_position)
        });
        Ok((
            (self.book.epoch, self.book.bids.digest(), self.book.asks.digest(),
                &self.book.coverage, &self.book.invalid),
            (self.last_ticker.as_ref().map(ticker), self.last_reference_ticker.as_ref().map(ticker),
                &self.last_public_trade),
            (self.official_mark.as_ref().map(|mark| (mark.price_atoms, mark.residual)),
                self.reference_price.as_ref().map(|mark| mark.price_atoms),
                self.funding_forecast.as_ref().map(|funding| {
                    (funding.next_funding_ms, funding.rate_atoms, funding.rate_scale)
                })),
            (self.position_confirmed, self.ledger.position, account,
                self.ledger.exact_trading_cash_ratio(self.config.contract.money_decimals)?),
        ))
    }

    fn prepared_working_cut(&self, command_id: u64) -> Result<String> {
        // Attempt changes this command's status and consumes a request
        // reservation. Its expiry and hard risk are checked separately.
        let orders = SerializeIterator(self.active_orders().map(|(id, order)| {
            (*id, order.generation, order.price, order.order.total, order.order.filled, order.order.pending)
        }));
        let other_commands = SerializeIterator(self.pending_commands()
            .filter(|(id, _)| *id != command_id)
            .map(|(id, intent)| (id, intent.status)));
        // What the command means and whether it may be sent: the book's
        // identity and validity, the model, the position, every own order
        // and every other command. The public market's content (book
        // levels, tickers, prints, marks, features) is not part of it: it
        // changes every few milliseconds, the command waits 70–150 ms for
        // its attempt to become durable, and bound to that content 9 of 11
        // commands were revoked before they left (Tokyo 01:51 UTC). A quote
        // priced a moment ago is re-priced by the next decision; the price
        // band, the risk gates and the review deadline are checked at the
        // send on their own.
        let market_inputs = self.market.as_ref().map(|market| (&market.model_sha256, &market.degraded));
        crate::joint::controller::fingerprint(&(
            (self.book.epoch, &self.book.invalid),
            (market_inputs, self.model_since_ns),
            (self.position_confirmed, self.ledger.position),
            orders, other_commands, &self.venue_sweep,
            // The execution belief of each order without its queue
            // position, which moves with every book change at its level.
            SerializeIterator(self.execution.orders.values().map(|order| {
                (order.order_id, order.generation, order.side, order.price_ticks, order.remaining_lots,
                    order.filled_lots, order.resting, order.command_pending, order.reduce_only)
            })),
        ))
    }

    fn check_prepared_working_cut(&self, intent: &Intent) -> Result<()> {
        if let Some(cut) = &intent.prepared_working_cut {
            if self.prepared_working_cut(intent.command.id)? != *cut {
                return Err("working orders or economic facts changed before send".into());
            }
        } else if intent.decision_certificate.is_some() {
            return Err("ordinary economic command lacks its prepared valuation cut".into());
        }
        Ok(())
    }

    /// Normalized economic facts used to establish LocalReview applicability.
    /// Logical time and feed sequence metadata are excluded from this identity.
    fn local_review_inputs(
        &self,
        execution_signature: &str,
        pending_command_headroom: usize,
    ) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            self.normalized_valuation_facts()?, &self.market,
            pending_command_headroom, execution_signature, &self.venue_sweep,
            SerializeIterator(self.execution.orders.values()),
        ))
    }

    pub fn working_transition_cut(&self) -> Result<String> {
        if let Some(cut) = self.working_transition_cut_cache.get() {
            return cut.clone();
        }
        let execution_signature = self.execution_signature()?;
        let economic_observation = self.economic_observation()?;
        self.working_transition_cut_from(&execution_signature, &economic_observation)
    }

    fn working_transition_cut_from(&self, execution_signature: &str, economic_observation: &str) -> Result<String> {
        self.working_transition_cut_cache.get_or_init(|| {
            crate::joint::controller::fingerprint(&(
                execution_signature, economic_observation, SerializeIterator(self.execution.orders.values()),
            ))
        }).clone()
    }

    fn only_wait_still_admissible(&self, record: &DecisionRecord, now_ns: u64) -> Result<bool> {
        let model = self.model.as_deref().ok_or("missing model for admissibility review")?;
        self.check_model_available()?;
        if record.decision.model_sha256 != model.sha256()? {
            return Ok(false);
        }
        self.check_model_contract_identity(model)?;
        let market = self.market.as_ref().ok_or("missing market for admissibility review")?;
        let control = self.economic_control(now_ns)?;
        let account = self.control_account_cut(now_ns)?;
        let inputs = self.control_inputs_for_model(model, market, now_ns, &account)?;
        let lattice = control.inventory_values.lots();
        Ok(now_ns < record.review_ns && record.review_ns < inputs.funding_review_limit_ns
            && record.decision.basis_sha256 == control.sha256()?
            && inputs.reachable_inventory_lots.iter().all(|lots| lattice.binary_search(lots).is_ok())
            && inputs.only_wait_is_admissible()?)
    }

    pub fn decision_review_at(&self, now_ns: u64) -> Result<u64> {
        let Some(last) = &self.last_decision else {
            return Ok(now_ns);
        };
        if last.decision.now_ns == now_ns {
            return now_ns.checked_add(1).ok_or_else(|| "decision review clock exhausted".into());
        }
        if now_ns >= last.review_ns
            || last.execution_signature != self.execution_signature_like(&last.execution_signature)?
        {
            return Ok(now_ns);
        }
        if last.only_wait_admissible == Some(true) {
            let holds = matches!(last.decision.choice, Choice::Baseline) && last.plan.commands.is_empty()
                && last.certificate.is_none() && self.only_wait_still_admissible(last, now_ns).unwrap_or(false);
            return Ok(if holds { last.review_ns } else { now_ns });
        }
        if !self.decision_basis_sha256(now_ns)
            .is_ok_and(|basis| basis == last.decision.basis_sha256)
            || last.economic_observation.as_ref() != Some(&self.economic_observation()?)
        {
            return Ok(now_ns);
        }
        Ok(last.review_ns)
    }

    /// Exclusive deadline for a live write: the committed review, absolute T
    /// and command expiry, also used to recover historical attempts.
    pub fn feedback_review_deadline_ns(&self, id: u64) -> Result<u64> {
        let intent = self.commands.get(&id).ok_or("missing feedback intent")?;
        let certificate = intent.decision_certificate.as_ref().ok_or("missing Maker certificate")?;
        // apply_decision checks the chosen plan and binds the certificate and
        // its review deadline to this intent in the same durable transition.
        if intent.command.id != id
            || !matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
            || certificate.checked_ns > intent.created_ns
            || !certificate.risk_increasing
        {
            return Err("invalid originating Maker intent".into());
        }
        Ok(intent.expires_ns.min(self.risk_send_deadline_ns()?).min(certificate.expires_ns))
    }
    pub fn safety_sendable(&self, command_id: u64, now: u64) -> bool {
        let Some(intent) = self.commands.get(&command_id) else {
            return false;
        };
        if intent.status != CommandStatus::Prepared
            || now >= intent.expires_ns
            || intent.rule_version != self.config.contract.identity.rules_version
            || self.check_current_command_evidence(intent).is_err()
        {
            return false;
        }
        match &intent.command.action {
            Action::Cancel { .. } => self.check_cancel_intent(intent, now).is_ok(),
            Action::Reduce { side, lots, .. } => lots
                .checked_mul(self.config.contract.units().lot)
                .is_some_and(|quantity| self.check_reduce(command_id, *side, quantity).is_ok()),
            _ => false,
        }
    }
    /// Exclusive send deadline for new risk under the fixed absolute T.
    /// Protection requests retain their own authorization and deadlines.
    pub fn risk_send_deadline_ns(&self) -> Result<u64> {
        let model = self.model.as_ref().ok_or("no installed model for new risk")?;
        Ok(model.expires_ns.min(self.config.mandate.expires_ns.ok_or("missing new-risk authorization end")?))
    }
    fn session_expired(&self, now: u64) -> Result<bool> {
        Ok(self.config.mandate.expires_ns.is_some_and(|end| now >= end))
    }
    fn terminal_report_unsettled(&self, id: u64, report: &TerminalReport) -> bool {
        self.orders.get(&id).is_none_or(|managed| {
            report.order.id != id
                || managed.generation != report.order.generation
                || !managed.order.terminal
                || managed.order.pending != Pending::None
                || managed.order.total != report.total
                || managed.order.filled != report.filled
        })
    }

    fn unsettled_terminal_ids(&self) -> &imbl::OrdSet<u64> {
        self.unsettled_terminal_ids.get_or_init(|| {
            self.terminal_reports
                .iter()
                .filter_map(|(&id, report)| {
                    self.terminal_report_unsettled(id, report).then_some(id)
                })
                .collect()
        })
    }

    /// The support of the lots by which the inventory at the cut differs
    /// from the booked position (#407 K7, final design §6: an unknown order
    /// obligation is not zero), [lower, upper]: every unsettled terminal
    /// report's executions the ledger has not booked yet (a cumulative venue
    /// claim, exactly its difference), plus up to every remaining lot of a
    /// protective reduce-only order or Reduce command, which may have
    /// filled. Unknown when an unsettled report names no order of the Core,
    /// whose side and booked part are then unknown.
    pub(crate) fn unallocated_inventory_lots(&self) -> Result<[i64; 2]> {
        let lot = self.config.contract.units().lot;
        let lots = |atoms: i64| -> Result<i64> {
            (atoms % lot == 0).then_some(atoms / lot).ok_or_else(|| "unallocated quantity is not a lot multiple".into())
        };
        let mut support = [0_i64; 2];
        let mut widen = |side: i64, low: i64, high: i64| {
            let (a, b) = (side * low, side * high);
            support[0] += a.min(b);
            support[1] += a.max(b);
        };
        for (id, report) in self.unsettled_terminal_reports() {
            let managed = self.orders.get(&id).filter(|managed| managed.generation == report.order.generation)
                .ok_or("Unknown: an unsettled terminal report names no order generation of the Core")?;
            let unbooked = lots(report.filled.checked_sub(managed.order.filled).filter(|atoms| *atoms >= 0)
                .ok_or("Unknown: an unsettled terminal report is behind the booked fills")?)?;
            widen(managed.order.side, unbooked, unbooked);
        }
        let mut reduce_orders = std::collections::BTreeSet::new();
        for (&id, managed) in self.active_orders().filter(|(_, managed)| managed.reduce_only) {
            reduce_orders.insert(id);
            widen(managed.order.side, 0, lots(managed.order.remaining_bound())?);
        }
        for (id, intent) in self.pending_commands() {
            if let Action::Reduce { side, lots: requested, .. } = intent.command.action
                && !reduce_orders.contains(&id)
            {
                widen(i64::from(side), 0, requested);
            }
        }
        Ok(support)
    }

    pub(crate) fn has_unsettled_terminal_reports(&self) -> bool {
        !self.unsettled_terminal_ids().is_empty()
    }

    pub fn unsettled_terminal_reports(&self) -> impl Iterator<Item = (u64, &TerminalReport)> + '_ {
        self.unsettled_terminal_ids().iter().map(|&id| (id, &self.terminal_reports[&id]))
    }

    /// Native cumulative terminals whose identity and quantity are complete
    /// in this record, including native timestamps added to archived reports.
    pub fn settled_native_terminals(&self) -> &[SettledNativeTerminal] {
        &self.settled_native_terminals
    }

    /// Whether a reconciled flat account has settled its orders, commands and fees.
    pub fn confirmed_flat_disposal(&self, now: u64) -> bool {
        self.position_confirmed && self.session_settled()
            && self.ledger.missing_fees() == 0
            && self.reconciled(now).is_ok_and(|health| now < health.private_valid_until_ns)
    }

    pub fn session_settled(&self) -> bool {
        self.ledger.position == 0 && self.execution_settled()
    }

    /// No resting order, unsettled terminal report or pending command.
    pub fn execution_settled(&self) -> bool {
        self.active_order_ids().is_empty()
            && !self.has_unsettled_terminal_reports()
            && self.pending_command_index().ids.is_empty()
    }

    /// Capital-neutral trading wealth of the ledger at `at_ns`: the exact
    /// trading cash, and the position valued at an Official Mark received no
    /// later than `at_ns` and no older than the price-band gate allows. A
    /// flat ledger needs no Mark. None without a confirmed position, with a
    /// fee still unknown, or without a qualified Mark for an open position.
    pub fn marked_trading_wealth(&self, at_ns: u64) -> Option<MarkedWealth> {
        if !self.position_confirmed || self.ledger.missing_fees() != 0 {
            return None;
        }
        let (trading_cash_18, factor) = self.ledger
            .exact_trading_cash_ratio(self.config.contract.money_decimals).ok()?;
        let position = self.ledger.position;
        let mark = if position == 0 {
            None
        } else {
            let mark = self.official_mark.as_ref()?;
            let maximum_age_ns = self.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
            if at_ns.checked_sub(mark.receive_ns)? > maximum_age_ns {
                return None;
            }
            Some(OperatingMark { price_atoms: mark.price_atoms, receive_ns: mark.receive_ns })
        };
        let marked_position_18 = match &mark {
            None => 0,
            Some(mark) => self.ledger.marked_position(mark.price_atoms).ok()?.checked_mul(factor)?,
        };
        Some(MarkedWealth { position, mark, trading_cash_18, marked_position_18 })
    }
    fn capture_operating_boundary(
        &mut self,
        snapshot: &crate::recovery::Snapshot,
        report: &crate::recovery::Report,
    ) {
        let mandate = &self.config.mandate;
        let Some(end) = mandate.expires_ns else { return };
        let opening = self.operating_opening.is_none();
        if (opening && (mandate.operating_start_not_before_ns
            .is_none_or(|start| snapshot.started_ns < start) || snapshot.completed_ns >= end))
            || (!opening && (snapshot.started_ns < end || self.operating_ledger.closing.is_some()))
            || self.adapter_binding.is_none()
            || !snapshot.complete_orders
            || !snapshot.complete_fills
            || !snapshot.complete_cash
            || !report.issues.is_empty()
            || snapshot.position != self.ledger.position
            // The closing cut waits for the disposal: before the disposal
            // cutoff the period closes flat, so every exit fill, fee and
            // Funding falls inside it. Only inventory still held at the
            // cutoff is closed at the Official Mark (#408). The opening
            // may carry a position.
            || (!opening && snapshot.position != 0
                && mandate.disposal_cutoff_ns.is_none_or(|cutoff| snapshot.started_ns < cutoff))
            || snapshot.orders.iter().any(|order| !order.terminal)
            || !self.execution_settled()
            || self.venue_sweep.open_algo_orders != Some(0)
            || self
                .venue_sweep
                .algo_checked_ns
                .is_none_or(|time| time < snapshot.started_ns || time > snapshot.completed_ns)
        {
            return;
        }
        // A cut with a position is valued at the Official Mark (§17
        // 信息与账务); a flat cut is the case without a position value.
        let Some(wealth) = self.marked_trading_wealth(snapshot.completed_ns) else { return };
        let Some(cut_wealth) = wealth.trading_wealth_18() else { return };
        let Ok((ledger_cash_18, factor)) = self.ledger.exact_cash_ratio(snapshot.money_decimals) else { return };
        let (Some(venue_cash_18), Some(cash_tolerance_18)) = (
            snapshot.equivalent_cash.checked_mul(factor),
            crate::recovery::equivalent_cash_allowance_18(self, factor, snapshot.equivalent_cash_tolerance),
        ) else { return };
        let boundary = Some(OperatingOpening {
            reconciliation_sha256: report.snapshot_hash.clone(),
            completed_ns: snapshot.completed_ns,
            trading_cash_18: wealth.trading_cash_18,
            position: wealth.position,
            mark: wealth.mark,
            marked_position_18: wealth.marked_position_18,
            venue: VenueReconciliation { ledger_cash_18, venue_cash_18, cash_tolerance_18, equity: None },
            wal_anchor: None,
        });
        if opening {
            self.operating_ledger.start_observed_drawdown(cut_wealth);
            self.operating_opening = boundary;
        } else {
            self.operating_ledger.closing = boundary;
        }
    }

    /// The venue equity of an operating cut, from the account health
    /// granted on the cut's own account read: the same completion time and
    /// the reconciliation report it was cut at.
    fn record_operating_venue_equity(&mut self, health: &AccountHealth) {
        let Some(report) = self.recovery.as_ref() else { return };
        let Ok(scale) = crate::RESIDUAL_DECIMALS.checked_sub(self.config.contract.money_decimals)
            .ok_or(()) else { return };
        let factor = 10i128.pow(u32::from(scale));
        for boundary in [&mut self.operating_opening, &mut self.operating_ledger.closing].into_iter().flatten() {
            if boundary.venue.equity.is_some() || boundary.completed_ns != health.observed_ns
                || boundary.reconciliation_sha256 != report.snapshot_hash
                || health.reconciled_position != boundary.position
            {
                continue;
            }
            let venue = &boundary.venue;
            let margin_balance_18 = health.equity.checked_mul(factor);
            let position_value_residual_18 = margin_balance_18
                .and_then(|equity| equity.checked_sub(venue.venue_cash_18))
                .and_then(|value| value.checked_sub(boundary.marked_position_18));
            let equity_residual_18 = margin_balance_18
                .and_then(|equity| equity.checked_sub(venue.ledger_cash_18))
                .and_then(|value| value.checked_sub(boundary.marked_position_18));
            if let (Some(margin_balance_18), Some(position_value_residual_18), Some(equity_residual_18)) =
                (margin_balance_18, position_value_residual_18, equity_residual_18)
            {
                boundary.venue.equity = Some(VenueEquity {
                    observed_ns: health.observed_ns,
                    margin_balance_18,
                    venue_mark_price: health.mark_price,
                    position_value_residual_18,
                    equity_residual_18,
                });
            }
        }
    }
    fn bind_operating_boundary(&mut self, sequence: u64, frame_hash: [u8; 32]) {
        for boundary in [&mut self.operating_opening, &mut self.operating_ledger.closing]
            .into_iter().flatten().filter(|boundary| boundary.wal_anchor.is_none())
        {
            boundary.wal_anchor = Some(OperatingWalAnchor {
                sequence,
                chain_sha256: crate::journal::hex(&frame_hash),
            });
        }
    }
    fn record_operating_bookings(&mut self, sequence: u64, before: &State, event: &Event) {
        let mut projection = std::mem::take(&mut self.operating_ledger);
        projection.record(sequence, before, event, self);
        self.operating_ledger = projection;
    }
    /// Require settled facts before removing the model used by protection.
    pub fn check_model_retirement(&self, now_ns: u64) -> Result<()> {
        // Inventory may be carried across epochs: the ledger and the
        // independent protection do not depend on the model, and the next
        // epoch's publication values the position again (section 9). Requiring
        // flat inventory left a Trader restarted with a position unable to
        // retire the epoch its restart gap ended, so no model could ever be
        // installed to manage that position. Resting orders and unresolved
        // commands belong to the epoch that chose them and must settle first.
        if !self.active_order_ids().is_empty()
            || self.has_unsettled_terminal_reports()
            || !self.pending_command_index().ids.is_empty()
        {
            return Err("model epoch retirement requires settled execution".into());
        }
        if !self.position_confirmed
                || self
                    .recovery
                    .as_ref()
                    .is_none_or(|report| !report.issues.is_empty())
                || self.reconciled(now_ns).is_err()
        {
            return Err(
                "model epoch retirement requires authoritative account reconciliation".into(),
            );
        }
        Ok(())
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
        if self
            .pending_commands()
            .any(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
        {
            return Err("reduce_in_flight");
        }
        let position = self.ledger.position;
        let side = -position.signum();
        let mut available = position.checked_abs().ok_or("position_overflow")?;
        if self.has_unsettled_terminal_reports() {
            return Err("terminal_execution_unreconciled");
        }
        let obligations = self.execution_obligations().map_err(|_| "execution_obligations_unknown")?;
        for order in obligations.values() {
            if order.side != side {
                return Err("own_order_on_opposite_side");
            }
            let reserved = i64::try_from(order.size).map_err(|_| "execution_quantity_overflow")?;
            available = available.saturating_sub(reserved);
        }
        self.reduce_for_available(now, side as i8, available)
    }

    fn reduce_for_available(&self, now: u64, side: i8, available: i64)
        -> std::result::Result<(Action, i64), &'static str>
    {
        let contract = &self.config.contract;
        let caps = &contract.capabilities;
        let lot = contract.units().lot;
        let whole = |quantity: i64| quantity / lot * lot;
        if whole(available) <= 0 {
            return Err("below_one_lot_or_covered_by_own_orders");
        }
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
        self.resting_cancels_for(first_command_id, |_| true)
    }

    fn resting_cancels_for(
        &self,
        first_command_id: u64,
        include: impl Fn(&ManagedOrder) -> bool,
    ) -> Result<Vec<Command>> {
        let mut commands = Vec::new();
        if !self.config.contract.capabilities.cancel {
            return Ok(commands);
        }
        let mut id = first_command_id;
        for (order_id, managed) in self.active_orders() {
            if managed.order.pending != Pending::None || !include(managed) {
                continue;
            }
            commands.push(Command {
                id,
                after_ack: Vec::new(),
                action: Action::Cancel {
                    key: OrderKey {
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
        self.protective_exit_plan(now_ns, first_command_id)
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
        }
        let quote_only = reasons.is_empty();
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
        let mut commands = self.resting_cancels_for(first_command_id, |order| {
            !quote_only || !order.reduce_only
        })?;
        let id = first_command_id
            .checked_add(commands.len() as u64)
            .ok_or("emergency identity overflow")?;
        let position = self.ledger.position;
        let mut exit = SafeExit {
            tier,
            reasons,
            residual_position: position,
            residual_reason: None,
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
    fn order_indexes(&self) -> &OrderIndexes {
        self.order_indexes.get_or_init(|| {
            let mut indexes = OrderIndexes::default();
            for (&id, order) in &self.orders {
                indexes.update(id, Some(order));
            }
            indexes
        })
    }

    fn active_order_ids(&self) -> &imbl::OrdSet<u64> {
        &self.order_indexes().active
    }

    fn refresh_order_indexes(&mut self, id: u64) {
        self.refresh_order_membership(id);
        self.refresh_own_displayed(id);
    }

    fn refresh_order_membership(&mut self, id: u64) {
        if let Some(indexes) = self.order_indexes.get_mut() {
            indexes.update(id, self.orders.get(&id));
        }
        if self.unsettled_terminal_ids.get().is_some() {
            let unsettled = self
                .terminal_reports
                .get(&id)
                .is_some_and(|report| self.terminal_report_unsettled(id, report));
            if let Some(ids) = self.unsettled_terminal_ids.get_mut() {
                if unsettled {
                    ids.insert(id);
                } else {
                    ids.remove(&id);
                }
            }
        }
    }

    fn refresh_own_displayed(&mut self, id: u64) {
        if let Some(cached) = self.own_displayed.take() {
            if let Ok(mut index) = cached {
                let next = self.own_displayed_contribution(id);
                let updated = next.and_then(|next| index.replace(id, next)).map(|_| index);
                self.own_displayed = OnceLock::from(updated);
            }
        }
    }

    /// Managed orders that may still execute, in ascending order ID.
    pub fn active_orders(&self) -> impl ExactSizeIterator<Item = (&u64, &ManagedOrder)> + Clone + '_ {
        self.active_order_ids()
            .iter()
            .map(|id| (id, &self.orders[id]))
    }

    /// Orders requiring a venue lookup when omitted from a recovery window.
    pub fn recovery_order_ids(&self) -> impl Iterator<Item = u64> + '_ {
        let indexes = self.order_indexes();
        indexes.active.iter().chain(indexes.terminal_pending.iter()).copied()
    }

    fn pending_command_index(&self) -> &PendingCommandIndex {
        self.pending_command_index.get_or_init(|| {
            let mut index = PendingCommandIndex::default();
            for (&id, intent) in &self.commands {
                let order_id = Self::command_order_id(&intent.command);
                index.note_command(&intent.command);
                if matches!(
                    intent.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                ) {
                    index.insert(id, order_id);
                }
            }
            index
        })
    }

    fn remove_pending_command(&mut self, id: u64) {
        if let Some(intent) = self.commands.get_mut(&id)
            && intent.has_retired_send_state()
        {
            intent.release_send_state();
        }
        if let Some(index) = self.pending_command_index.get_mut() {
            index.remove(id, Self::command_order_id(&self.commands[&id].command));
        }
    }

    /// A Post or Amend that is prepared or attempted but not yet answered.
    pub fn maker_write_in_flight(&self) -> bool {
        self.pending_commands().any(|(_, intent)| {
            matches!(intent.status, CommandStatus::Prepared | CommandStatus::Attempted)
                && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
        })
    }
    /// Unresolved commands in ascending command ID order.
    pub fn pending_commands(&self) -> impl Iterator<Item = (u64, &Intent)> + Clone + '_ {
        self.pending_command_index()
            .ids
            .iter()
            .map(|&id| (id, &self.commands[&id]))
    }

    /// Post and amendment intents for this order, including resolved attempts.
    pub fn order_generation_commands(&self, order_id: u64) -> impl Iterator<Item = &Intent> + '_ {
        self.pending_command_index()
            .generation_commands
            .get(&order_id)
            .into_iter()
            .flatten()
            .map(|id| &self.commands[id])
    }

    pub(crate) fn pending_commands_for_order(
        &self,
        order_id: u64,
    ) -> impl Iterator<Item = (u64, &Intent)> + '_ {
        self.pending_command_index()
            .by_order
            .get(&order_id)
            .into_iter()
            .flatten()
            .map(|&id| (id, &self.commands[&id]))
    }

    /// Unresolved send attempts for this managed order, ordered by command ID.
    pub fn attempted_commands_for_order(&self, order_id: u64) -> impl Iterator<Item = u64> + '_ {
        self.pending_commands_for_order(order_id)
            .filter(|(_, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                )
            })
            .map(|(id, _)| id)
    }

    /// Active and unknown send attempts in ascending command ID order.
    pub fn outstanding_attempts(&self) -> impl Iterator<Item = (u64, &Intent)> + '_ {
        self.pending_commands().filter(|(_, intent)| {
            matches!(
                intent.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            )
        })
    }

    /// Attempts whose acknowledgement deadline elapsed, in command order.
    pub fn expired_attempts(&self, now_ns: u64) -> Vec<u64> {
        self.outstanding_attempts()
            .filter(|(_, intent)| {
                intent.status == CommandStatus::Attempted && now_ns >= intent.expires_ns
            })
            .map(|(id, _)| id)
            .collect()
    }

    fn command_order_id(command: &Command) -> u64 {
        match &command.action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => key.id,
            Action::Reduce { .. } => command.id,
        }
    }

    pub const MAX_CALIBRATION_INDEX_BYTES: u32 = 4 * 1024 * 1024;

    pub fn calibration_index_budget_bytes(&self) -> u32 {
        self.calibration_index_budget.unwrap_or(0)
    }

    /// The single entry of a committed record (live commit and journal
    /// replay alike, so a restart rebuilds the same state): the event's own
    /// transitions, with every fact and nested event it carries, then the
    /// state derived from the committed facts, once (final design §4 K0,
    /// §16.3: each real event updates the state once).
    fn apply_committed(&mut self, event: &Event) -> Result<()> {
        self.settled_native_terminals.clear();
        if let Event::CalibrationIndexBudget { bytes_per_index } = event {
            if *bytes_per_index > Self::MAX_CALIBRATION_INDEX_BYTES {
                return Err("calibration index budget exceeds its allocation limit".into());
            }
            // This record advances the replay cut without changing any
            // market, execution or account input to a decision.
            self.sequence = self.sequence.checked_add(1).ok_or("core state sequence overflow")?;
            self.service_stop = None;
            self.calibration_index_budget = (*bytes_per_index > 0).then_some(*bytes_per_index);
            return Ok(());
        }
        // A public frame that this record applies (not a duplicate or a
        // repetition): its source sequence advances.
        let public_frame = match event {
            Event::EvidenceApplied { frame, applied_ns, public_transport: true } => Some((
                frame, *applied_ns, self.source_sequences.get(&frame.source).map(|(sequence, _)| *sequence),
            )),
            _ => None,
        };
        self.apply_inner(event)?;
        self.derive_committed()?;
        // Replaces the per-frame HealthSystem record: a pure function of this
        // event and the committed state after its derivation (it reads the
        // covariates' coverage), so replay derives it.
        if let Some((frame, applied_ns, before)) = public_frame
            && self.source_sequences.get(&frame.source).map(|(sequence, _)| *sequence) != before
            && let Some(health) = crate::health::after_public_frame(self, frame.receive_ns, applied_ns)
        {
            self.system_health = Some(health);
        }
        Ok(())
    }
    /// One event's transitions, with the frames of its ledger rows. Nested
    /// events of the same record enter here or at `apply_scoped`; neither
    /// derives state (`derive_committed`).
    fn apply_inner(&mut self, event: &Event) -> Result<()> {
        let (cash_rows, trade_rows) = match event {
            Event::Cash { .. } => (1, 0),
            Event::Fill { .. } => (0, 1),
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) =>
                frame.facts.iter().fold((0, 0), |(cash, trades), fact| match fact {
                    crate::input::Fact::Cash { .. } => (cash + 1, trades),
                    crate::input::Fact::Fill { .. } => (cash, trades + 1),
                    _ => (cash, trades),
                }),
            _ => (0, 0),
        };
        if cash_rows != 0 { self.ledger.prepare_cash_frame(cash_rows)?; }
        if trade_rows != 0 { self.ledger.prepare_trade_frame(trade_rows)?; }
        self.apply_scoped(event, false)?;
        if let Event::InstallModel { model, cuts_verified: true, .. }
            | Event::SwitchModel { model, cuts_verified: true, .. } = event
        {
            let installed = MarketCutReceipt::from_model(model);
            if self.market_cut_receipt.as_ref() != Some(&installed) {
                self.previous_market_cut_receipt = self.market_cut_receipt.replace(installed);
            }
        }
        Ok(())
    }
    /// The state derived from the committed facts after a whole record: the
    /// latched margin first crossing and liquidation loss (final design
    /// §4.3, §6.5), the execution belief over the authoritative order and
    /// command facts (§6) and the market covariates (§5). Each follows its
    /// own inputs and is recomputed only when they changed.
    fn derive_committed(&mut self) -> Result<()> {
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
                let wealth =
                    self.loss_wealth(self.ledger.trading_wealth(price, contract.money_decimals)?)?;
                let loss = self
                    .config
                    .mandate
                    .loss_reference_equity_product_atoms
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
        // Event validation can read the cut before applying its mutations.
        self.invalidate_decision_inputs();
        // The execution belief follows the authoritative order and command
        // facts within the same transaction (final design §5).
        if self.model.is_some() {
            self.refresh_execution()?;
        } else {
            self.execution_inputs = None;
        }
        self.refresh_market()
    }
    fn invalidate_decision_inputs(&mut self) {
        self.execution_signature_cache.take();
        self.economic_observation_cache.take();
        self.working_transition_cut_cache.take();
    }

    /// The facts of one evidence frame already validated for this
    /// instrument and not yet seen (`public_seen`): one entry for
    /// `EvidenceFrame` and `EvidenceApplied`, so each frame is validated once.
    fn apply_frame(&mut self, frame: &crate::input::Frame, joint_frame: bool) -> Result<()> {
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
        // Payload and source watermark belong to the same atomic frame.
        // The connector may append the watermark after its trade/depth.
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(o) = fact {
                let cursor = self.public_sources.entry(frame.source.clone()).or_default();
                let previous_id = cursor.native_sequence;
                cursor.observe(o, frame.receive_ns)?;
                // A missing mark has unknown price and size. No active entry
                // bridge may cross it, even after backfill or a source rebase.
                if o.stream == crate::input::PublicStream::AggregateTrade && !o.historical {
                    let valid = o.native_sequence.is_some() && !cursor.identified_gap()
                        && cursor.missing_native_sequences.is_empty() && cursor.reconstruction_until.is_none();
                    let follows = valid && previous_id.and_then(|id| id.checked_add(1)) == o.native_sequence
                        && self.execution.continuous_prints.zip(o.transaction_ms)
                            .is_some_and(|((_, last), now)| last <= now);
                    if !follows {
                        self.execution.invalidate_public_queues();
                        self.execution_inputs = None;
                    }
                    self.execution.continuous_prints = o.transaction_ms.filter(|_| valid).map(|now| {
                        let first = self.execution.continuous_prints.filter(|_| follows).map_or(now, |span| span.0);
                        (first, now)
                    });
                }
                match o.stream {
                    crate::input::PublicStream::DepthDelta => self.execution.depth_ms = o.transaction_ms,
                    crate::input::PublicStream::DepthSnapshot => {
                        self.execution.depth_ms = o.transaction_ms;
                        self.execution.depth_rebased = true;
                    }
                    crate::input::PublicStream::AggregateTrade if !o.historical => self.execution.print_ms = o.transaction_ms,
                    _ => {}
                }
            }
        }
        for fact in &frame.facts {
            use crate::input::Fact;
            let event = match fact {
                Fact::PublicObservation(_) => continue,
                Fact::FundingPosition { transaction_ms, .. } => {
                    if frame.source != "private/ACCOUNT_UPDATE" || *transaction_ms == 0 {
                        return Err("invalid private Funding position evidence".into());
                    }
                    continue;
                }
                Fact::AuthorityObservation(value) => {
                    Event::AuthorityObservation(value.clone())
                }
                Fact::FundingForecast(value) => Event::FundingForecast(value.clone()),
                Fact::FundingHistory(value) => {
                    if frame.source != "recovery/history"
                        || frame.facts.len() != 1
                        || value.requested_end_ms != frame.sequence
                        || value.since_ms > value.requested_end_ms
                        || [&value.regular, &value.special].into_iter().flatten().any(|range| {
                            range.settlements == 0 || range.minimum_rate_atoms > range.maximum_rate_atoms
                        })
                        || value.latest_regular.is_some_and(|settlement| {
                            settlement.mark_price_18.is_some_and(|price| price <= 0)
                                || !(value.since_ms..=value.requested_end_ms).contains(&settlement.settlement_ms)
                                || value.regular.as_ref().is_none_or(|range| {
                                    !(range.minimum_rate_atoms..=range.maximum_rate_atoms).contains(&settlement.rate_atoms)
                                })
                        })
                    {
                        return Err("invalid funding history recovery evidence".into());
                    }
                    self.funding_history = Some(value.clone());
                    continue;
                }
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
                Fact::ReferenceTicker(ticker) => Event::ReferenceTicker(ticker.clone()),
                Fact::BookSnapshot(s) => Event::BookSnapshot(s.clone()),
                Fact::BookDelta(d) => Event::BookDelta(d.clone()),
                Fact::BookInvalid(reason) => Event::BookInvalid {
                    reason: reason.clone(),
                },
                Fact::Fill { order_id, generation, trade } => Event::Fill {
                    order_id: *order_id,
                    generation: *generation,
                    trade: trade.clone(),
                },
                Fact::Receipt(r) => Event::Receipt(r.clone()),
                Fact::OrderTerminal {
                    order,
                    total,
                    filled,
                    status,
                    receipt,
                    transaction_ms,
                } => {
                    let native_zero_fill_ms = transaction_ms.filter(|_| {
                        frame.source == "private/ORDER_TRADE_UPDATE" && *filled == 0
                            && matches!(status.as_str(), "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")
                    });
                    let native_positive_fill_ms = transaction_ms.filter(|_| {
                        frame.source == "private/ORDER_TRADE_UPDATE" && *filled > 0
                    });
                    if let Err(reason) = self.record_terminal_report(
                        TerminalReport {
                            order: order.clone(),
                            total: *total,
                            filled: *filled,
                            status: status.clone(),
                            receipt: receipt.clone(),
                            evidence: frame.evidence_hash.clone(),
                            native_zero_fill_ms,
                            native_positive_fill_ms,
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
                    ..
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
        if self.market.is_some()
            && self.model_unavailable.is_none()
            && self.has_model_input_gap()
        {
            self.apply_inner(&Event::ModelUnavailable {
                reason:
                    "identified public history gap; the market memory is re-formed on recovery"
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
        Ok(())
    }
    fn apply_scoped(&mut self, event: &Event, joint_frame: bool) -> Result<()> {
        self.invalidate_decision_inputs();
        if !matches!(event, Event::Restart | Event::AuthorizeHandback { .. }) {
            self.service_stop = None;
        }
        match event {
            Event::Initialize { .. } => return Err("duplicate core initialization".into()),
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
                let abandoned_prepared = self.commands.values()
                    .filter(|intent| intent.status == CommandStatus::Abandoned && intent.attempted_ns.is_none())
                    .filter_map(|intent| intent.request_serial.map(|_| format!("core/{}", intent.command.id)))
                    .collect::<Vec<_>>();
                self.requests.budget.abandon_prepared_commands(&abandoned_prepared)?;
                self.requests.budget.retire_expired_requests(*time)?;
                let reservations = &self.requests.budget.reservations;
                self.services = self.services.iter()
                    .filter(|(id, _)| reservations.contains_key(&format!("service/{id}")))
                    .map(|(id, record)| (*id, record.clone()))
                    .collect();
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
                // A service record lives exactly as long as its
                // `service/{id}` reservation (`RetireRequests`), so the
                // request budget's reservation bound is its bound; the
                // order-command bound would refuse clock checks and
                // reconnects during a busy start-up minute.
                let maximum = self.requests.budget.maximum_reservations;
                crate::service::begin(
                    &mut self.services,
                    &mut self.requests,
                    attempt,
                    generation,
                    maximum,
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
                if contract.identity.rules_version <= old.identity.rules_version
                    || !old.same_accounting_basis(contract)?
                {
                    return Err(
                        "rule change alters accounting identity or does not advance version".into(),
                    );
                }
                let ids: Vec<_> = self
                    .pending_commands()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in ids {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("missing stale intent")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let target = Self::command_order_id(&intent.command);
                        let order = self.orders.get_mut(&target).ok_or("missing stale order")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                        self.refresh_order_indexes(target);
                    }
                    self.commands
                        .get_mut(&id)
                        .ok_or("missing stale command")?
                        .status = CommandStatus::Abandoned;
                    self.remove_pending_command(id);
                }
                if self.config.contract.units().tick != contract.units().tick {
                    self.own_displayed.take();
                }
                Arc::make_mut(&mut self.config).contract = (**contract).clone();
                self.contract_identity = OnceLock::new();
                self.health = None;
                self.safety.health = None;
                self.model = None;
                self.model_cuts_verified = false;
                self.market = None;
                self.control = None;
                self.control_cuts_verified = false;
                self.last_decision = None;
                self.model_since_ns = None;
                self.model_unavailable = None;
                self.replacement_market = None;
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
                if report.issues.is_empty() && self.handback_sequence.take().is_some() {
                    for reason in [WATCHDOG_TAKEOVER_HALT, SHUTDOWN_HALT, "driver_failure"] {
                        self.halted.remove(reason);
                        self.reduce_halts.remove(reason);
                    }
                    if self.halted.is_empty() { self.safety.emergency_reason = None; }
                }
                self.capture_operating_boundary(snapshot, &report);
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
                    || reason == WATCHDOG_TAKEOVER_HALT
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
                    || self.commands.get(command_id).is_none_or(|intent| {
                        intent.request_serial.is_none()
                            || !matches!(
                                intent.status,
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
                        )
                    })
                {
                    return Err("order query evidence lacks an actual attempted command".into());
                }
                self.clock(self.clock_ns.max(*receive_ns))?;
            }
            Event::ModelFault { reason } => {
                self.model_fault = Some(reason.clone());
                self.last_decision = None;
                self.halted.insert("model_observation_unsupported".into());
                self.safety.health = None;
            }
            Event::MarketRecovered { now_ns } => {
                self.clock(*now_ns)?;
                let model = self.model.clone().ok_or("market recovery without a model")?;
                if self.model_unavailable.is_none() {
                    return Err("market recovery without an outage".into());
                }
                let market = MarketState::new(&model, model.sha256()?, *now_ns)?;
                self.clear_hawkes_decayed_cache();
                self.market = Some(Arc::new(market));
                self.model_since_ns = Some(*now_ns);
                self.model_unavailable = None;
            }
            Event::ModelUnavailable { reason, now_ns } => {
                self.clock(*now_ns)?;
                if self.model.is_none() || self.market.is_none() {
                    return Err("model outage without an installed model".into());
                }
                if let Some(market) = &mut self.market {
                    Arc::make_mut(market).degrade(reason.clone());
                }
                let unsent: Vec<_> = self
                    .pending_commands()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && matches!(
                                i.command.action,
                                Action::Post { .. } | Action::Amend { .. }
                            )
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in unsent {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("missing unsent intent")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let target = Self::command_order_id(&intent.command);
                        let order = self.orders.get_mut(&target).ok_or("missing unsent order")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                        self.refresh_order_indexes(target);
                    }
                    let item = self.commands.get_mut(&id).ok_or("missing unsent command")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason.clone());
                    self.remove_pending_command(id);
                }
                self.activate_ready(*now_ns)?;
                self.last_decision = None;
                self.protective_cancel_ttl_ns = Some(self.feedback_cancel_ttl_ns);
                self.model_outages = self
                    .model_outages
                    .checked_add(1)
                    .ok_or("model outage counter overflow")?;
                self.model_unavailable = Some(reason.clone());
            }
            Event::EvidenceApplied { frame, applied_ns, .. } => {
                if self.public_duplicate(frame)? {
                    return Ok(());
                }
                if *applied_ns < self.clock_ns || frame.receive_ns > *applied_ns {
                    return Err("invalid evidence apply clock".into());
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
                self.clock_ns = frame.receive_ns;
                self.apply_frame(frame, false)?;
                // The market covariates and the public health follow the
                // committed facts at `applied_ns`, once (`apply_committed`).
                self.clock_ns = *applied_ns;
            }
            Event::EvidenceFrame(frame) => {
                frame.validate(self.config.maximum_frame_facts)?;
                if frame.identity != self.config.contract.identity {
                    return Err("input belongs to another account/product".into());
                }
                if self.public_seen(frame)? {
                    return Ok(());
                }
                self.apply_frame(frame, joint_frame)?;
            }
            Event::ReferencePrice(price) => {
                if !price.valid()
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
                self.last_decision = None;
            }
            Event::AuthorityObservation(value) => {
                if !matches!(
                    value.endpoint.as_str(),
                    "/fapi/v1/exchangeInfo" | "/fapi/v1/time"
                ) || value.evidence_hash.len() != 64
                    || !value.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || value.contract_sha256
                        != self.contract_identity()?
                    || value
                        .valid_until_ns
                        .is_some_and(|until| until <= value.receive_ns)
                    || value
                        .clock_offset_ms
                        .is_some_and(|(lower, upper)| lower > upper)
                    || value.request_started_ns.is_some_and(|start| {
                        value.endpoint != "/fapi/v1/time" || start > value.receive_ns
                    })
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
                if !mark.valid()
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
                let wealth = self.loss_wealth(
                    self.ledger
                        .trading_wealth(mark.price_atoms, self.config.contract.money_decimals)?,
                )?;
                let loss = self
                    .config
                    .mandate
                    .loss_reference_equity_product_atoms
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
                if !trade.valid_amount() {
                    return Err("invalid public trade amount".into());
                }
                // Trade feed evidence only: account health is unaffected.
                if self.model.is_none() {
                    self.public_trade_bridge.record(self.sequence, trade);
                }
                self.last_public_trade = Some(trade.clone());
                // Its ordinary (non-RPI) lots serve the same-price queue
                // ahead of an own resting order, in the depth window its
                // exchange time puts it in (final design §6). The total
                // quantity is never taken for them.
                {
                    let units = *self.config.contract.units();
                    let removal_odds = self.model.as_ref().and_then(|model| model.execution.queue_removal.as_ref())
                        .map_or(1.0, |law| law.ahead_odds);
                    if trade.price % units.tick == 0 {
                        self.execution.observe_trade(
                            trade.side, trade.price / units.tick,
                            trade.normal_quantity.map(|quantity| quantity / units.lot), removal_odds,
                        )?;
                    }
                }
                // The aggregate trade is an observed public event of the
                // installed market law.
                self.clear_hawkes_decayed_cache();
                if let (Some(model), Some(market)) = (self.model.clone(), self.market.as_mut())
                    && self.model_unavailable.is_none()
                {
                    let lot = self.config.contract.units().lot;
                    Arc::make_mut(market).observe_trade(&model.market, trade, lot)?;
                }
            }
            Event::HistoricalPublicTrade(trade) => {
                self.clock(trade.receive_ns)?;
                if !trade.valid_amount() {
                    return Err("invalid historical public trade amount".into());
                }
                // Kept in the WAL for conditional reconstruction; never
                // replace the latest causally available market trade.
            }
            Event::ReferenceTicker(ticker) => {
                if ticker.bid <= 0 || ticker.ask <= ticker.bid
                    || ticker.bid_quantity <= 0 || ticker.ask_quantity <= 0
                    || self.last_reference_ticker.as_ref().is_some_and(|old| old.receive_ns > ticker.receive_ns)
                {
                    return Err("invalid or backward reference market ticker".into());
                }
                self.clock(ticker.receive_ns)?;
                self.last_reference_ticker = Some(ticker.clone());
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
            Event::InstallModel { model, now_ns, memory_cut, cuts_verified } => {
                self.clock(*now_ns)?;
                model.validate()?;
                self.check_model_contract(model)?;
                if self.model.is_some() {
                    return Err("a model is installed; retire its epoch first".into());
                }
                if self.model_fault.is_some() {
                    return Err("model installation while a model fault is latched".into());
                }
                if let Some(expected) = &self.replacement_market
                    && !expected.covers(&model.market)?
                {
                    return Err("model installation does not match the recorded replacement market".into());
                }
                if memory_cut.is_some_and(|cut| cut > self.sequence) {
                    return Err("model installation cut is ahead of the Core state".into());
                }
                let model: Arc<Model> = Arc::clone(model);
                let mut market = MarketState::new(&model, model.sha256()?, *now_ns)?;
                let mut formed_ns = *now_ns;
                let lot = self.config.contract.units().lot;
                if let Some(carried) = self.carried_memory.take()
                    && carried.matches(&model.market)
                    && carried.at_ns == *now_ns
                    && carried.last_trade_receive_ns == self.last_public_trade.as_ref().map(|trade| trade.receive_ns)
                {
                    // Reuse only at the same cut. There is no filter for trades
                    // between retirement and a later installation.
                    let time = model.model_time(carried.at_ns)?;
                    market.memory = crate::joint::hawkes::Memory::from_state(
                        &model.market.parameters,
                        time,
                        carried.h,
                    )?;
                    market.trades = carried.trades;
                    market.last_trade_receive_ns = carried.last_trade_receive_ns;
                    formed_ns = carried.formed_ns.min(*now_ns);
                } else if let Some(initial) = model.market.memory_initialization.as_ref() {
                    // The Learner formed this memory at an earlier committed
                    // cut. The accepted trades applied since are replayed in
                    // application order, as an epoch installed at that cut
                    // would have observed them.
                    let memory_trade_origin_ns = initial
                        .last_recovery_ns
                        .unwrap_or(model.market.time_origin_ns)
                        .max(model.market.time_origin_ns);
                    let mismatch = "market memory reconstruction does not match the installation cut";
                    let (prior, later) = memory_cut
                        .and_then(|cut| self.public_trade_bridge.since(cut))
                        .ok_or(mismatch)?;
                    if initial.last_trade_receive_ns != prior.filter(|at| *at >= memory_trade_origin_ns)
                        || initial.formed_ns > *now_ns
                    {
                        return Err(mismatch.into());
                    }
                    market.memory = crate::joint::hawkes::Memory::from_state(
                        &model.market.parameters,
                        model.model_time(initial.formed_ns)?,
                        initial.memory_h.clone(),
                    )?;
                    market.trades = initial.trades;
                    market.last_trade_receive_ns = initial.last_trade_receive_ns;
                    for trade in later {
                        market.observe_trade(&model.market, trade, lot)?;
                    }
                    market.advance(&model.market, *now_ns)?;
                    formed_ns = model.market.memory_initialization_bound.as_ref()
                        .filter(|bound| bound.formed_from_ns <= initial.formed_ns)
                        .map_or(initial.formed_ns, |bound| bound.formed_from_ns);
                } else if let Some(bound) = model.market.memory_initialization_bound.as_ref()
                    && bound.formed_from_ns <= *now_ns
                    && let Some((_, later)) = memory_cut.and_then(|cut| self.public_trade_bridge.since(cut))
                {
                    // No recoverable history before the cut: the memory starts
                    // from rest there under the bound's residual, and the
                    // trades applied since excite it.
                    market.memory = crate::joint::hawkes::Memory::empty(
                        &model.market.parameters,
                        model.model_time(bound.formed_from_ns)?,
                    )?;
                    for trade in later {
                        market.observe_trade(&model.market, trade, lot)?;
                    }
                    market.advance(&model.market, *now_ns)?;
                    formed_ns = bound.formed_from_ns;
                }
                self.public_trade_bridge.restart(self.sequence.saturating_add(1), None);
                self.model_epoch = self
                    .model_epoch
                    .checked_add(1)
                    .ok_or("model epoch overflow")?;
                self.model = Some(model);
                self.model_cuts_verified = *cuts_verified;
                self.market = Some(Arc::new(market));
                self.clear_hawkes_decayed_cache();
                self.control = None;
                self.control_cuts_verified = false;
                self.last_decision = None;
                self.model_since_ns = Some(formed_ns);
                self.model_unavailable = None;
                self.replacement_market = None;
            }
            Event::InstallControl { snapshot, now_ns, cuts_verified } => {
                self.clock(*now_ns)?;
                self.check_control_contract(snapshot)?;
                self.check_inventory_funding(
                    self.model.as_deref().ok_or("control snapshot without an installed model")?,
                    snapshot,
                    *now_ns,
                )?;
                self.check_control_publication_order(snapshot, *now_ns)?;
                if let Some(installed) = &self.control {
                    let publication_time = snapshot.active_published_at_ns();
                    let installed_time = installed.active_published_at_ns();
                    let advances_cut = snapshot.active_evidence_through().sequence
                        > installed.active_evidence_through().sequence;
                    let reverify = publication_time == installed_time && *cuts_verified
                        && !self.control_cuts_verified && snapshot.sha256()? == installed.sha256()?;
                    if publication_time == installed_time && !advances_cut && !reverify {
                        return Err("control snapshot is stale or uncommitted".into());
                    }
                }
                self.control = Some(Arc::clone(snapshot));
                self.control_cuts_verified = *cuts_verified;
                self.last_decision = None;
            }
            Event::WithdrawControl { snapshot_sha256, now_ns } => {
                self.clock(*now_ns)?;
                let installed = self.control.as_ref().ok_or("no installed control to withdraw")?;
                if installed.sha256()? != *snapshot_sha256 {
                    return Err("control withdrawal does not bind the installed snapshot".into());
                }
                self.control_withdrawn_through_ns = Some(installed.active_published_at_ns());
                self.control = None;
                self.control_cuts_verified = false;
                self.last_decision = None;
            }
            Event::SwitchModel { model, snapshot, now_ns, cuts_verified } => {
                self.clock(*now_ns)?;
                model.validate()?;
                self.check_model_contract(model)?;
                if self.model_fault.is_some() || self.model_unavailable.is_some() {
                    return Err("model switch requires a healthy epoch".into());
                }
                let previous = self.model.as_ref().ok_or("model switch lacks an installed model")?;
                if let Some(snapshot) = snapshot {
                    self.check_control_binding(model, snapshot)?;
                    self.check_inventory_funding(model, snapshot, *now_ns)?;
                    self.check_control_publication_order(snapshot, *now_ns)?;
                }
                let previous_law = &previous.market;
                let law = &model.market;
                if !law.shares_memory_basis(previous_law) {
                    return Err("model switch cannot reuse the current market memory".into());
                }
                if !model.covers_model_evidence(previous) {
                    return Err("model switch has stale evidence".into());
                }
                self.clear_hawkes_decayed_cache();
                let market = Arc::make_mut(self.market.as_mut().ok_or("model switch lacks market state")?);
                if market.degraded.is_some() {
                    return Err("model switch lacks covered market memory".into());
                }
                market.advance(previous_law, *now_ns)?;
                market.model_sha256 = model.sha256()?;
                self.model_epoch = self.model_epoch.checked_add(1).ok_or("model epoch overflow")?;
                self.model = Some(Arc::clone(model));
                self.model_cuts_verified = *cuts_verified;
                self.control = snapshot.clone();
                self.control_cuts_verified = *cuts_verified && snapshot.is_some();
                self.last_decision = None;
            }
            Event::Decision { record, now_ns } => {
                self.apply_decision(record, *now_ns)?;
            }
            Event::PublicHistoryOrigin { now_ns } => {
                self.clock(*now_ns)?;
                if self.model.is_some() {
                    return Err(
                        "an installed model epoch is retired, not rebased under its posterior"
                            .into(),
                    );
                }
                self.public_sources = self.public_sources.iter()
                    .map(|(key, source)| {
                        let mut source = source.clone();
                        source.rebase_origin();
                        (key.clone(), source)
                    })
                    .collect();
                // A reconstruction through an earlier cut predates this origin.
                self.public_trade_bridge.restart(
                    self.sequence.saturating_add(1),
                    self.last_public_trade.as_ref().map(|trade| trade.receive_ns),
                );
            }
            Event::RetireModel { reason, replacement_market, now_ns } => {
                self.clock(*now_ns)?;
                if reason.is_empty() || self.model.is_none() {
                    return Err("no installed model epoch to retire, or no reason".into());
                }
                if let Some(replacement) = replacement_market {
                    replacement.validate()?;
                }
                self.check_model_retirement(*now_ns)?;
                self.carried_memory = match (&self.model, &self.market, self.model_since_ns) {
                    (Some(model), Some(market), Some(formed_ns))
                        if market.degraded.is_none() && self.model_unavailable.is_none() =>
                    {
                        let p = &model.market.parameters;
                        // The state's memory sits at its last excitation;
                        // it is carried decayed to the retirement.
                        let mut memory = market.memory.clone();
                        let time = model.model_time(*now_ns)?;
                        if time > memory.time {
                            memory.advance(p, time)?;
                        }
                        Some(CarriedMemory {
                            beta: p.beta.clone(),
                            channels: p.channels.iter().map(|c| (c.kind, c.mark_scale)).collect(),
                            time_origin_ns: model.market.time_origin_ns,
                            at_ns: *now_ns,
                            h: memory.h,
                            formed_ns,
                            trades: market.trades,
                            last_trade_receive_ns: market.last_trade_receive_ns,
                        })
                    }
                    _ => None,
                };
                self.model = None;
                self.model_cuts_verified = false;
                self.market = None;
                self.control = None;
                self.control_cuts_verified = false;
                self.model_since_ns = None;
                self.last_decision = None;
                self.model_fault = None;
                self.public_trade_bridge.restart(
                    self.sequence.saturating_add(1),
                    self.last_public_trade.as_ref().map(|trade| trade.receive_ns),
                );
                self.model_unavailable = Some(format!("model epoch retired: {reason}"));
                self.replacement_market = replacement_market.clone();
                self.public_sources = self.public_sources.iter()
                    .map(|(key, source)| {
                        let mut source = source.clone();
                        source.rebase_origin();
                        (key.clone(), source)
                    })
                    .collect();
            }
            Event::FeedbackProtectionConfigured {
                cancel_ttl_ns,
                now_ns,
            } => {
                if *cancel_ttl_ns == 0 {
                    return Err("zero feedback cancel lifetime".into());
                }
                now_ns
                    .checked_add(*cancel_ttl_ns)
                    .ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                if self.feedback_cancel_ttl_ns != *cancel_ttl_ns {
                    if self.last_decision.is_some() || self.protective_cancel_ttl_ns.is_some() {
                        self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
                    }
                    self.last_decision = None;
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
                self.last_decision = None;
                self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
            }
            Event::TerminalCutoffPassed { now_ns } => {
                if self.config.mandate.disposal_cutoff_ns.is_none_or(|cutoff| {
                    self.clock_ns > cutoff || *now_ns <= cutoff
                }) {
                    return Err("terminal cutoff timer must cross the authorized disposal cutoff".into());
                }
                self.clock(*now_ns)?;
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
            Event::AuthorizeHandback { promoted_sequence } => {
                if *promoted_sequence == 0 || !self.halted.contains(WATCHDOG_TAKEOVER_HALT)
                    || self.handback_sequence.is_some() {
                    return Err("invalid watchdog handback authorization".into());
                }
                self.handback_sequence = Some(*promoted_sequence);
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
                    || self.outstanding_attempts().next().is_some()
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
                    || h.transport_valid_until_ns <= h.observed_ns
                    || h.book_epoch == 0
                    || h.book_sequence == 0
                {
                    return Err("invalid public/private transport health evidence".into());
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
                        // Account health carries the mark in price atoms.
                        residual: None,
                    });
                }
                self.health = Some(h.clone());
                if self.recovery.as_ref().is_none_or(|r| !r.issues.is_empty()) {
                    return Err("health cannot bypass complete account reconciliation".into());
                }
                self.record_operating_venue_equity(h);
                self.activate_ready(h.observed_ns)?;
            }
            Event::CalibrationIndexBudget { .. } => {
                return Err("calibration index budget must be a standalone record".into());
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
                if plan.commands.is_empty() {
                    return Err("empty safe-exit plan".into());
                }
                let first = match plan.commands.first() {
                    Some(command) => command.id,
                    None => self.next_command_id()?,
                };
                let expected_exit = self.protective_exit_plan(*now_ns, first)?;
                let (expected, derived) = expected_exit.ok_or("no emergency is latched")?;
                if expected != *exit || derived != *plan {
                    return Err("safe-exit plan differs from the kernel derivation".into());
                }
                self.prepare(plan, *now_ns, *expires_ns)?;
                self.last_decision = None;
            }
            Event::RequestCounters { time, counters } => {
                self.requests.budget.reconcile(*time, counters)?
            }
            Event::RequestObserved { time, used, request } => {
                self.requests.budget.observe(*time, used, request.as_deref())?
            }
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
                    .pending_commands()
                    .filter(|(_, c)| {
                        matches!(c.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && *now_ns >= c.expires_ns
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in expired {
                    let intent = self
                        .commands
                        .get(&id)
                        .ok_or("expired intent missing")?
                        .clone();
                    if intent.status == CommandStatus::Prepared {
                        let order_id = Self::command_order_id(&intent.command);
                        let order = self
                            .orders
                            .get_mut(&order_id)
                            .ok_or("expired order missing")?;
                        order.order.reject_command()?;
                        if let Some(price) = intent.previous_price {
                            order.price = price;
                        }
                        self.refresh_order_indexes(order_id);
                    }
                    self.commands
                        .get_mut(&id)
                        .ok_or("expired command missing")?
                        .status = CommandStatus::Abandoned;
                    self.remove_pending_command(id);
                }
                self.activate_ready(*now_ns)?;
            }
            Event::WithdrawUnsent { command_id, now_ns, check_command_evidence } => {
                self.clock(*now_ns)?;
                let intent = self
                    .commands
                    .get(command_id)
                    .ok_or("unknown withdrawn command")?
                    .clone();
                if !matches!(
                    intent.status,
                    CommandStatus::Waiting | CommandStatus::Prepared
                ) {
                    return Err("only an unsent command can be withdrawn".into());
                }
                let eligibility = match intent.command.action {
                    Action::Post { .. } | Action::Amend { .. } => self.unsent_maker_eligibility(&intent, *now_ns),
                    Action::Cancel { .. } if intent.status == CommandStatus::Prepared
                        && intent.economic_cancel_filled.is_some() => self.check_cancel_intent(&intent, *now_ns),
                    _ => return Err("command has no withdrawable economic admission".into()),
                };
                let eligibility = eligibility.and_then(|()| {
                    if *check_command_evidence {
                        self.check_current_command_evidence(&intent)?;
                    }
                    Ok(())
                });
                // Withdrawing an unsent command is always safe. The scheduler
                // also withdraws still-admissible Maker children once a
                // protective cancel is pending (Tokyo 06:13 UTC: stale feed
                // right after a decision); refusing that stopped the Trader.
                let reason = eligibility.err()
                    .unwrap_or_else(|| "withdrawn by protective scheduling".into());
                if intent.status == CommandStatus::Prepared {
                    let order_id = Self::command_order_id(&intent.command);
                    let order = self
                        .orders
                        .get_mut(&order_id)
                        .ok_or("withdrawn order missing")?;
                    order.order.reject_command()?;
                    if let Some(price) = intent.previous_price {
                        order.price = price;
                    }
                    self.refresh_order_indexes(order_id);
                }
                let item = self
                    .commands
                    .get_mut(command_id)
                    .ok_or("withdrawn command missing")?;
                item.status = CommandStatus::Abandoned;
                item.resolved_evidence = Some(reason);
                self.remove_pending_command(*command_id);
                self.activate_ready(*now_ns)?;
            }
            Event::CompleteSession => {
                if !self.session_settled() {
                    return Err("session has unresolved inventory, orders or commands".into());
                }
                self.healthy(self.clock_ns)?;
                self.model = None;
                self.replacement_market = None;
                self.model_cuts_verified = false;
                self.market = None;
                self.control = None;
                self.control_cuts_verified = false;
                self.last_decision = None;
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
                    Action::Cancel { .. } => self.check_cancel_intent(&intent, *now_ns)?,
                    Action::Reduce { side, lots, .. } => {
                        let quantity = lots
                            .checked_mul(self.config.contract.units().lot)
                            .ok_or("reduce quantity overflow")?;
                        self.check_reduce(*command_id, *side, quantity)?;
                    }
                    action => {
                        self.check_maker_commitment(&intent, *now_ns)?;
                        // Admission checked the fee and the price band at
                        // the book and mark of its time; the send needs
                        // them at the book and mark of now.
                        self.check_maker_send_risk(action, *now_ns)?;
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
            Event::Sent { command_id, sent_ns } => {
                let intent = self.commands.get_mut(command_id).ok_or("sent command unknown")?;
                if intent.sent_ns.is_some() || intent.attempted_ns.is_none_or(|attempted| *sent_ns < attempted) {
                    return Err("socket handoff does not follow the command's one attempt".into());
                }
                intent.sent_ns = Some(*sent_ns);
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
                let id = Self::command_order_id(&intent.command);
                self.orders
                    .get_mut(&id)
                    .ok_or("missing order")?
                    .order
                    .timeout();
                self.health = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
            Event::Receipt(receipt) | Event::ReceiptObserved { receipt, .. } => {
                let refusal_without_quantity = receipt.outcome == ReceiptOutcome::Rejected && !receipt.terminal;
                if !(0..=receipt.total).contains(&receipt.filled)
                    || receipt.total == 0 && !refusal_without_quantity
                {
                    return Err("receipt cumulative quantity outside order total".into());
                }
                if receipt.rejection_rule.as_ref().is_some_and(|rule| {
                    rule.is_empty() || receipt.outcome != ReceiptOutcome::Rejected
                }) {
                    return Err("rejection rule must accompany a rejected command".into());
                }
                let intent = self
                    .commands
                    .get(&receipt.command_id)
                    .ok_or("unknown receipt command")?
                    .clone();
                if let Event::ReceiptObserved { receive_ns, .. } = event
                    && intent.attempted_ns.is_none_or(|attempt| *receive_ns < attempt)
                {
                    return Err("receipt acquisition precedes its durable attempt".into());
                }
                if intent.receipt.as_ref() == Some(receipt)
                    && intent.resolved_evidence.is_some()
                {
                    return Ok(());
                }
                if intent.status == CommandStatus::Confirmed {
                    let (key, expected_total, expected_generation) = match &intent.command.action {
                        Action::Amend { key, new_generation, total_lots, .. } => (
                            key,
                            total_lots.checked_mul(self.config.contract.units().lot)
                                .ok_or("receipt quantity overflow")?,
                            Some(*new_generation),
                        ),
                        Action::Post { key, lots, .. } => (
                            key,
                            lots.checked_mul(self.config.contract.units().lot)
                                .ok_or("receipt quantity overflow")?,
                            None,
                        ),
                        _ => return Err("only a confirmed post or amendment can receive later evidence".into()),
                    };
                    let prior = intent.receipt.as_ref().ok_or("confirmed command lacks receipt")?;
                    let order = self.orders.get(&key.id).ok_or("receipt order absent")?;
                    if receipt.evidence.trim().is_empty()
                        || receipt.outcome != ReceiptOutcome::Accepted
                        || prior.outcome != ReceiptOutcome::Accepted
                        || receipt.total != expected_total
                        || prior.total != receipt.total
                        || receipt.terminal != prior.terminal
                        // The private NEW event (with its effective time) and
                        // the REST acknowledgement (without one) arrive in
                        // either order; two stated times must agree.
                        || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                        || expected_generation.is_some_and(|generation| {
                            order.generation != generation || key.generation >= order.generation
                        })
                        // A Post's order keeps its generation; an amendment
                        // is checked against its new generation above.
                        || (expected_generation.is_none() && order.generation != key.generation)
                        || receipt.filled < prior.filled
                    {
                        return Err("later post or amendment evidence conflicts with confirmed command".into());
                    }
                    // Keep the effective time an earlier receipt stated.
                    let missing_fills = receipt.filled > order.order.filled;
                    let item = self.commands.get_mut(&receipt.command_id).ok_or("missing receipt command")?;
                    let mut updated = receipt.clone();
                    updated.effective_ms = updated.effective_ms.or(prior.effective_ms);
                    updated.placed_ms = updated.placed_ms.or(prior.placed_ms);
                    item.receipt = Some(updated);
                    item.resolved_evidence = Some(receipt.evidence.clone());
                    if missing_fills {
                        self.position_confirmed = false;
                        self.health = None;
                        self.safety.health = None;
                        self.halted.insert("account_refresh_required".into());
                    }
                    return Ok(());
                }
                if !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) || receipt.evidence.trim().is_empty()
                {
                    return Err("receipt lacks attempt or authoritative evidence".into());
                }
                if receipt.effective_ms.is_some()
                    && (!matches!(intent.command.action, Action::Amend { .. } | Action::Post { .. })
                        || receipt.outcome != ReceiptOutcome::Accepted)
                {
                    return Err("effective time belongs only to an accepted post or amendment".into());
                }
                if receipt.placed_ms.is_some()
                    && (!matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                        || receipt.outcome != ReceiptOutcome::Accepted)
                {
                    return Err("book entry time belongs only to an accepted post or amendment".into());
                }
                let id = Self::command_order_id(&intent.command);
                let booked_filled = self
                    .orders
                    .get(&id)
                    .ok_or("receipt order absent")?
                    .order
                    .filled;
                if let Some(prior) = &intent.receipt
                    && (prior.command_id != receipt.command_id
                        || prior.outcome != receipt.outcome
                        || prior.total != receipt.total
                        || prior.terminal && !receipt.terminal
                        || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                        || prior.filled > receipt.filled)
                {
                    return Err("conflicting deferred command receipt".into());
                }
                // The late report may omit a venue clock that was present in the
                // original deferred acknowledgement. Keep it in the resolved record.
                let mut merged = receipt.clone();
                merged.effective_ms = merged.effective_ms.or_else(|| intent.receipt.as_ref()?.effective_ms);
                merged.placed_ms = merged.placed_ms.or_else(|| intent.receipt.as_ref()?.placed_ms);
                let receipt = &merged;
                if receipt.filled > booked_filled {
                    let item = self.commands.get_mut(&receipt.command_id).ok_or("missing receipt command")?;
                    item.receipt = Some(receipt.clone());
                    self.position_confirmed = false;
                    self.health = None;
                    self.safety.health = None;
                    self.halted.insert("account_refresh_required".into());
                    return Ok(());
                }
                let order = self.orders.get_mut(&id).ok_or("receipt order absent")?;
                let order_key = match &intent.command.action {
                    Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => Some(key),
                    Action::Reduce { .. } => None,
                };
                if order_key.is_some_and(|key| key.generation != order.generation) {
                    return Err("receipt targets a stale order generation".into());
                }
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
                    let cumulative_filled = order.order.filled.max(receipt.filled);
                    let terminal = receipt.terminal || cumulative_filled == receipt.total;
                    order
                        .order
                        .reconcile(receipt.total, cumulative_filled, terminal)?;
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
                    let cumulative_filled = order.order.filled.max(receipt.filled);
                    order.order.reconcile(receipt.total, cumulative_filled, true)?;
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
                        let cumulative_filled = order.order.filled.max(receipt.filled);
                        order.order.reconcile(receipt.total, cumulative_filled, true)?;
                    }
                }
                self.refresh_order_indexes(id);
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
                self.remove_pending_command(receipt.command_id);
                if receipt.outcome == ReceiptOutcome::Rejected && matches!(intent.command.action, Action::Post { .. }) {
                    self.test_post_rejection(receipt.command_id, &intent, receipt.rejection_rule.as_deref());
                }
                self.requests.budget.resolve(
                    &format!("core/{}", receipt.command_id),
                    intent
                        .request_serial
                        .ok_or("missing receipt request serial")?,
                )?;
                // The account health stays: risk checks compare its free
                // margin with the margin of every known obligation, so a
                // snapshot taken before this order is exact and one taken
                // after it counts the order twice. Fills in the receipt were
                // handled above (`account_refresh_required`). Dropping it
                // here made every acknowledged Post trigger protective
                // cancels of the book until the next refresh.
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
                self.refresh_order_indexes(*order_id);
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
            Event::Fill { order_id, generation, trade } => {
                let order = self.orders.get_mut(order_id).ok_or("orphan execution")?;
                if trade.side != order.order.side {
                    return Err("execution side mismatch".into());
                }
                if trade.managed_order_id != Some(*order_id) {
                    return Err("fill evidence lacks its canonical managed-order identity".into());
                }
                let mut booked = trade.clone();
                if let Some(generation) = generation {
                    if booked.managed_order_generation.is_some_and(|known| known != *generation) {
                        return Err("fill generation conflicts with its persistent trade identity".into());
                    }
                    booked.managed_order_generation = Some(*generation);
                }
                // Booked to the ledger for this very order while the order
                // could not take it (a reduce fill seen before its generation
                // was known): the order still owes the execution.
                let owed = self.ledger.lookup_trade(trade.id)?
                    .is_some_and(|old| old.managed_order_id == Some(*order_id))
                    && !order.order.has_trade(trade.id);
                let booked_delta = self.ledger.trade(booked)?;
                if let Some(generation) = generation {
                    if booked_delta != 0 || owed {
                        self.execution.reached_generations.insert(OrderKey { id: *order_id, generation: *generation });
                    }
                }
                let current_generation = *generation == Some(order.generation);
                if current_generation && owed && booked_delta == 0 {
                    order.order.fill(trade.id, trade.quantity)?;
                    order.order.close_if_filled();
                    self.refresh_order_indexes(*order_id);
                } else if current_generation {
                    if booked_delta != 0 || order.order.has_trade(trade.id) {
                        let position_delta = order.order.fill(trade.id, trade.quantity)?;
                        order.order.close_if_filled();
                        if booked_delta != position_delta {
                            return Err("ledger and order fill identity disagree".into());
                        }
                        self.refresh_order_indexes(*order_id);
                    } else {
                        self.position_confirmed = false;
                        self.halted.insert("account_refresh_required".into());
                    }
                } else {
                    self.position_confirmed = false;
                    self.halted.insert("account_refresh_required".into());
                }
                self.health = None;
                self.safety.health = None;
                if !current_generation {
                    return Ok(());
                }
                self.settle_terminal_after_fact(*order_id, joint_frame)?;
                let booked_filled = self.orders[order_id].order.filled;
                let deferred: Vec<_> = self.pending_commands_for_order(*order_id)
                    .filter_map(|(_, intent)| {
                        let receipt = intent.receipt.as_ref()?;
                        (intent.resolved_evidence.is_none() && receipt.filled <= booked_filled)
                            .then(|| receipt.clone())
                    })
                    .collect();
                for receipt in deferred {
                    self.apply_inner(&Event::Receipt(receipt))?;
                }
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
                    // A generation acknowledged before any evidence stated
                    // its effect time waits for its private order event; the
                    // private stream that would carry it is broken, so its
                    // entry is not completed (final design §6): it has no
                    // queue law and may be cancelled once the account is
                    // reconciled.
                    let waiting: Vec<OrderKey> = self.execution.orders.iter()
                        .filter(|(key, belief)| belief.queue_entering && belief.queue_track.is_none()
                            && self.generation_effective_ms(key.id, key.generation).is_none())
                        .map(|(key, _)| key.clone()).collect();
                    if !waiting.is_empty() {
                        let orders = Arc::make_mut(&mut self.execution.orders);
                        for key in waiting {
                            if let Some(belief) = orders.get_mut(&key) {
                                belief.queue_entry = None;
                                belief.queue_entering = false;
                            }
                        }
                    }
                }
                if reason == WATCHDOG_TAKEOVER_HALT || reason == SHUTDOWN_HALT || reason == "driver_failure" {
                    self.handback_sequence = None;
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
                self.funding_forecast = None;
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
            Event::ServiceIdentity { source_commit, source_clean, approved_config_sha256 } => {
                let hex = |text: &str, length: usize| {
                    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                };
                if !(hex(source_commit, 40) || hex(source_commit, 64)) || !hex(approved_config_sha256, 64) {
                    return Err("service identity needs a hex source commit and configuration SHA-256".into());
                }
                self.service_identity = Some(ServiceIdentity {
                    sequence: self.sequence.checked_add(1).ok_or("identity sequence overflow")?,
                    source_commit: source_commit.clone(),
                    source_clean: *source_clean,
                    approved_config_sha256: approved_config_sha256.clone(),
                });
            }
            Event::ServiceStopped { clean } => {
                if *clean && (!self.session_settled() || self.ledger.missing_fees() != 0) {
                    return Err("clean stop requires settled obligations and complete fees".into());
                }
                self.service_stop = Some(ServiceStop {
                    sequence: self.sequence.checked_add(1).ok_or("stop sequence overflow")?,
                    clean: *clean,
                });
            }
            Event::Restart => {
                self.calibration_index_budget = None;
                self.previous_service_stop = self.service_stop.take();
                // A new run states its own identity.
                self.service_identity = None;
                self.funding_forecast = None;
                self.public_sources = self.public_sources.iter()
                    .map(|(key, source)| {
                        let mut source = source.clone();
                        source.gap = Some(crate::input::PublicGap::ProcessRestart);
                        source.history_incomplete = true;
                        (key.clone(), source)
                    })
                    .collect();
                let command_ids: Vec<_> = self.pending_commands().map(|(id, _)| id).collect();
                for id in command_ids {
                    let intent = self
                        .commands
                        .get_mut(&id)
                        .ok_or("missing retained intent")?;
                    if matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared
                    ) {
                        let target = if intent.status == CommandStatus::Prepared {
                            let target = Self::command_order_id(&intent.command);
                            let order =
                                self.orders.get_mut(&target).ok_or("missing unsent order")?;
                            order.order.reject_command()?;
                            if let Some(price) = intent.previous_price {
                                order.price = price;
                            }
                            Some(target)
                        } else {
                            None
                        };
                        intent.status = CommandStatus::Abandoned;
                        if let Some(target) = target {
                            self.refresh_order_indexes(target);
                        }
                        self.remove_pending_command(id);
                    } else if intent.status == CommandStatus::Attempted {
                        intent.status = CommandStatus::Unknown;
                        let id = Self::command_order_id(&intent.command);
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
                if self.model.is_some() && self.model_fault.is_none() {
                    if let Some(market) = &mut self.market {
                        Arc::make_mut(market).degrade("process restart");
                    }
                    self.model_unavailable = Some(
                        "restart requires verified statistical continuity and execution reconciliation"
                            .into(),
                    );
                }
                self.last_decision = None;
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

/// See `Engine::set_before_fact`.
pub type BeforeFact = Arc<dyn Fn() + Send + Sync>;

enum CommitMode {
    Standard,
    AsyncAttempt,
    CancelAudit,
}

/// A value an event embeds whole, with its journal JSON: the one way a
/// large value reaches the Core with its encoding done elsewhere. Whoever
/// produces the value (the learning thread its model and control snapshot,
/// the decision worker its record, a read worker its response) encodes it
/// once on its own thread; the event thread then links the record into the
/// chain by copying and hashing that text. The text is made here from the
/// very value it is kept with, so an event built from one cannot carry
/// another value's encoding.
#[derive(Debug)]
pub struct Encoded<T: ?Sized> {
    value: Arc<T>,
    json: Arc<str>,
}
impl<T: ?Sized> Clone for Encoded<T> {
    fn clone(&self) -> Self {
        Self { value: Arc::clone(&self.value), json: Arc::clone(&self.json) }
    }
}
impl<T: Serialize + ?Sized> Encoded<T> {
    pub fn of(value: Arc<T>) -> Result<Self> {
        let json = serde_json::to_string(&*value).map_err(|e| e.to_string())?.into();
        Ok(Self { value, json })
    }
}
impl<T: ?Sized> std::ops::Deref for Encoded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T: ?Sized> Encoded<T> {
    pub fn value(&self) -> &Arc<T> {
        &self.value
    }
    /// The value's JSON text.
    pub fn json(&self) -> &str {
        &self.json
    }
    /// The value's `fingerprint` (`joint::controller::fingerprint` hashes
    /// this same text), without serializing the value a second time.
    pub fn sha256(&self) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(self.json.as_bytes()))
    }
}

type PublicationHashes = BTreeMap<u64, [u8; 32]>;

struct PublicationVerification {
    cuts: PublicationHashes,
    cancelled: Arc<AtomicBool>,
    worker: std::thread::JoinHandle<Result<()>>,
}

/// Frames after the newest checkpoint that a recovery bound check has
/// authenticated: where they end and how many there are.
#[derive(Clone, Debug)]
pub struct RecoveryBound {
    checkpoint: Option<PathBuf>,
    position: crate::journal::ReadPosition,
    cut: (u64, [u8; 32]),
    records: usize,
}

pub struct Engine {
    state: Arc<State>,
    journal: Journal,
    /// Group commit for observation records (see `Engine::deferrable`).
    group: bool,
    /// Segment 0 of the core journal; checkpoints live next to it.
    path: PathBuf,
    checkpoints: Option<CheckpointPolicy>,
    /// Checkpoints known to continue this chain, oldest first: the one resume
    /// started from and every one written since.
    verified: Vec<VerifiedCheckpoint>,
    /// Journal head sequence and appended bytes at the last checkpoint.
    since: (u64, u64),
    /// Commands handed to the venue since this process started (each a real
    /// send attempt; observability only, never journaled).
    taken_commands: u64,
    /// Journal sequence, state sequence after it and chain hash of the
    /// recent records, oldest first (never journaled).
    appended: std::collections::VecDeque<(u64, u64, [u8; 32])>,
    publication_verification: Option<PublicationVerification>,
    verified_publication_cuts: PublicationHashes,
    /// Called before any record other than an observation is applied
    /// (`set_before_fact`; never journaled).
    before_fact: Option<BeforeFact>,
    /// In-process learning: sees every accepted record once, in WAL order,
    /// with the states before and after it (never journaled).
    observer: Option<Box<dyn CommitObserver>>,
    checkpoint_requested: bool,
}
/// The single writer's learning entry (final design §1): every accepted
/// record with its chain position and the state it produced, once and in
/// chain order. Called on the event thread after the record joins the
/// chain, which gives up the event: the observer hands it on and does no
/// learning work on this thread.
pub trait CommitObserver: Send {
    fn observe(&mut self, sequence: u64, chain_hash: [u8; 32], event: Event, after: &Arc<State>);
}
/// When the engine writes kernel checkpoints and how many it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointPolicy {
    /// Checkpoint once this many records follow the last one.
    pub every_records: u64,
    /// Checkpoint once this many journal bytes follow the last one.
    pub every_bytes: u64,
    /// Verified checkpoints kept; journal segments are reclaimed only once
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
    /// Inclusive sequence permitted by Core recovery and the consumers.
    pub reclaim_through: Option<u64>,
    pub first_retained_sequence: u64,
    pub retained_sealed_segments: usize,
    pub wal_budget_used_bytes: u64,
    /// Core journal segments deleted after all recovery dependencies advanced.
    pub reclaimed: Vec<PathBuf>,
    /// Temporary files of interrupted checkpoint writes deleted first.
    pub removed_temporaries: Vec<PathBuf>,
}
/// The state of a checkpoint the single writer has begun
/// (`Engine::checkpoint_begin`), to be encoded and written off it.
pub struct CheckpointWork {
    state: Arc<State>,
    sequence: u64,
    hash: [u8; 32],
    wal_position: crate::journal::ReadPosition,
    journal: PathBuf,
    maximum_bytes: Option<u64>,
    retained: Vec<VerifiedCheckpoint>,
    removed_temporaries: Vec<PathBuf>,
}
/// Verified compact file roots. Comparing each logical root allows activity
/// on one ledger to continue while an unchanged index retires its old file.
pub(crate) struct CheckpointArchives {
    trades: crate::ledger::cold::Index<u64, crate::ledger::Trade>,
    cash: crate::ledger::cold::Index<String, (i128, i128, bool)>,
    reports: crate::ledger::cold::Index<u64, TerminalReport>,
}

impl CheckpointArchives {
    pub(crate) fn from_state(state: State) -> Self {
        Self {
            trades: state.ledger.archived_trades,
            cash: state.ledger.archived_cash,
            reports: state.settled_reports,
        }
    }

    fn install(self, state: &mut State) {
        state.ledger.archived_trades.adopt_if_unchanged(self.trades);
        state.ledger.archived_cash.adopt_if_unchanged(self.cash);
        state.settled_reports.adopt_if_unchanged(self.reports);
    }
}

/// A checkpoint file written by `CheckpointWork::write`, for
/// `Engine::checkpoint_finish`.
pub struct CheckpointFile {
    sequence: u64,
    path: PathBuf,
    bytes: u64,
    archives: CheckpointArchives,
    checked: CheckpointAnchor,
    checked_retained: Vec<(u64, crate::checkpoint::FileStamp)>,
    removed_temporaries: Vec<PathBuf>,
}
#[derive(Clone)]
struct VerifiedCheckpoint {
    sequence: u64,
    path: PathBuf,
    checked: Option<CheckpointAnchor>,
}
#[derive(Clone, Copy)]
struct CheckpointAnchor {
    stamp: crate::checkpoint::FileStamp,
    position: crate::journal::ReadPosition,
    hash: [u8; 32],
}
impl CheckpointWork {
    /// Encodes the state, verifies that it reads back as itself, and writes
    /// it durably as the checkpoint of its journal. Touches no kernel state.
    /// The cut this checkpoint is taken at.
    pub fn cut(&self) -> (u64, [u8; 32]) {
        (self.sequence, self.hash)
    }
    pub fn write(self) -> Result<CheckpointFile> {
        let (path, bytes, stamp, archives) = crate::checkpoint::write_state(
            &self.journal,
            &self.state,
            self.sequence,
            self.hash,
            Some(self.wal_position),
            self.maximum_bytes,
        )?;
        let mut checked_retained = Vec::new();
        for checkpoint in self.retained {
            if let Some(anchor) = checkpoint.checked {
                crate::checkpoint::verify_retained_file(&checkpoint.path, anchor.stamp)?;
                checked_retained.push((checkpoint.sequence, anchor.stamp));
            }
        }
        Ok(CheckpointFile {
            sequence: self.sequence,
            path,
            bytes,
            archives,
            checked: CheckpointAnchor { stamp, position: self.wal_position, hash: self.hash },
            checked_retained,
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
/// Integrity of the retained journal frames and stored checkpoint anchors.
#[derive(Debug, Clone, Serialize)]
pub struct ChainReport {
    pub head_sequence: u64,
    pub head_sha256: String,
    pub instrument: String,
    pub gap: Option<crate::journal::Gap>,
    pub torn_tail: Option<TornTail>,
    pub checkpoints: Vec<(PathBuf, std::result::Result<(), String>)>,
}
/// Payload form of `event` in the current journal. The encoding omits
/// from an evidence frame what the state it is applied to or the frame itself
/// already says: the identity (always the configured one, or the event is
/// refused), absent options, and receive times equal to the frame's.
/// `unwire` restores each from the same state, so replay sees the event.
/// Where an embedded value goes in a record: a string no field of an event
/// can hold, numbered in the order the values follow each other.
#[derive(Debug, Clone, Copy)]
struct Slot(u8);
impl Slot {
    fn marker(self) -> String {
        format!("\u{1}{}", self.0)
    }
}
impl Serialize for Slot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.marker())
    }
}
/// An event with a `Slot` for each embedded value: serialized, it is the
/// text of the record around those values.
type ShellEvent = EventOf<Slot, Slot, Slot, Slot, Slot>;

/// The shell of an event that embeds values, with how many it embeds.
/// Every field is named: a field added to one of these variants does not
/// compile until it is carried here.
fn shell(event: &Event) -> Option<(ShellEvent, usize)> {
    Some(match event {
        Event::EvidenceFrame(_) => (EventOf::EvidenceFrame(Slot(0)), 1),
        Event::EvidenceApplied { frame: _, applied_ns, public_transport } => (
            EventOf::EvidenceApplied { frame: Slot(0), applied_ns: *applied_ns, public_transport: *public_transport },
            1,
        ),
        Event::ServiceResponse { id, raw: _ } => (EventOf::ServiceResponse { id: *id, raw: Slot(0) }, 1),
        Event::InstallModel { model: _, now_ns, memory_cut, cuts_verified } => (
            EventOf::InstallModel {
                model: Slot(0), now_ns: *now_ns, memory_cut: *memory_cut, cuts_verified: *cuts_verified,
            },
            1,
        ),
        Event::InstallControl { snapshot: _, now_ns, cuts_verified } => (
            EventOf::InstallControl { snapshot: Slot(0), now_ns: *now_ns, cuts_verified: *cuts_verified },
            1,
        ),
        Event::SwitchModel { model: _, snapshot, now_ns, cuts_verified } => (
            EventOf::SwitchModel {
                model: Slot(0),
                snapshot: snapshot.as_ref().map(|_| Slot(1)),
                now_ns: *now_ns,
                cuts_verified: *cuts_verified,
            },
            1 + usize::from(snapshot.is_some()),
        ),
        Event::Decision { record: _, now_ns } => (EventOf::Decision { record: Slot(0), now_ns: *now_ns }, 1),
        _ => return None,
    })
}
/// The record payload of an event as the pieces of JSON text that form it:
/// the event's own text, or its shell cut at each slot with the embedded
/// value's text between the cuts. `values` are the texts of the values the
/// event embeds, in slot order; without them (an embedded value that came
/// without its encoding) the event is encoded whole here.
fn wire<'a>(shell_text: &'a mut String, event: &Event, values: &[&'a str]) -> Result<Vec<&'a str>> {
    let embedded = shell(event).filter(|(_, slots)| *slots == values.len());
    let Some((shell, slots)) = embedded else {
        if !values.is_empty() {
            return Err("event does not embed the encoded values it came with".into());
        }
        *shell_text = serde_json::to_string(event).map_err(|e| e.to_string())?;
        return Ok(vec![shell_text.as_str()]);
    };
    *shell_text = serde_json::to_string(&shell).map_err(|e| e.to_string())?;
    let mut pieces = Vec::with_capacity(2 * slots + 1);
    let mut rest = shell_text.as_str();
    for (slot, value) in values.iter().enumerate() {
        let marker = serde_json::to_string(&Slot(slot as u8)).map_err(|e| e.to_string())?;
        let (before, after) = rest.split_once(&marker).ok_or("record shell lacks a slot for an embedded value")?;
        pieces.push(before);
        pieces.push(*value);
        rest = after;
    }
    if rest.contains('\u{1}') || rest.contains("\\u0001") {
        return Err("record shell has a slot without an embedded value".into());
    }
    pieces.push(rest);
    Ok(pieces)
}
/// An evidence frame as the journal holds it, for writing and for reading:
/// the frame without what the state it is applied to already says. The
/// identity is left out when it is the configured one (anything else is
/// refused when the frame is applied), the wall time when it equals the
/// receive time, the venue time when there is none.
#[derive(Serialize, Deserialize)]
struct JournalFrame<'a> {
    run_id: std::borrow::Cow<'a, str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<std::borrow::Cow<'a, crate::joint::controller::Identity>>,
    source: std::borrow::Cow<'a, str>,
    epoch: u64,
    sequence: u64,
    receive_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wall_time_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exchange_time_ns: Option<u64>,
    evidence_hash: std::borrow::Cow<'a, str>,
    facts: std::borrow::Cow<'a, [crate::input::Fact]>,
}
impl<'a> JournalFrame<'a> {
    fn of(state: Option<&State>, frame: &'a crate::input::Frame) -> Self {
        use std::borrow::Cow;
        let crate::input::Frame {
            run_id, identity, source, epoch, sequence, receive_ns, wall_time_ns, exchange_time_ns, evidence_hash, facts,
        } = frame;
        let configured = state.is_some_and(|state| *identity == state.config.contract.identity);
        Self {
            run_id: Cow::Borrowed(run_id),
            identity: (!configured).then_some(Cow::Borrowed(identity)),
            source: Cow::Borrowed(source),
            epoch: *epoch,
            sequence: *sequence,
            receive_ns: *receive_ns,
            wall_time_ns: (wall_time_ns != receive_ns).then_some(*wall_time_ns),
            exchange_time_ns: *exchange_time_ns,
            evidence_hash: Cow::Borrowed(evidence_hash),
            facts: Cow::Borrowed(facts),
        }
    }
    /// The frame, given the state its record was applied to.
    fn restore(self, state: Option<&State>) -> Result<crate::input::Frame> {
        let Self {
            run_id, identity, source, epoch, sequence, receive_ns, wall_time_ns, exchange_time_ns, evidence_hash, facts,
        } = self;
        Ok(crate::input::Frame {
            run_id: run_id.into_owned(),
            identity: match identity {
                Some(identity) => identity.into_owned(),
                None => state.ok_or("core journal missing initialization")?.config.contract.identity.clone(),
            },
            source: source.into_owned(),
            epoch,
            sequence,
            receive_ns,
            wall_time_ns: wall_time_ns.unwrap_or(receive_ns),
            exchange_time_ns,
            evidence_hash: evidence_hash.into_owned(),
            facts: facts.into_owned(),
        })
    }
}
/// An evidence record as it is read: the event with its frame in journal
/// form. No other embedded value occurs in the two evidence variants.
type JournaledEvidence = EventOf<
    serde::de::IgnoredAny, serde::de::IgnoredAny, serde::de::IgnoredAny, serde::de::IgnoredAny, JournalFrame<'static>,
>;
/// The tag of `shell` in a record.
fn record_tag(shell: &ShellEvent) -> Result<String> {
    let text = serde_json::to_string(shell).map_err(|e| e.to_string())?;
    Ok(text.split('"').nth(1).ok_or("event without a tag")?.to_owned())
}
/// Whether `payload` is an evidence record: its tag is one of the two the
/// evidence variants serialize under.
fn evidence_record(payload: &serde_json::Value) -> bool {
    static TAGS: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        [
            EventOf::EvidenceFrame(Slot(0)),
            EventOf::EvidenceApplied { frame: Slot(0), applied_ns: 0, public_transport: false },
        ]
        .iter()
        .filter_map(|shell| record_tag(shell).ok())
        .collect()
    });
    payload.as_object().is_some_and(|object| {
        object.len() == 1 && object.keys().next().is_some_and(|tag| TAGS.contains(tag))
    })
}
/// A record read from the journal, before the state it was applied to
/// restores what its frame leaves out.
enum Journaled {
    Event(Event),
    Evidence(JournaledEvidence),
}
impl Journaled {
    fn decode(payload: serde_json::Value) -> Result<Self> {
        if evidence_record(&payload) {
            serde_json::from_value(payload).map(Self::Evidence).map_err(|e| e.to_string())
        } else {
            serde_json::from_value(payload).map(Self::Event).map_err(|e| e.to_string())
        }
    }
    /// The frame's identity was left out: the event depends on the
    /// identity configured in the state it is restored under.
    fn identity_elided(&self) -> bool {
        match self {
            Self::Evidence(EventOf::EvidenceFrame(frame) | EventOf::EvidenceApplied { frame, .. }) => {
                frame.identity.is_none()
            }
            _ => false,
        }
    }
    fn restore(self, state: Option<&State>) -> Result<Event> {
        match self {
            Self::Event(event) => Ok(event),
            Self::Evidence(EventOf::EvidenceFrame(frame)) => Ok(Event::EvidenceFrame(Arc::new(frame.restore(state)?))),
            Self::Evidence(EventOf::EvidenceApplied { frame, applied_ns, public_transport }) => {
                Ok(Event::EvidenceApplied { frame: Arc::new(frame.restore(state)?), applied_ns, public_transport })
            }
            Self::Evidence(_) => Err("evidence record holds another event".into()),
        }
    }
}
/// Inverse of `wire`, given the state the event was applied to.
fn unwire(state: Option<&State>, payload: serde_json::Value) -> Result<Event> {
    Journaled::decode(payload)?.restore(state)
}

/// Process-local reuse of decoded events. The reader must validate every frame
/// before consulting this cache, and each consumer applies events independently.
#[derive(Default)]
pub struct DecodedWalEvents(Mutex<DecodedWalWindow>);

#[derive(Default)]
struct DecodedWalWindow {
    frames: HashMap<[u8; 32], DecodedWalFrame>,
    order: VecDeque<[u8; 32]>,
    wire_bytes: usize,
}

struct DecodedWalFrame {
    sequence: u64,
    previous_hash: [u8; 32],
    identity: Option<crate::joint::controller::Identity>,
    event: Arc<Event>,
    wire_bytes: usize,
}

impl DecodedWalEvents {
    fn lookup(&self, state: Option<&State>, hash: [u8; 32]) -> Option<(u64, [u8; 32], Arc<Event>)> {
        let window = self.0.lock().ok()?;
        let frame = window.frames.get(&hash)?;
        if let Some(identity) = &frame.identity
            && state.map(|state| &state.config.contract.identity) != Some(identity)
        {
            return None;
        }
        Some((frame.sequence, frame.previous_hash, Arc::clone(&frame.event)))
    }

    fn decode(&self, state: Option<&State>, record: &mut crate::journal::Record, wire_bytes: usize) -> Result<Arc<Event>> {
        const MAXIMUM_WIRE_BYTES: usize = 4 * 1024 * 1024;
        const MAXIMUM_FRAMES: usize = 4096;
        let payload = std::mem::take(&mut record.payload);
        if wire_bytes > MAXIMUM_WIRE_BYTES || wire_bytes == 0 {
            return unwire(state, payload).map(Arc::new);
        }
        let key = record.frame_hash;
        // A frame decoded before under the same configured identity (or
        // under none, when its record carries its own) is the same event.
        let configured = state.map(|state| &state.config.contract.identity);
        if let Ok(window) = self.0.lock()
            && let Some(frame) = window.frames.get(&key)
            && frame.identity.as_ref().is_none_or(|identity| Some(identity) == configured)
        {
            return Ok(Arc::clone(&frame.event));
        }
        let journaled = Journaled::decode(payload)?;
        let identity = if journaled.identity_elided() {
            Some(configured.ok_or("core journal missing initialization")?)
        } else {
            None
        };
        let event = Arc::new(journaled.restore(state)?);
        let Ok(mut window) = self.0.lock() else {
            return Ok(event);
        };
        if window.frames.contains_key(&key) {
            return Ok(event);
        }
        while window.frames.len() >= MAXIMUM_FRAMES || window.wire_bytes + wire_bytes > MAXIMUM_WIRE_BYTES {
            let oldest = window.order.pop_front().expect("nonempty decoded WAL window");
            let removed = window.frames.remove(&oldest).expect("decoded WAL frame is indexed");
            window.wire_bytes -= removed.wire_bytes;
        }
        window.order.push_back(key);
        window.wire_bytes += wire_bytes;
        window.frames.insert(key, DecodedWalFrame {
            sequence: record.sequence,
            previous_hash: record.previous_hash,
            identity: identity.cloned(),
            event: Arc::clone(&event),
            wire_bytes,
        });
        Ok(event)
    }
}

/// The queue positions (ask, bid) a reference's queue service law is solved
/// to: the touch's (`touch`: the displayed lots of the best level or the
/// next, and the largest own order behind them), and on each side at least
/// the deepest the live decision asked of the law it replaces (`requested`,
/// `QueueServiceLaw::requested_positions`).
fn queue_position_limits(touch: [i64; 2], requested: Option<[i64; 2]>) -> [i64; 2] {
    let requested = requested.unwrap_or([0, 0]);
    [touch[0].max(requested[0]), touch[1].max(requested[1])]
}

#[cfg(test)]
mod queue_position_limit_tests {
    use super::queue_position_limits;

    /// #689 review B1: the positions the live decision registered on the
    /// law in force survive its replacement: the new law is solved at least
    /// as deep on each side, and no deeper than the touch where nothing was
    /// asked.
    #[test]
    fn a_replaced_law_keeps_the_positions_asked_of_it() {
        assert_eq!(queue_position_limits([120, 80], None), [120, 80]);
        assert_eq!(queue_position_limits([120, 80], Some([0, 0])), [120, 80]);
        // The ask side was asked deeper than the new touch, the bid not.
        assert_eq!(queue_position_limits([120, 80], Some([450, 60])), [450, 80]);
        assert_eq!(queue_position_limits([120, 80], Some([450, 900])), [450, 900]);
    }
}

#[cfg(test)]
mod decoded_wal_tests {
    use super::*;

    #[test]
    fn cached_wal_read_reuses_event_and_still_checks_chain() -> Result<()> {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map_err(|error| error.to_string())?.as_nanos();
        let path = std::env::temp_dir().join(format!("mm-cached-wal-{}-{unique}", std::process::id()));
        let result = (|| {
            let limit = 4096;
            let previous = [7; 32];
            let mut journal = Journal::create_at(&path, limit, 2, previous)?;
            journal.append(&serde_json::json!({"MarketRecovered": {"now_ns": 10}}))?;
            drop(journal);
            let cache = DecodedWalEvents::default();
            let mut reader = Journal::reader(&path, limit)?;
            let (mut record, miss) = reader.next_cached(|hash| cache.lookup(None, hash))
                .ok_or("missing uncached record")??;
            assert!(miss.is_none());
            let event = cache.decode(None, &mut record, reader.frame_payload_bytes())?;
            assert!(record.payload.is_null());
            let mut reader = Journal::reader(&path, limit)?;
            let (hit, cached) = reader.next_cached(|hash| cache.lookup(None, hash))
                .ok_or("missing cached record")??;
            assert_eq!(hit.sequence, record.sequence);
            assert_eq!(hit.previous_hash, previous);
            assert_eq!(hit.frame_hash, record.frame_hash);
            assert!(hit.payload.is_null());
            assert!(Arc::ptr_eq(&event, &cached.ok_or("cache miss")?));
            let mut reader = Journal::reader(&path, limit)?;
            assert_eq!(
                reader.next_cached(|hash| {
                    cache.lookup(None, hash).map(|(sequence, _, event)| (sequence, [0; 32], event))
                }).ok_or("missing cache chain check")?.unwrap_err(),
                "journal chain failure",
            );
            Ok(())
        })();
        let _ = std::fs::remove_file(path);
        result
    }

    #[test]
    fn decoded_frames_are_shared_and_evicted_by_wire_budget() -> Result<()> {
        let cache = DecodedWalEvents::default();
        let frame = |digest, now_ns| crate::journal::Record {
            sequence: 2,
            previous_hash: [1; 32],
            payload: serde_json::json!({"MarketRecovered": {"now_ns": now_ns}}),
            frame_hash: [digest; 32],
        };
        let bytes = 3 * 1024 * 1024;
        let decoded = cache.decode(None, &mut frame(2, 10), bytes)?;
        assert!(Arc::ptr_eq(&decoded, &cache.decode(None, &mut frame(2, 10), bytes)?));
        let other = cache.decode(None, &mut frame(3, 20), bytes)?;
        assert!(matches!(other.as_ref(), Event::MarketRecovered { now_ns: 20 }));
        assert!(!Arc::ptr_eq(&decoded, &cache.decode(None, &mut frame(2, 10), bytes)?));
        Ok(())
    }
}
pub fn model_publication_cuts(model: &Model) -> Vec<&crate::control::model::Watermark> {
    let mut cuts = vec![&model.built_through, &model.market.trained_through, &model.execution.evidence.through];
    if let Some(qualification) = &model.market.qualification {
        cuts.push(&qualification.scored_through);
    }
    if let Some(initialization) = &model.market.memory_initialization {
        cuts.push(&initialization.through);
    }
    if let Some(bound) = &model.market.memory_initialization_bound {
        cuts.push(&bound.through);
    }
    cuts
}

pub fn snapshot_publication_cuts(snapshot: &ControlSnapshot) -> Vec<&crate::control::model::Watermark> {
    let mut cuts = vec![&snapshot.evidence_through];
    if let Some(transport) = &snapshot.transport {
        cuts.push(&transport.evidence_through);
    }
    for continuation in std::iter::once(snapshot.continuation.as_ref())
        .chain(snapshot.transport.iter().map(|transport| transport.continuation.as_ref()))
    {
        cuts.extend(continuation.official_mark_risk.iter().map(|risk| &risk.through));
        cuts.extend(continuation.terminal_exit.iter().map(|exit| &exit.scope.through));
        cuts.extend(continuation.funding_evidence.iter().map(|funding| &funding.through));
    }
    cuts
}

/// Every publication evidence watermark validated against Core WAL history.
fn publication_cuts(event: &Event) -> Vec<&crate::control::model::Watermark> {
    match event {
        Event::InstallModel { model, .. } => model_publication_cuts(model),
        Event::InstallControl { snapshot, .. } => snapshot_publication_cuts(snapshot),
        Event::SwitchModel { model, snapshot, .. } => {
            let mut cuts = model_publication_cuts(model);
            if let Some(snapshot) = snapshot {
                cuts.extend(snapshot_publication_cuts(snapshot));
            }
            cuts
        }
        _ => Vec::new(),
    }
}

fn publication_verification(event: &Event) -> bool {
    match event {
        Event::InstallModel { cuts_verified, .. }
        | Event::InstallControl { cuts_verified, .. }
        | Event::SwitchModel { cuts_verified, .. } => *cuts_verified,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarketCutReceipt {
    trained_through: crate::control::model::Watermark,
    scored_through: Option<crate::control::model::Watermark>,
}

impl MarketCutReceipt {
    fn from_model(model: &Model) -> Self {
        Self {
            trained_through: model.market.trained_through.clone(),
            scored_through: model.market.qualification.as_ref()
                .map(|proof| proof.scored_through.clone()),
        }
    }

    fn cuts(&self) -> impl Iterator<Item = &crate::control::model::Watermark> {
        std::iter::once(&self.trained_through).chain(self.scored_through.iter())
    }

    fn matches_model(&self, model: &Model) -> bool {
        self.trained_through == model.market.trained_through
            && self.scored_through.as_ref() == model.market.qualification.as_ref()
                .map(|proof| &proof.scored_through)
    }
}


/// Only installations committed by a writer that verified the named cuts
/// carry provenance forward across a checkpoint or WAL reclamation.
fn installed_publication_cuts(state: &State) -> impl Iterator<Item = &crate::control::model::Watermark> {
    state.model.iter().filter(|_| state.model_cuts_verified)
        .flat_map(|model| model_publication_cuts(model))
        .chain(state.control.iter().filter(|_| state.control_cuts_verified)
            .flat_map(|snapshot| snapshot_publication_cuts(snapshot)))
        .chain(state.market_cut_receipt.iter().flat_map(MarketCutReceipt::cuts))
        .chain(state.previous_market_cut_receipt.iter().flat_map(MarketCutReceipt::cuts))
}

fn installed_publication_hashes(state: &State) -> Result<BTreeMap<u64, [u8; 32]>> {
    if let (Some(receipt), Some(model)) = (&state.market_cut_receipt, &state.model)
        && state.model_cuts_verified
        && !receipt.matches_model(model)
    {
        return Err("verified market cut receipt differs from the installed model".into());
    }
    let mut cuts = BTreeMap::new();
    for cut in installed_publication_cuts(state) {
        cut.validate()?;
        let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid publication chain hash")?;
        record_publication_cut(&mut cuts, cut.sequence, hash)?;
    }
    Ok(cuts)
}

/// Verify requested older cuts against a suffix ending at a trusted cut.
fn verify_retained_cuts(
    path: &Path,
    max_record: usize,
    segments: (u64, u64),
    anchor: (u64, [u8; 32]),
    cuts: &PublicationHashes,
    cancelled: &AtomicBool,
) -> Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("publication WAL verification superseded".into());
    }
    let reader = Journal::reader_for_verification(path, max_record, segments)?;
    verify_cut_chain(reader, anchor, cuts, cancelled)
}

fn verify_cut_chain(
    mut reader: crate::journal::RecordReader,
    anchor: (u64, [u8; 32]),
    cuts: &PublicationHashes,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut unmatched = cuts.iter().peekable();
    while !cancelled.load(Ordering::Relaxed) && let Some(record) = reader.next_cut() {
        let (sequence, hash) = record?;
        if let Some((&expected, expected_hash)) = unmatched.peek().copied()
            && sequence >= expected
        {
            if sequence != expected || &hash != expected_hash {
                return Err("publication cut is outside the verified durable Core WAL".into());
            }
            let _ = unmatched.next();
        }
        if sequence == anchor.0 {
            if hash == anchor.1 && unmatched.peek().is_none() {
                return Ok(());
            }
            break;
        }
    }
    Err("publication cut is outside the verified durable Core WAL".into())
}

fn record_publication_cut(cuts: &mut BTreeMap<u64, [u8; 32]>, sequence: u64, hash: [u8; 32]) -> Result<()> {
    if cuts.insert(sequence, hash).is_some_and(|previous| previous != hash) {
        return Err("publication contains conflicting Core WAL hashes".into());
    }
    Ok(())
}

fn recent_wal_cut(
    cuts: &VecDeque<(u64, u64, [u8; 32])>,
    sequence: u64,
) -> Option<&(u64, u64, [u8; 32])> {
    let offset = usize::try_from(sequence.checked_sub(cuts.front()?.0)?).ok()?;
    cuts.get(offset).filter(|(at, _, _)| *at == sequence)
}

fn installation_memory_watermark(event: &Event) -> Option<(&crate::control::model::Watermark, Option<u64>)> {
    let Event::InstallModel { model, memory_cut, .. } = event else { return None };
    model.market.memory_initialization.as_ref().map(|initial| &initial.through)
        .or_else(|| model.market.memory_initialization_bound.as_ref().map(|bound| &bound.through))
        .map(|through| (through, *memory_cut))
}

/// Deterministic replay of journal records from genesis or a verified checkpoint.
struct Replay {
    /// Checkpoint sequence and chain hash.
    base: Option<(u64, [u8; 32])>,
    state: Option<Arc<State>>,
    expected: u64,
    linked: bool,
    replayed: u64,
    mismatch: Option<String>,
    recent_cuts: VecDeque<(u64, u64, [u8; 32])>,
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
            recent_cuts: VecDeque::new(),
        }
    }
    fn from(mut checkpoint: crate::checkpoint::Checkpoint) -> Result<Self> {
        let hash = checkpoint.chain_hash()?;
        let sequence = checkpoint.header.sequence;
        checkpoint.state.requests.budget.validate_restored()?;
        // Runtime lookup indexes are deliberately absent from serialization.
        // Rebuild and verify them once before any restored value is queried.
        checkpoint.state.pending_command_index();
        checkpoint.state.active_order_ids();
        checkpoint.state.unsettled_terminal_ids();
        if let Some(model) = &checkpoint.state.model {
            model.validate()?;
            checkpoint.state.check_model_contract(model)?;
        }
        if let Some(control) = &checkpoint.state.control {
            // Structural identity only. Whether the snapshot still applies at
            // a later cut (its Funding domain, account lattice) is checked at
            // every use; a checkpoint taken after it stopped applying is valid.
            checkpoint.state.check_control_contract(control)?;
            checkpoint.state.model.as_deref().ok_or("control snapshot without an installed model")?;
        }
        Self::anchored(checkpoint.state, (sequence, hash))
    }
    fn anchored(state: State, base: (u64, [u8; 32])) -> Result<Self> {
        let mut replay = Self::scratch();
        replay.expected = base.0.checked_add(1).ok_or("journal sequence overflow")?;
        replay.base = Some(base);
        replay.linked = false;
        if installed_publication_hashes(&state)?.keys().any(|sequence| *sequence >= base.0) {
            return Err("checkpoint publication cut does not precede its Core WAL boundary".into());
        }
        replay.recent_cuts.push_back((base.0, state.sequence, base.1));
        replay.state = Some(Arc::new(state));
        Ok(replay)
    }
    fn refuse(&mut self, reason: String) -> String {
        if self.base.is_some() {
            self.mismatch = Some(reason.clone());
        }
        reason
    }
    /// Apply a record after the checkpoint.
    fn visit(&mut self, record: &crate::journal::Record) -> Result<()> {
        if self.covers(record.sequence) {
            return Ok(());
        }
        self.validate_next(record)?;
        let event = unwire(self.state.as_deref(), record.payload.clone()).map_err(|e| self.refuse(e))?;
        self.apply_decoded(record, &event, None)
    }
    fn covers(&self, sequence: u64) -> bool {
        self.base.is_some_and(|(base, _)| sequence <= base)
    }
    fn validate_next(&mut self, record: &crate::journal::Record) -> Result<()> {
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
                "core journal record {} missing (reclaimed without a covering checkpoint)",
                self.expected
            )));
        }
        Ok(())
    }
    fn visit_observed<F>(
        &mut self,
        mut record: crate::journal::Record,
        cached: Option<&Event>,
        reader: &crate::journal::RecordReader,
        decoded_events: Option<&DecodedWalEvents>,
        observes: &impl Fn(&Event) -> bool,
        visit: &mut F,
    ) -> Result<()>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        self.validate_next(&record)?;
        let shared;
        let owned;
        let event = if let Some(cached) = cached {
            cached
        } else if let Some(cache) = decoded_events {
            shared = cache.decode(self.state.as_deref(), &mut record, reader.frame_payload_bytes())
                .map_err(|e| self.refuse(e))?;
            shared.as_ref()
        } else {
            owned = unwire(self.state.as_deref(), std::mem::take(&mut record.payload))
                .map_err(|e| self.refuse(e))?;
            &owned
        };
        let before = if observes(event) { self.state.clone() } else { None };
        self.apply_decoded(&record, event, before.as_deref())?;
        if let Some(before) = before.as_ref() {
            let after = self
                .state
                .as_ref()
                .ok_or("core journal missing initialization")?;
            visit(
                record.sequence,
                reader.head().1,
                reader.read_position(),
                before,
                event,
                after,
            )?;
        }
        Ok(())
    }
    fn apply_decoded(
        &mut self,
        record: &crate::journal::Record,
        event: &Event,
        observed_before: Option<&State>,
    ) -> Result<()> {
        let result = (|| {
            let cuts = publication_cuts(event);
            if publication_verification(event) {
                let known = self.state.as_deref().map(installed_publication_hashes)
                    .transpose()?.unwrap_or_default();
                let mut claimed = BTreeMap::new();
                for cut in cuts {
                    cut.validate()?;
                    let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid publication chain hash")?;
                    if cut.sequence >= record.sequence {
                        return Err("publication cut is not an exact cut of the preceding Core WAL".into());
                    }
                    record_publication_cut(&mut claimed, cut.sequence, hash)?;
                    let recent = recent_wal_cut(&self.recent_cuts, cut.sequence).map(|(_, _, hash)| hash);
                    if let Some(actual) = recent.or_else(|| known.get(&cut.sequence)) {
                        if *actual != hash {
                            return Err("publication cut has a different Core WAL hash".into());
                        }
                    }
                }
                // The authenticated installation record is the receipt of
                // the writer's durable-cut validation. Old source records
                // may have been reclaimed before this replay began.
            }
            if publication_verification(event)
                && let Some((through, memory_cut)) = installation_memory_watermark(event)
            {
                let actual = recent_wal_cut(&self.recent_cuts, through.sequence)
                    .map(|(_, state_sequence, _)| *state_sequence);
                if memory_cut.is_none() || actual.is_some_and(|value| memory_cut != Some(value)) {
                    return Err("memory installation cut differs from its Core WAL state".into());
                }
            }
            match (&mut self.state, event) {
                (
                    None,
                    Event::Initialize {
                        state_version,
                        config,
                    },
                ) => {
                    if *state_version != STATE_VERSION {
                        return Err(format!(
                            "core journal state version {state_version}; expected {STATE_VERSION}"
                        ));
                    }
                    self.state = Some(Arc::new(State::new((**config).clone())?))
                }
                (Some(state), event) => {
                    let state = Arc::make_mut(state);
                    let projecting = state.operating_opening.is_some()
                        && state.operating_ledger.closing.is_none();
                    let owned_before = (projecting && observed_before.is_none()).then(|| state.clone());
                    state.apply_committed(event)?;
                    if matches!(event, Event::Reconciliation(_)) {
                        state.bind_operating_boundary(record.sequence, record.frame_hash);
                    }
                    if projecting && let Some(before) = observed_before.or(owned_before.as_ref()) {
                        state.record_operating_bookings(record.sequence, before, event);
                    }
                }
                _ => return Err("core journal missing initialization".to_string()),
            }
            Ok(())
        })();
        result.map_err(|e| self.refuse(e))?;
        self.expected += 1;
        self.replayed += 1;
        if let Some(state) = &self.state {
            if self.recent_cuts.len() == Engine::APPENDED_CUTS {
                self.recent_cuts.pop_front();
            }
            self.recent_cuts.push_back((record.sequence, state.sequence, record.frame_hash));
        }
        Ok(())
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
            Arc::try_unwrap(state).unwrap_or_else(|shared| (*shared).clone()),
            ResumeOrigin {
                checkpoint: self.base.map(|b| b.0),
                replayed: self.replayed,
                ..ResumeOrigin::default()
            },
        ))
    }
}
/// The Core state at its own cut of the committed chain, for a consumer off
/// the event thread. It advances by exactly the next record: it takes the
/// writer's state after that record when the writer hands it over, or
/// applies the record from the durable WAL the way a restart's replay does,
/// so its state at a cut is the writer's state there and no record is
/// taken twice or skipped.
pub struct Follower {
    replay: Replay,
    cut: (u64, [u8; 32]),
    /// Where the last WAL read ended and the record it ended after. Records
    /// adopted since are skipped by their frame links from there, not read
    /// again from the first retained frame.
    position: Option<(crate::journal::ReadPosition, (u64, [u8; 32]))>,
}
impl Follower {
    /// Start from the writer's state at `cut`.
    pub fn at(state: Arc<State>, cut: (u64, [u8; 32])) -> Result<Self> {
        Ok(Self { replay: Replay::anchored(Arc::unwrap_or_clone(state), cut)?, cut, position: None })
    }
    /// The last record applied and its chain hash.
    pub fn cut(&self) -> (u64, [u8; 32]) {
        self.cut
    }
    /// The Core state at `cut`.
    pub fn state(&self) -> Result<&Arc<State>> {
        self.replay.state.as_ref().ok_or_else(|| "follower holds no Core state".into())
    }
    /// Take the writer's own state after the committed record `sequence`,
    /// whose frame hash is `hash`, if that record is the next one, and
    /// return the state before it. None: an earlier record is already
    /// applied, and a later one waits for those between (`read_through`).
    /// Nothing is applied a second time and no state is copied; the
    /// follower shares the writer's state until either moves on.
    pub fn adopt(&mut self, sequence: u64, hash: [u8; 32], after: Arc<State>) -> Option<Arc<State>> {
        if Some(sequence) != self.cut.0.checked_add(1) {
            return None;
        }
        let replay = &mut self.replay;
        if replay.recent_cuts.len() == Engine::APPENDED_CUTS {
            replay.recent_cuts.pop_front();
        }
        replay.recent_cuts.push_back((sequence, after.sequence, hash));
        replay.expected = sequence + 1;
        replay.replayed += 1;
        // The writer appended this record to the follower's own cut.
        replay.linked = true;
        self.cut = (sequence, hash);
        replay.state.replace(after)
    }
    /// Apply the durable records after `cut` through `through` from the WAL
    /// at `path`, visiting each. The follower stands at the last record it
    /// applied, also when a later one is not on disk yet or no longer
    /// retained (an error: the caller reads again or starts elsewhere).
    pub fn read_through<F>(
        &mut self,
        path: &Path,
        max_record: usize,
        through: u64,
        decoded_events: &DecodedWalEvents,
        mut visit: F,
    ) -> Result<()>
    where
        F: FnMut(u64, [u8; 32], &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        if through <= self.cut.0 {
            return Ok(());
        }
        // Read-only: an incomplete final frame of the live writer ends the
        // iteration and the file is left as it is. From where the last read
        // ended (or, the first time, from the first retained frame) the
        // frames up to the follower's cut are passed by their links: the
        // records adopted since that read, each read once.
        // A bookmark whose record was reclaimed since (the learning
        // checkpoint may pass it while records are adopted) is not an
        // error: the follower's own cut is still retained, so the frames up
        // to it are read from the first retained one, as on the first read.
        let bookmarked = self.position.and_then(|(position, cut)| {
            Journal::reader_after_position_with_policy(path, max_record, TailPolicy::RepairTorn, position, cut).ok()
        });
        let mut reader = match bookmarked {
            Some(reader) => reader,
            None => Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?,
        };
        while reader.head().0 <= self.cut.0 {
            match reader.next_cut() {
                Some(Ok(_)) => {}
                Some(Err(reason)) => return Err(reason),
                None => break,
            }
        }
        // The chain at the follower's cut is the one it stands on.
        if reader.head() != (self.cut.0 + 1, self.cut.1) {
            return Err("follower cut is not retained in the Core WAL".into());
        }
        self.position = Some((reader.read_position(), self.cut));
        while let Some(row) = reader.next_cached(|hash| decoded_events.lookup(self.replay.state.as_deref(), hash)) {
            let (row, cached) = row?;
            if row.sequence <= self.cut.0 {
                continue;
            }
            if row.sequence > through {
                break;
            }
            let sequence = row.sequence;
            let mut visited = Ok(());
            self.replay.visit_observed(
                row, cached.as_deref(), &reader, Some(decoded_events), &|_| true,
                &mut |sequence, hash, _, before: &Arc<State>, event: &Event, after: &Arc<State>| {
                    // The record is applied: the visitor's refusal is the
                    // consumer's, reported after the cut has moved with it.
                    visited = visit(sequence, hash, before, event, after);
                    Ok(())
                },
            )?;
            self.cut = (sequence, reader.head().1);
            self.position = Some((reader.read_position(), self.cut));
            visited?;
            if sequence == through {
                return Ok(());
            }
        }
        Err(format!("committed history through record {through} is not on disk yet or no longer retained"))
    }
}
impl Engine {
    fn assemble(
        state: State,
        journal: Journal,
        path: &Path,
        restored_checkpoint: Option<u64>,
    ) -> Self {
        let (next, hash) = journal.head();
        let mut appended = std::collections::VecDeque::new();
        if next > 1 && journal.durable_head() == (next, hash) {
            appended.push_back((next - 1, state.sequence, hash));
        }
        let pending_close = state.operating_ledger.closing.as_ref()
            .and_then(|close| close.wal_anchor.as_ref())
            .filter(|anchor| restored_checkpoint.is_none_or(|sequence| sequence < anchor.sequence));
        let since = (
            pending_close.map_or(next, |anchor| anchor.sequence),
            journal.appended_bytes(),
        );
        Self {
            state: Arc::new(state),
            journal,
            group: false,
            path: path.to_path_buf(),
            checkpoints: None,
            verified: Vec::new(),
            since,
            taken_commands: 0,
            appended,
            publication_verification: None,
            verified_publication_cuts: BTreeMap::new(),
            observer: None,
            before_fact: None,
            checkpoint_requested: false,
        }
    }
    /// Recently appended records whose cut an in-process solve may still
    /// name: its result trails the head by the solve's own duration.
    pub const APPENDED_CUTS: usize = 1 << 17;

    /// Attach (or detach) the in-process learning observer.
    pub fn set_observer(&mut self, observer: Option<Box<dyn CommitObserver>>) {
        self.observer = observer;
    }
    /// The current state, shared: an immutable snapshot for background work.
    pub fn shared_state(&self) -> Arc<State> {
        Arc::clone(&self.state)
    }

    /// Last accepted WAL record, including records awaiting group commit.
    pub fn wal_sequence(&self) -> u64 {
        self.journal.head().0.saturating_sub(1)
    }

    /// The last record whose fsync completed.
    pub fn durable_sequence(&self) -> u64 {
        self.journal.durable_head().0.saturating_sub(1)
    }
    /// One more checkpoint interval of records (`every_bytes`, the most the
    /// WAL grows before the next chance to reclaim) would reach the budget
    /// at which a halt is latched: reclaim then goes before any consumer's
    /// claim on old segments.
    pub fn wal_reserve_at_stake(&self) -> bool {
        self.journal.risk_headroom_within(self.checkpoints.map_or(0, |policy| policy.every_bytes))
    }

    /// Latest durable Core boundary, including only fsync-completed records.
    pub fn committed_watermark(&self) -> (u64, String) {
        let (next, hash) = self.journal.durable_head();
        (next.saturating_sub(1), crate::journal::hex(&hash))
    }

    pub fn create(path: &Path, config: Config, max_record: usize) -> Result<Self> {
        let state = State::new(config.clone())?;
        let mut journal = Journal::create(path, max_record)?;
        journal.append(&Event::Initialize {
            state_version: STATE_VERSION,
            config: Box::new(config),
        })?;
        Ok(Self::assemble(state, journal, path, None))
    }

    /// Validate frame hashes and checkpoint bindings in one sequential pass.
    /// The state machine is never invoked on the journal payloads.
    pub fn verify_offline(path: &Path, max_record: usize) -> Result<ChainReport> {
        let candidates = crate::checkpoint::list(path)?;
        let mut anchors: BTreeMap<u64, Option<[u8; 32]>> = candidates
            .iter()
            .map(|(sequence, _)| (*sequence, None))
            .collect();
        let gap = crate::journal::gap(path)?;
        let mut reader = Journal::reader_with_policy(path, max_record, TailPolicy::RepairTorn)?;
        let (first, previous_hash) = reader.head();
        if first > 1 && let Some(anchor) = anchors.get_mut(&(first - 1)) {
            *anchor = Some(previous_hash);
        }
        let mut instrument = None;
        while let Some(record) = reader.next() {
            let record = record?;
            if record.sequence == 1 {
                let Event::Initialize {
                    state_version,
                    config,
                } = unwire(None, record.payload)?
                else {
                    return Err("missing Core initialization identity".into());
                };
                if state_version != STATE_VERSION {
                    return Err(format!(
                        "core journal state version {state_version}; expected {STATE_VERSION}"
                    ));
                }
                instrument = Some(config.contract.identity.instrument);
            }
            if let Some(anchor) = anchors.get_mut(&(record.sequence - 1)) {
                *anchor = Some(record.previous_hash);
            }
            if let Some(anchor) = anchors.get_mut(&record.sequence) {
                *anchor = Some(reader.head().1);
            }
        }
        let (next, hash) = reader.head();
        let mut checkpoints = Vec::with_capacity(candidates.len());
        for (sequence, checkpoint_path) in candidates {
            let result = crate::checkpoint::load_checked(&checkpoint_path)
                .map_err(|error| error.to_string())
                .and_then(|checkpoint| {
                    if anchors[&sequence] != Some(checkpoint.chain_hash()?) {
                        return Err(
                            "checkpoint anchor unavailable or inconsistent with retained WAL"
                                .into(),
                        );
                    }
                    let checkpoint_instrument = &checkpoint.state.config.contract.identity.instrument;
                    if let Some(instrument) = &instrument {
                        if checkpoint_instrument != instrument {
                            return Err("checkpoint belongs to another instrument".into());
                        }
                    } else {
                        // A checkpoint-anchored continuation can start after
                        // Initialize. Verify its authority against the WAL
                        // before using its instrument identity.
                        Self::recovery_reader(path, max_record, TailPolicy::RepairTorn, Some(&checkpoint))?;
                        instrument = Some(checkpoint_instrument.clone());
                    }
                    Ok(())
                });
            checkpoints.push((checkpoint_path, result));
        }
        let instrument = instrument.ok_or("missing Core initialization or checkpoint identity")?;
        Ok(ChainReport {
            head_sequence: next - 1,
            head_sha256: crate::journal::hex(&hash),
            instrument,
            gap,
            torn_tail: reader.torn().cloned(),
            checkpoints,
        })
    }
    /// Write kernel checkpoints under `policy` (None: never).
    pub fn set_checkpoint_policy(&mut self, policy: Option<CheckpointPolicy>) -> Result<()> {
        if let Some(policy) = &policy {
            policy.validate()?;
        }
        self.checkpoints = policy;
        Ok(())
    }
    /// Checkpoint at the next opportunity: in-process learning made a
    /// decision (a fitted law) that should not wait for the record interval.
    pub fn request_checkpoint(&mut self) {
        self.checkpoint_requested = true;
    }
    /// A checkpoint interval has passed.
    pub fn checkpoint_due(&self) -> bool {
        self.checkpoints.is_some_and(|policy| {
            let (next, _) = self.journal.head();
            self.checkpoint_requested || self.operating_close_checkpoint_due() || next.saturating_sub(self.since.0) >= policy.every_records
                || self.journal.appended_bytes().saturating_sub(self.since.1) >= policy.every_bytes
        })
    }
    /// The closing cut's checkpoint is written once the account health of
    /// the cut's own account read has been applied, so the checkpoint
    /// carries the venue equity item; a health read at or after the cut
    /// that did not supply it leaves the item Unknown.
    fn operating_close_checkpoint_due(&self) -> bool {
        self.state.operating_ledger.closing.as_ref()
            .filter(|close| close.venue.equity.is_some()
                || self.state.health.as_ref().is_some_and(|health| health.observed_ns >= close.completed_ns))
            .and_then(|close| close.wal_anchor.as_ref())
            .is_some_and(|anchor| anchor.sequence >= self.since.0)
    }
    /// These checkpoints must proceed even while routine maintenance holds its slot.
    pub fn checkpoint_requires_priority(&self) -> bool {
        // From the point where consumers' claims on old segments yield: the
        // checkpoint that reclaims them does not wait for a maintenance slot.
        self.operating_close_checkpoint_due() || self.wal_reserve_at_stake()
    }
    /// The single writer's part of starting a checkpoint: every accepted
    /// record is made durable and the state at the chain head is shared.
    /// Encoding and writing it (`CheckpointWork::write`)
    /// can then run on another thread while the writer goes on; the writer
    /// completes it with `checkpoint_finish_through` or `checkpoint_failed`. One
    /// checkpoint at a time: the caller begins the next only after it has
    /// finished or failed this one.
    pub fn checkpoint_begin(&mut self) -> Result<CheckpointWork> {
        self.journal.commit()?;
        let (next, hash) = self.journal.head();
        // A failed attempt waits one interval before the next.
        self.since = (next, self.journal.appended_bytes());
        self.checkpoint_requested = false;
        let sequence = next.checked_sub(1).ok_or("empty core journal")?;
        // This engine holds the writer lock: no checkpoint of its own is in
        // progress, and an offline writer's temporary file is locked.
        let removed_temporaries = crate::checkpoint::remove_stale_temporaries(&self.path)?;
        Ok(CheckpointWork {
            state: self.state.clone(),
            sequence,
            hash,
            wal_position: self.journal.committed_position()?,
            journal: self.path.clone(),
            maximum_bytes: self.checkpoints.map(|policy| policy.maximum_bytes),
            retained: self.verified.iter().rev().filter(|checkpoint| checkpoint.sequence != sequence)
                .take(self.checkpoints.map_or(0, |policy| policy.retained.saturating_sub(1))).cloned().collect(),
            removed_temporaries,
        })
    }
    /// After `CheckpointWork::write` failed: the bytes of whatever it left
    /// are accounted for; nothing else changes.
    pub fn checkpoint_failed(&mut self) -> Result<()> {
        self.update_companion_bytes()
    }
    /// Complete the checkpoint and retain WAL records required by the
    /// oldest remaining checkpoint and the slowest durable consumer.
    pub fn checkpoint_finish_through(
        &mut self,
        file: CheckpointFile,
        reclaim_through: u64,
    ) -> Result<CheckpointReport> {
        let CheckpointFile {
            sequence,
            path,
            bytes,
            removed_temporaries,
            checked,
            checked_retained,
            archives,
        } = file;
        let retained = self.checkpoints.map(|p| p.retained);
        self.update_companion_bytes()?;
        let verified = VerifiedCheckpoint {
            sequence,
            path: path.clone(),
            checked: Some(checked),
        };
        self.open_verified_checkpoint(&verified, true)?;
        archives.install(Arc::make_mut(&mut self.state));
        // Without a policy (a manual call) nothing is retired: only a
        // configured retention may end the full-replay path.
        let Some(retained) = retained else {
            return Ok(CheckpointReport {
                sequence,
                path,
                bytes,
                removed: Vec::new(),
                reclaim_through: None,
                first_retained_sequence: self.journal.first_retained_sequence(),
                retained_sealed_segments: self.journal.sealed_segments(),
                wal_budget_used_bytes: self.journal.used(),
                reclaimed: Vec::new(),
                removed_temporaries,
            });
        };
        let mut next_verified = self.verified.clone();
        next_verified.retain(|checkpoint| checkpoint.sequence != sequence);
        next_verified.push(verified);
        next_verified.sort_unstable_by_key(|checkpoint| checkpoint.sequence);
        let keep = next_verified.len().saturating_sub(retained);
        next_verified.drain(..keep);
        for checkpoint in next_verified.iter().filter(|checkpoint| checkpoint.sequence != sequence) {
            let checked = checkpoint.checked.is_some_and(|anchor|
                checked_retained.contains(&(checkpoint.sequence, anchor.stamp)));
            self.open_verified_checkpoint(checkpoint, checked)?;
        }
        let oldest_sequence = next_verified[0].sequence;
        let removed: Vec<PathBuf> = crate::checkpoint::list(&self.path)?
            .into_iter()
            .filter(|(s, _)| *s < oldest_sequence)
            .map(|(_, p)| p)
            .collect();
        crate::checkpoint::remove(&removed)?;
        self.verified = next_verified;
        self.update_companion_bytes()?;
        let mut limit = oldest_sequence.saturating_sub(1).min(reclaim_through);
        // Keep the original facts from the first missing financial projection
        // onward. A readable checkpoint can still contain an incomplete ledger.
        if let Some(gap) = self.state.operating_ledger.first_unprojected_sequence {
            limit = limit.min(gap.saturating_sub(1));
        }
        // The verifier opens one segment at a time. Reclaiming through its
        // first requested frame could unlink a file before it is opened.
        if let Some(job) = &self.publication_verification
            && !job.worker.is_finished()
            && let Some((&first, _)) = job.cuts.first_key_value()
        {
            limit = limit.min(first.saturating_sub(1));
        }
        let reclaim_through = (self.verified.len() >= retained).then_some(limit);
        let reclaimed = if let Some(limit) = reclaim_through {
            self.journal.reclaim_through(limit)
        } else {
            Ok(Vec::new())
        };
        let reclaimed = reclaimed?;
        Ok(CheckpointReport {
            sequence,
            path,
            bytes,
            removed,
            reclaim_through,
            first_retained_sequence: self.journal.first_retained_sequence(),
            retained_sealed_segments: self.journal.sealed_segments(),
            wal_budget_used_bytes: self.journal.used(),
            reclaimed,
            removed_temporaries,
        })
    }

    fn open_verified_checkpoint(
        &self,
        verified: &VerifiedCheckpoint,
        contents_checked: bool,
    ) -> Result<crate::journal::RecordReader> {
        // The checkpoint worker already decoded the complete written state.
        // Validate the same file and authenticate its WAL frame at retirement.
        if contents_checked && let Some(anchor) = verified.checked {
            let metadata = std::fs::metadata(&verified.path).map_err(|error| error.to_string())?;
            if crate::checkpoint::FileStamp::from_metadata(metadata) != anchor.stamp {
                return Err("verified checkpoint file changed before WAL retirement".into());
            }
            return Journal::reader_after_position(&self.path, self.journal.maximum_record_bytes(),
                anchor.position, (verified.sequence, anchor.hash));
        }
        let checkpoint = crate::checkpoint::load(&verified.path)?;
        if checkpoint.header.sequence != verified.sequence {
            return Err("retained checkpoint sequence changed".into());
        }
        let position = checkpoint.header.wal_position.ok_or("retained checkpoint lacks a WAL bookmark")?;
        Journal::reader_after_position(
            &self.path,
            self.journal.maximum_record_bytes(),
            position,
            (verified.sequence, checkpoint.chain_hash()?),
        )
    }

    /// Count this journal's checkpoint files against its byte budget.
    fn update_companion_bytes(&mut self) -> Result<()> {
        let bytes = crate::checkpoint::companion_bytes(&self.path)?;
        self.journal.set_companion_bytes(bytes);
        Ok(())
    }
    pub fn set_journal_segment_bytes(&mut self, limit: Option<u64>) -> Result<()> {
        self.journal.set_segment_bytes(limit)
    }
    /// See `Journal::fit_to_disk`.
    pub fn fit_journal_to_disk(&mut self, configured: u64) -> Result<()> {
        self.journal.fit_to_disk(configured)
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn retained_wal_bytes(&self) -> u64 {
        self.journal.retained_wal_bytes()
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
    /// Whether the event thread may go on after `event` without waiting for
    /// its fsync. These are facts: what the venue reported or this process
    /// observed has already happened, and the record only preserves it.
    /// The record is handed to the durability worker at once
    /// (`Durability::Submitted`); nothing is skipped.
    ///
    /// Durable-before-send is unchanged. Every write to the venue that can
    /// add risk waits for its own `Attempt`, staged after these records, to
    /// be fsynced, and that fsync covers them; a reduce, a service write,
    /// a plan, a halt and every change of authority are still synced where
    /// they are appended, which covers them too. A cancel is the one write
    /// that may precede their fsync, as it may precede its own audit: it
    /// removes risk, and its order was durable before it was ever sent.
    ///
    /// After a crash the tail that was not yet fsynced is missing exactly
    /// as if the process had stopped before reading those messages from
    /// its sockets: every attempted command is Unknown, the position is
    /// unconfirmed and `reconciliation_required` holds until the account,
    /// orders, trades and fees have been read back from the venue.
    pub fn recorded_behind(&self, event: &Event) -> bool {
        self.group
            && matches!(
                event,
                // Private stream and account-query evidence (fills, order
                // reports, balances) and what the Core derives from it.
                Event::EvidenceFrame(_)
                    | Event::EvidenceApplied { .. }
                    | Event::Fill { .. }
                    | Event::Cash { .. }
                    | Event::OrderClosed { .. }
                    | Event::Health(_)
                    | Event::Reconciliation(_)
                    // The outcome of a command already sent, or the
                    // retirement of one that was never sent.
                    | Event::Receipt(_)
                    | Event::ReceiptObserved { .. }
                    | Event::TransportResponse { .. }
                    | Event::OrderQueryResponse { .. }
                    | Event::Sent { .. }
                    | Event::Timeout { .. }
                    | Event::ExpireUnsent { .. }
                    | Event::WithdrawUnsent { .. }
            )
    }
    /// Whether `event` may be group-committed. Only observations qualify:
    /// public market evidence, derived feed health and read-only service
    /// bookkeeping. None of them is an external effect, and every external
    /// effect that can add risk is preceded by a durable record (`Attempt`,
    /// `ServiceAttempt`, ...) whose fsync covers all records before it.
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
                | Event::ReferenceTicker(_)
                | Event::BookSnapshot(_)
                | Event::BookDelta(_)
                | Event::HealthSystem { .. }
                | Event::CalibrationIndexBudget { .. } => true,
                // Account-query bookkeeping (recovery reads): reads cannot
                // change venue state, a restarted budget is not ready until
                // its windows roll over (`RequestBudget::after_restart`), and
                // a query worker is started only after its attempt is
                // durable (`service::AsyncReads::launch`). Every later send's
                // durable attempt, and every reconciliation, commits them
                // first. Throttles and deadman records stay durable at once.
                // Pings, public reads and connects, likewise: they cannot
                // change venue state either (about 70 fsyncs a second on
                // Tokyo were mostly these). Deadman, sweeps and listen keys
                // stay durable at once.
                Event::ServiceAttempt(attempt) => attempt.kind.reads_only(),
                Event::ServiceResponse { id, .. } | Event::ServiceResult { id, .. } => self
                    .state
                    .services
                    .get(id)
                    .is_some_and(|r| r.attempt.kind.reads_only()),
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
                            | Fact::ReferenceTicker(_)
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
            Event::Decision { .. } | Event::InstallModel { .. } | Event::InstallControl { .. }
            | Event::SwitchModel { .. } => {
                Class::Risk
            }
            // These remove decision rights and must commit when risk is refused.
            Event::RetireModel { .. } | Event::WithdrawControl { .. } => Class::Safety,
            Event::ClearTrip { reason, .. } if reason == WAL_BUDGET_HALT => Class::Risk,
            Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } if public(frame) => {
                Class::Routine
            }
            // A budget reduction can still stop allocating calibration state
            // when observations have reached the WAL's safety reserve.
            Event::CalibrationIndexBudget { bytes_per_index } => {
                if *bytes_per_index < self.state.calibration_index_budget_bytes() {
                    Class::Safety
                } else {
                    Class::Routine
                }
            }
            Event::OfficialMark(_)
            | Event::FundingForecast(_)
            | Event::ReferencePrice(_)
            | Event::PublicTrade(_)
            | Event::HistoricalPublicTrade(_)
            | Event::Ticker(_)
                | Event::ReferenceTicker(_)
            | Event::BookSnapshot(_)
            | Event::BookDelta(_) => Class::Routine,
            _ => Class::Safety,
        }
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        self.apply_from(event, None)
    }
    fn apply_from(&mut self, event: Event, assessed: Option<&Arc<State>>) -> Result<u64> {
        self.check_wal_risk_headroom()?;
        self.commit_from(event, assessed, CommitMode::Standard)
    }
    fn check_wal_risk_headroom(&mut self) -> Result<()> {
        // One maximum frame early, so the halt is durable before any Risk
        // record can be refused for budget.
        if self.journal.risk_headroom_exhausted() && !self.state.halted.contains(WAL_BUDGET_HALT) {
            self.commit(Event::Trip {
                reason: WAL_BUDGET_HALT.into(),
            })?;
        }
        Ok(())
    }
    fn commit(&mut self, event: Event) -> Result<u64> {
        self.commit_from(event, None, CommitMode::Standard)
    }
    /// Poll at installation time. A single reader authenticates older cuts
    /// against a head already made durable by this writer.
    fn verify_publication_cuts(
        &mut self,
        anchor: (u64, [u8; 32]),
        mut missing: PublicationHashes,
    ) -> Result<()> {
        if self.publication_verification.as_ref().is_some_and(|job| job.worker.is_finished())
            && let Some(job) = self.publication_verification.take()
        {
            let required = !job.cancelled.load(Ordering::Relaxed)
                && job.cuts.iter().all(|(sequence, hash)| missing.get(sequence) == Some(hash));
            match job.worker.join() {
                Ok(Ok(())) => self.verified_publication_cuts.extend(job.cuts),
                Ok(Err(reason)) if required => return Err(reason),
                Err(_) if required => return Err("publication WAL verifier panicked".into()),
                _ => {}
            }
        }
        if let Some(job) = &self.publication_verification
            && !job.cuts.iter().any(|(sequence, hash)| missing.get(sequence) == Some(hash))
        {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.verified_publication_cuts.retain(|sequence, _| missing.contains_key(sequence));
        for (sequence, hash) in &missing {
            if self.verified_publication_cuts.get(sequence).is_some_and(|known| known != hash) {
                return Err("publication cut has a different Core WAL hash".into());
            }
        }
        missing.retain(|sequence, _| !self.verified_publication_cuts.contains_key(sequence));
        let Some((&first, _)) = missing.first_key_value() else {
            return Ok(());
        };
        if self.publication_verification.is_none() {
            // Missing cuts precede the contiguous recent index. Its oldest
            // durable frame is enough to link the older range to this writer.
            let anchor = self.appended.front()
                .filter(|(sequence, _, _)| {
                    *sequence <= anchor.0 && missing.last_key_value()
                        .is_some_and(|(&last, _)| last < *sequence)
                })
                .map_or(anchor, |&(sequence, _, hash)| (sequence, hash));
            let segments = self.journal.verification_segments(first, anchor.0)?;
            let path = self.path.clone();
            let max_record = self.journal.maximum_record_bytes();
            let cuts = missing.clone();
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancelled = Arc::clone(&cancelled);
            let worker = std::thread::Builder::new()
                .name("publication-wal-verifier".into())
                .spawn(move || {
                    verify_retained_cuts(&path, max_record, segments, anchor, &cuts, &worker_cancelled)
                })
                .map_err(|error| format!("start publication WAL verifier: {error}"))?;
            self.publication_verification = Some(PublicationVerification { cuts: missing, cancelled, worker });
        }
        Err("awaiting background verification of publication WAL cuts".into())
    }

    fn authenticate_publication_cuts(&mut self, cuts: Vec<&crate::control::model::Watermark>) -> Result<()> {
        if cuts.is_empty() {
            return Ok(());
        }
        let (next, durable_hash) = self.journal.durable_head();
        let known = installed_publication_hashes(&self.state)?;
        let mut claimed = BTreeMap::new();
        let mut missing = BTreeMap::new();
        for cut in cuts {
            cut.validate()?;
            let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid publication chain hash")?;
            if cut.sequence >= next {
                return Err("publication cut lies outside the durable Core WAL".into());
            }
            record_publication_cut(&mut claimed, cut.sequence, hash)?;
            let recent = recent_wal_cut(&self.appended, cut.sequence).map(|(_, _, hash)| hash);
            if let Some(actual) = recent.or_else(|| known.get(&cut.sequence)) {
                if *actual != hash {
                    return Err("publication cut has a different Core WAL hash".into());
                }
            } else {
                record_publication_cut(&mut missing, cut.sequence, hash)?;
            }
        }
        self.verify_publication_cuts((next - 1, durable_hash), missing)
    }

    fn commit_from(&mut self, event: Event, assessed: Option<&Arc<State>>, mode: CommitMode) -> Result<u64> {
        self.commit_payload(event, assessed, mode, &[])
    }
    /// `values`: the journal JSON of the values the event embeds, in slot
    /// order (`Encoded`), when they came with it; otherwise the event is
    /// encoded whole here.
    fn commit_payload(
        &mut self,
        mut event: Event,
        assessed: Option<&Arc<State>>,
        mode: CommitMode,
        values: &[&str],
    ) -> Result<u64> {
        // Phase times of a slow commit (event thread budget diagnostics).
        let started = std::time::Instant::now();
        let mut phases = [std::time::Duration::ZERO; 6];
        let mut mark = started;
        let mut lap = |slot: usize| {
            let now = std::time::Instant::now();
            phases[slot] = now - mark;
            mark = now;
        };
        match &event {
            Event::Prepare { plan, .. } | Event::SafeExit { plan, .. } => self.state.check_new_identities(plan)?,
            Event::Decision { record, .. } => self.state.check_new_identities(&record.plan)?,
            _ => {}
        }
        if let Event::Attempt { command_id, .. } = &event {
            let intent = self.state.commands.get(command_id).ok_or("missing durable command")?;
            self.state.check_current_command_evidence(intent)?;
        }
        if let Some((through, memory_cut)) = installation_memory_watermark(&event) {
            let hash = crate::journal::parse_hex(&through.chain_sha256).ok_or("invalid installation chain hash")?;
            if memory_cut.is_none() || self.state_sequence_at(through.sequence, &hash) != memory_cut {
                return Err("memory installation cut differs from its durable Core WAL state".into());
            }
        }
        self.authenticate_publication_cuts(publication_cuts(&event))?;
        match &mut event {
            Event::InstallModel { cuts_verified, .. }
            | Event::InstallControl { cuts_verified, .. }
            | Event::SwitchModel { cuts_verified, .. } => *cuts_verified = true,
            Event::WithdrawUnsent { check_command_evidence, .. } => *check_command_evidence = true,
            _ => {}
        }
        // An order write already released to its worker is held back
        // before a hard fact changes under it; observations do not.
        if let Some(hold) = &self.before_fact
            && !self.deferrable(&event)
        {
            hold();
        }
        lap(0);
        let mut next = self.state.as_ref().clone();
        lap(1);
        if let Some(snapshot) = assessed
            && !Arc::ptr_eq(snapshot, &self.state)
        {
            return Err("decision belongs to a superseded ledger snapshot".into());
        }
        next.apply_committed(&event)?;
        lap(2);
        let class = self.journal_class(&event);
        // The record is written straight from the event (#409 M0): no JSON
        // value is built for it, and an embedded value that came with its
        // text is copied once, into the frame, now that the event has been
        // checked and applied.
        let frame_text;
        let mut shell_text = String::new();
        let pieces = match &event {
            Event::EvidenceFrame(frame) | Event::EvidenceApplied { frame, .. } if values.is_empty() => {
                frame_text = serde_json::to_string(&JournalFrame::of(Some(&self.state), frame)).map_err(|e| e.to_string())?;
                wire(&mut shell_text, &event, &[&frame_text])?
            }
            _ => wire(&mut shell_text, &event, values)?,
        };
        lap(3);
        let how = match mode {
            CommitMode::AsyncAttempt => Durability::Submitted,
            CommitMode::CancelAudit => Durability::StagedInPlace,
            // A model or control install, a model switch on the same memory
            // basis and a decision change no venue state and send nothing
            // themselves: they leave with the next flush. A send the
            // decision planned stages its own attempt, whose range covers
            // the decision.
            CommitMode::Standard
                if matches!(
                    &event,
                    Event::InstallModel { .. } | Event::InstallControl { .. } | Event::SwitchModel { .. }
                        | Event::Decision { .. }
                ) =>
            {
                Durability::Staged
            }
            CommitMode::Standard if self.deferrable(&event) => Durability::Grouped,
            // A fact the venue or this process has already produced: its
            // range goes to the durability worker now and the event thread
            // goes on (`recorded_behind`).
            CommitMode::Standard if self.recorded_behind(&event) => Durability::Submitted,
            CommitMode::Standard => Durability::Synced,
        };
        let sequence = self.journal.append_pieces(&pieces, class, how)?;
        // The event's tag: the first key of its record.
        let head: Vec<&str> = shell_text.split('"').nth(1).into_iter().collect();
        self.committed(event, next, sequence, started, phases, mark, &head)
    }
    /// The record joined the chain at `sequence`: the state it produced
    /// becomes current and the observer sees the commit.
    #[allow(clippy::too_many_arguments)]
    fn committed(
        &mut self,
        event: Event,
        mut next: State,
        sequence: u64,
        started: std::time::Instant,
        mut phases: [std::time::Duration; 6],
        mut mark: std::time::Instant,
        head: &[&str],
    ) -> Result<u64> {
        let mut lap = |slot: usize| {
            let now = std::time::Instant::now();
            phases[slot] = now - mark;
            mark = now;
        };
        if matches!(&event, Event::Reconciliation(_)) {
            next.bind_operating_boundary(sequence, self.journal.head().1);
        }
        if self.state.operating_opening.is_some() && self.state.operating_ledger.closing.is_none() {
            next.record_operating_bookings(sequence, &self.state, &event);
        }
        if self.appended.back().is_some_and(|(last, _, _)| last.checked_add(1) != Some(sequence)) {
            self.appended.clear();
        }
        // Both the initial memory installation and subsequent publications
        // can trail the committed head. Retain one bounded cut index.
        if self.appended.len() >= Self::APPENDED_CUTS {
            self.appended.pop_front();
        }
        let hash = self.journal.head().1;
        self.appended.push_back((sequence, next.sequence, hash));
        lap(4);
        self.state = Arc::new(next);
        if let Some(observer) = &mut self.observer {
            observer.observe(sequence, hash, event, &self.state);
        }
        lap(5);
        if started.elapsed() >= std::time::Duration::from_millis(200) {
            let ms = |slot: usize| phases[slot].as_secs_f64() * 1e3;
            eprintln!("slow commit {:.0} ms ({head:?}): checks {:.0} clone {:.0} apply {:.0} wire {:.0} append {:.0} swap {:.0}",
                started.elapsed().as_secs_f64() * 1e3, ms(0), ms(1), ms(2), ms(3), ms(4), ms(5));
        }
        Ok(sequence)
    }
    /// Commands handed to the venue since this process started.
    pub fn taken_commands(&self) -> u64 {
        self.taken_commands
    }
    pub fn withdraw_unsent(&mut self, command_id: u64, now_ns: u64) -> Result<u64> {
        self.apply(Event::WithdrawUnsent {
            command_id,
            now_ns,
            check_command_evidence: true,
        })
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
    /// Only the async transport may use this admission path. It must await
    /// the returned WAL sequence before its writable socket permit.
    pub fn stage_command_attempt(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<u64> {
        self.check_wal_risk_headroom()?;
        let sequence = self.commit_from(Event::Attempt {
            command_id,
            now_ns,
            accounting_time,
        }, None, CommitMode::AsyncAttempt)?;
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(sequence)
    }
    /// Prepare the in-memory attempt and queue its audit in WAL order.
    /// The durable Prepare retains the order obligation if this tail is
    /// lost. Restart requires venue reconciliation before adding risk.
    pub fn stage_cancel_attempt(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<()> {
        let intent = self.state.commands.get(&command_id).ok_or("missing cancel intent")?;
        self.state.check_cancel_intent(intent, now_ns)?;
        self.commit_from(Event::Attempt {
            command_id,
            now_ns,
            accounting_time,
        }, None, CommitMode::CancelAudit)?;
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(())
    }

    pub fn command_attempt_durable(&mut self, sequence: u64) -> Result<bool> {
        self.journal.sequence_durable(sequence)
    }
    pub fn flush_pending_async(&mut self) -> Result<()> {
        self.journal.flush_pending_async()
    }
    pub fn journal_flush_in_progress(&mut self) -> Result<bool> {
        self.journal.flush_in_progress()
    }
    /// Call `hold` before any record that is not an observation
    /// (`deferrable`: public market evidence, derived feed health, read-only
    /// service bookkeeping) is applied: a private report, a command
    /// outcome, a halt, a protection step, a decision, an install. The
    /// owner uses it to hold back an order write it has released until the
    /// write has been checked against the fact (K8). Observations do not
    /// call it: the write is checked against them without being held.
    pub fn set_before_fact(&mut self, hold: BeforeFact) {
        self.before_fact = Some(hold);
    }
    /// The duration of each write and fsync of the journal's durability
    /// worker since the last call, in nanoseconds.
    pub fn take_journal_fsync_ns(&mut self) -> Vec<u64> {
        self.journal.take_fsync_ns()
    }
    /// Call `waker` after every fsync of the journal's durability worker
    /// (`Journal::set_durable_waker`).
    pub fn set_journal_durable_waker(&mut self, waker: crate::journal::DurableWaker) {
        self.journal.set_durable_waker(waker);
    }
    /// Install the model its publisher encoded. `memory_cut`: the state
    /// sequence of the Core cut the model's memory initialization is bound
    /// to (`state_sequence_at`).
    pub fn install_model(&mut self, model: &Encoded<Model>, now_ns: u64, memory_cut: Option<u64>) -> Result<u64> {
        self.apply_embedding(
            Event::InstallModel { model: Arc::clone(model.value()), now_ns, memory_cut, cuts_verified: false },
            &[model.json()],
        )
    }
    /// The state sequence at a recent durable journal cut with this hash.
    /// The Learner names cuts by journal record; the kernel orders its
    /// public trade bridge by state sequence.
    pub fn state_sequence_at(&self, sequence: u64, chain_hash: &[u8; 32]) -> Option<u64> {
        if sequence >= self.journal.durable_head().0 {
            return None;
        }
        let (_, state_sequence, hash) = recent_wal_cut(&self.appended, sequence)?;
        (hash == chain_hash).then_some(*state_sequence)
    }
    /// The chain hash at the cut of a Core checkpoint this writer wrote or
    /// resumed from and still retains: a cut of its own chain that outlives
    /// the recent index of `state_sequence_at`.
    pub fn retained_checkpoint_hash(&self, sequence: u64) -> Option<[u8; 32]> {
        self.verified.iter().find(|checkpoint| checkpoint.sequence == sequence)
            .and_then(|checkpoint| checkpoint.checked.map(|anchor| anchor.hash))
    }
    /// Retained journal-to-state mappings used by first-model installation.
    pub fn installation_cut_coverage(&self) -> (usize, Option<u64>) {
        (self.appended.len(), self.appended.front().map(|(sequence, _, _)| *sequence))
    }
    pub fn retire_model(&mut self, reason: &str, now_ns: u64) -> Result<u64> {
        self.apply(Event::RetireModel {
            reason: reason.into(),
            replacement_market: None,
            now_ns,
        })
    }
    pub fn retire_model_for_replacement(&mut self, replacement: &Model, now_ns: u64) -> Result<u64> {
        self.state.check_model_retirement(now_ns)?;
        let installed = self.state.model.as_deref().ok_or("model replacement lacks an installed model")?;
        replacement.validate()?;
        self.state.check_model_contract(replacement)?;
        if now_ns >= replacement.expires_ns || !replacement.covers_model_evidence(installed)
            || replacement.market.shares_memory_basis(&installed.market)
        {
            return Err("replacement requires an unexpired model with a new memory basis and current evidence".into());
        }
        self.authenticate_publication_cuts(model_publication_cuts(replacement))?;
        self.apply(Event::RetireModel {
            reason: "replaced by a newer publication".into(),
            replacement_market: Some(ReplacementMarket::new(&replacement.market)?),
            now_ns,
        })
    }
    /// Install the control snapshot its publisher encoded.
    pub fn install_control(&mut self, snapshot: &Encoded<ControlSnapshot>, now_ns: u64) -> Result<u64> {
        self.apply_embedding(
            Event::InstallControl { snapshot: Arc::clone(snapshot.value()), cuts_verified: false, now_ns },
            &[snapshot.json()],
        )
    }
    /// Switch to a model on the same memory basis, with its control
    /// snapshot if any, each encoded by its publisher.
    pub fn switch_model(
        &mut self, model: &Encoded<Model>, snapshot: Option<&Encoded<ControlSnapshot>>, now_ns: u64,
    ) -> Result<u64> {
        let event = Event::SwitchModel {
            model: Arc::clone(model.value()),
            snapshot: snapshot.map(|snapshot| Arc::clone(snapshot.value())),
            cuts_verified: false,
            now_ns,
        };
        match snapshot {
            Some(snapshot) => self.apply_embedding(event, &[model.json(), snapshot.json()]),
            None => self.apply_embedding(event, &[model.json()]),
        }
    }
    /// Commit the decision record its evaluator encoded.
    pub fn commit_decision(&mut self, record: &Encoded<DecisionRecord>, now_ns: u64) -> Result<u64> {
        self.apply_embedding(Event::Decision { record: Arc::clone(record.value()), now_ns }, &[record.json()])
    }
    /// Commit the raw response of service request `id`, encoded by the
    /// worker that read it.
    pub fn service_response(&mut self, id: u64, raw: &Encoded<str>) -> Result<u64> {
        self.apply_embedding(Event::ServiceResponse { id, raw: Arc::clone(raw.value()) }, &[raw.json()])
    }
    /// Coverage returned after an outage: re-form the market memory.
    pub fn recover_market(&mut self, now_ns: u64) -> Result<u64> {
        self.apply(Event::MarketRecovered { now_ns })
    }
    /// `apply` of an event whose embedded values came with their journal
    /// JSON: the same checks, state transition, journal class and
    /// durability; the record holds the same payload.
    fn apply_embedding(&mut self, event: Event, values: &[&str]) -> Result<u64> {
        self.check_wal_risk_headroom()?;
        self.commit_payload(event, None, CommitMode::Standard, values)
    }
    /// Persist the protective cancel lifetime before a decision uses it.
    pub fn configure_feedback_protection(&mut self, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        if self.state.feedback_cancel_ttl_ns != cancel_ttl_ns {
            self.apply(Event::FeedbackProtectionConfigured {
                cancel_ttl_ns,
                now_ns,
            })?;
        }
        Ok(())
    }
    /// Persist protection before preparing cancellations. The scheduler retains
    /// this obligation while unresolved commands are awaiting venue evidence.
    pub fn prepare_protective_cancels(&mut self, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        self.configure_feedback_protection(cancel_ttl_ns, now_ns)?;
        if self.state.protective_cancel_ttl_ns != Some(cancel_ttl_ns)
            || self.state.last_decision.is_some()
        {
            self.apply(Event::ProtectiveCancelRequested {
                cancel_ttl_ns,
                now_ns,
            })?;
        }
        let id = self.state.next_command_id()?;
        if let Work::ProtectiveCancel { plan, expires_ns } = self.next_work(now_ns, id)? {
            self.apply(Event::Prepare {
                plan,
                now_ns,
                expires_ns,
            })?;
        }
        Ok(())
    }

    fn recovery_reader(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        checkpoint: Option<&crate::checkpoint::Checkpoint>,
    ) -> Result<crate::journal::RecordReader> {
        if let Some(checkpoint) = checkpoint
            && let Some(position) = checkpoint.header.wal_position
        {
            let cut = (checkpoint.header.sequence, checkpoint.chain_hash()?);
            return Journal::reader_after_position_with_policy(path, max_record, policy, position, cut);
        }
        Journal::reader_with_policy(path, max_record, policy)
    }

    /// Verify the retained frames a recovery would read against its work bound.
    /// Account binding and state transitions are checked by recovery itself.
    pub fn verify_recovery_bound(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        maximum_records: usize,
    ) -> Result<()> {
        Self::advance_recovery_bound(path, max_record, policy, maximum_records, None).map(|_| ())
    }

    /// `verify_recovery_bound`, continued from the frames a previous check
    /// already authenticated while the newest checkpoint is the same file.
    /// A repeated check then reads only the frames appended since, instead of
    /// every frame after a checkpoint that can be minutes old.
    pub fn advance_recovery_bound(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        maximum_records: usize,
        prior: Option<RecoveryBound>,
    ) -> Result<RecoveryBound> {
        let candidates = crate::checkpoint::list(path)?;
        let newest = candidates.first().map(|(_, candidate)| candidate.clone());
        if let Some(prior) = prior
            && prior.checkpoint == newest
            && let Ok(reader) = Journal::reader_after_position_with_policy(
                path,
                max_record,
                policy,
                prior.position,
                prior.cut,
            )
        {
            return Self::count_recovery_bound(reader, prior.checkpoint, prior.records, maximum_records);
        }
        let mut anchored = None;
        for (_, candidate) in &candidates {
            if let Ok(checkpoint) = crate::checkpoint::load(candidate)
                && let Ok(reader) = Self::recovery_reader(path, max_record, policy, Some(&checkpoint))
            {
                anchored = Some((Some(candidate.clone()), reader));
                break;
            }
        }
        let (checkpoint, reader) = match anchored {
            Some(anchored) => anchored,
            None => (None, Self::recovery_reader(path, max_record, policy, None)?),
        };
        Self::count_recovery_bound(reader, checkpoint, 0, maximum_records)
    }

    fn count_recovery_bound(
        mut reader: crate::journal::RecordReader,
        checkpoint: Option<PathBuf>,
        mut records: usize,
        maximum_records: usize,
    ) -> Result<RecoveryBound> {
        while let Some(frame) = reader.next_cut() {
            frame?;
            records = records.checked_add(1).ok_or("recovery bound overflow")?;
            if records > maximum_records {
                return Err("primary WAL exceeds watchdog takeover bound".into());
            }
        }
        let (next, hash) = reader.head();
        Ok(RecoveryBound {
            checkpoint,
            position: reader.read_position(),
            cut: (next.checked_sub(1).ok_or("journal head underflow")?, hash),
            records,
        })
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
            let mut reader = match Self::recovery_reader(path, max_record, policy, Some(&checkpoint)) {
                Ok(reader) => reader,
                Err(reason) => {
                    last_refusal = Some(reason);
                    continue;
                }
            };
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
    /// Inspect the verified chain through a selected sequence. When the consumer
    /// has a durable cut, require its committed hash before accepting the result.
    /// Replay every record. Expose its verified physical boundary and state
    /// transition to the visitor only when the observation predicate matches.
    pub fn inspect_history_through_bookmarks<F>(
        path: &Path,
        max_record: usize,
        sequence: u64,
        chain_hash: Option<[u8; 32]>,
        position: &mut Option<crate::journal::ReadPosition>,
        decoded_events: Option<&DecodedWalEvents>,
        observes: impl Fn(&Event) -> bool,
        mut visit: F,
    ) -> Result<State>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        if sequence == 0 {
            return Err("causal history cut precedes Core initialization".into());
        }
        let gap = crate::journal::gap(path)?;
        // The first retained frame: above 1 once early segments are reclaimed.
        let first_retained = Journal::reader(path, max_record)?.head().0;
        if gap.is_some() || first_retained > 1 {
            // Early segments were reclaimed: a consumer without its own state
            // (a new or rebuilt learning state) starts at the oldest retained
            // Core checkpoint at or before the cut, a verified state the Core
            // could resume from, and observes every retained record after it:
            // the maximum retained history.
            let mut refusal = None;
            let decoded = decoded_events.ok_or("checkpoint replay needs decoded events")?;
            for (anchor, candidate) in crate::checkpoint::list(path)?.into_iter().rev() {
                if anchor > sequence {
                    continue;
                }
                let checkpoint = match crate::checkpoint::load_checked(&candidate) {
                    Ok(checkpoint) => checkpoint,
                    Err(reason) => {
                        refusal = Some(reason.to_string());
                        continue;
                    }
                };
                let Some(bookmark) = checkpoint.header.wal_position else {
                    refusal = Some("checkpoint lacks its WAL bookmark".into());
                    continue;
                };
                let hash = checkpoint.chain_hash()?;
                let state = checkpoint.state;
                state.pending_command_index();
                state.active_order_ids();
                state.unsettled_terminal_ids();
                let mut at = Some(bookmark);
                let mut delivered = false;
                match Self::inspect_history_after_bookmarks(
                    path, max_record, state, (anchor, hash), sequence, &mut at, decoded, &observes,
                    |sequence, hash, position, before, event, after| {
                        delivered = true;
                        visit(sequence, hash, position, before, event, after)
                    },
                ) {
                    Ok((state, actual)) => {
                        if chain_hash.is_some_and(|expected| expected != actual) {
                            return Err("causal history cut belongs to a different Core WAL chain".into());
                        }
                        *position = at;
                        return Ok(state);
                    }
                    // The visitor may already have updated Learner statistics.
                    // Retrying from another anchor would mix both histories.
                    Err(reason) if delivered => return Err(reason),
                    Err(reason) => refusal = Some(reason),
                }
            }
            return Err(format!(
                "causal history unavailable: {}{}",
                gap.map_or_else(|| format!("first retained record {first_retained}"), |gap| gap.describe(path)),
                refusal.map_or(String::new(), |reason| format!("; checkpoint replay: {reason}"))
            ));
        }
        let reader = Journal::reader(path, max_record)?;
        Self::inspect_history_from_genesis(reader, sequence, chain_hash, position, decoded_events, &observes, &mut visit)
    }

    fn inspect_history_from_genesis<F>(
        mut reader: crate::journal::RecordReader,
        sequence: u64,
        chain_hash: Option<[u8; 32]>,
        position: &mut Option<crate::journal::ReadPosition>,
        decoded_events: Option<&DecodedWalEvents>,
        observes: &impl Fn(&Event) -> bool,
        visit: &mut F,
    ) -> Result<State>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        let mut replay = Replay::scratch();
        while let Some(row) = reader.next_cached(|hash| decoded_events?.lookup(replay.state.as_deref(), hash)) {
            let (row, cached) = row?;
            let at_cut = row.sequence == sequence;
            if at_cut && chain_hash.is_some_and(|expected| expected != reader.head().1) {
                return Err("causal history cut belongs to a different Core WAL chain".into());
            }
            replay.visit_observed(row, cached.as_deref(), &reader, decoded_events, observes, visit)?;
            if at_cut {
                let (state, _) = replay.finish(reader.head())?;
                *position = Some(reader.read_position());
                return Ok(state);
            }
        }
        Err("causal history cut is not retained in the Core WAL".into())
    }
    /// Observe the retained successors of the Core checkpoint written at
    /// record `anchor`, through `through`. `start` sees the checkpoint's chain
    /// hash and state first: a consumer with its own durable cut there
    /// compares the hash and refuses another chain. Fails before any visit
    /// when no verified checkpoint has that cut.
    pub fn inspect_history_after_checkpoint<F>(
        path: &Path,
        max_record: usize,
        anchor: u64,
        through: u64,
        decoded_events: &DecodedWalEvents,
        start: impl FnOnce([u8; 32], &Arc<State>) -> Result<()>,
        visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        let candidate = crate::checkpoint::list(path)?.into_iter()
            .find(|(sequence, _)| *sequence == anchor)
            .map(|(_, candidate)| candidate)
            .ok_or("no Core checkpoint at the requested cut")?;
        let checkpoint = crate::checkpoint::load_checked(&candidate).map_err(|reason| reason.to_string())?;
        let hash = checkpoint.chain_hash()?;
        let bookmark = checkpoint.header.wal_position.ok_or("checkpoint lacks its WAL bookmark")?;
        let state = Arc::new(checkpoint.state);
        state.pending_command_index();
        state.active_order_ids();
        state.unsettled_terminal_ids();
        start(hash, &state)?;
        let mut at = Some(bookmark);
        Self::inspect_history_after_bookmarks(
            path, max_record, Arc::unwrap_or_clone(state), (anchor, hash), through, &mut at, decoded_events, |_| true, visit,
        )
    }
    /// Resume from a verified cut and observe selected successors.
    pub fn inspect_history_after_bookmarks<F>(
        path: &Path,
        max_record: usize,
        state: State,
        after: (u64, [u8; 32]),
        through: u64,
        position: &mut Option<crate::journal::ReadPosition>,
        decoded_events: &DecodedWalEvents,
        observes: impl Fn(&Event) -> bool,
        mut visit: F,
    ) -> Result<(State, [u8; 32])>
    where
        F: FnMut(u64, [u8; 32], crate::journal::ReadPosition, &Arc<State>, &Event, &Arc<State>) -> Result<()>,
    {
        if through < after.0 {
            return Err("requested WAL cut precedes the supplied replay state".into());
        }
        let saved = position.ok_or("learner state lacks its WAL bookmark")?;
        let mut reader = Journal::reader_after_position_with_policy(
            path, max_record, TailPolicy::RepairTorn, saved, after,
        )?;
        if through == after.0 {
            return Ok((state, after.1));
        }
        let mut replay = Replay::anchored(state, after)?;
        while let Some(row) = reader.next_cached(|hash| decoded_events.lookup(replay.state.as_deref(), hash)) {
            let (row, cached) = row?;
            if replay.covers(row.sequence) {
                continue;
            }
            if row.sequence > through {
                break;
            }
            let at_cut = row.sequence == through;
            replay.visit_observed(row, cached.as_deref(), &reader, Some(decoded_events), &observes, &mut visit)?;
            if at_cut {
                let head = reader.head();
                let (state, _) = replay.finish(head)?;
                *position = Some(reader.read_position());
                return Ok((state, head.1));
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
    /// Resume from the newest checkpoint that verifies and continues this
    /// chain, replaying only the records after it; a checkpoint that fails
    /// any check is reported and the next older one tried, then a full
    /// replay, which needs every record since the first. The state is never
    /// taken from a checkpoint the journal does not confirm.
    pub fn resume_report(path: &Path, max_record: usize, policy: TailPolicy) -> Result<Resumed> {
        Self::resume_with_handback(path, max_record, policy, None)
    }

    fn accept_resume_handback(&mut self, claimed: Option<u64>) -> Result<()> {
        let Some(sequence) = claimed else { return Ok(()); };
        if self.state().handback_sequence == Some(sequence) { return Ok(()); }
        if self.chain_head().0.checked_sub(1) != Some(sequence) {
            return Err("handback sequence differs from the promoted WAL".into());
        }
        self.apply(Event::AuthorizeHandback { promoted_sequence: sequence })?;
        Ok(())
    }

    pub fn resume_with_handback(path: &Path, max_record: usize, policy: TailPolicy, claimed: Option<u64>) -> Result<Resumed> {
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
                Err(crate::checkpoint::Refusal::Unavailable(reason)) => return Err(reason),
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
            let stamp = checkpoint.stamp;
            let sequence = checkpoint.header.sequence;
            let wal_position = checkpoint.header.wal_position;
            let checkpoint_hash = checkpoint.chain_hash()?;
            if let Some(position) = wal_position
                && let Err(reason) = Journal::reader_after_position(
                    path,
                    max_record,
                    position,
                    (sequence, checkpoint_hash),
                )
            {
                rejected.push(format!(
                    "{}: checkpoint WAL bookmark: {reason}",
                    candidate.display()
                ));
                continue;
            }
            let mut replay = Replay::from(checkpoint)?;
            let visit = |record: &crate::journal::Record| replay.visit(record).map(|_| ());
            let attempt = if let Some(position) = wal_position {
                Journal::resume_after_position(
                    path,
                    max_record,
                    policy,
                    position,
                    (sequence, checkpoint_hash),
                    visit,
                )
            } else {
                Journal::resume_with_policy(path, max_record, policy, visit)
            };
            let outcome = attempt.map(|(journal, torn)| {
                repaired = repaired.take().or(torn);
                let head = journal.head();
                (journal, head)
            });
            match outcome {
                Ok((journal, head)) => match replay.finish(head) {
                    Ok((state, mut origin)) => {
                        origin.rejected = rejected;
                        let mut engine = Self::assemble(state, journal, path, Some(sequence));
                        engine.appended = replay.recent_cuts;
                        engine.verified.push(VerifiedCheckpoint {
                            sequence,
                            path: candidate,
                            checked: wal_position.map(|position| CheckpointAnchor { stamp, position, hash: checkpoint_hash }),
                        });
                        engine.accept_resume_handback(claimed)?;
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
                "core journal records missing (reclaimed without a usable checkpoint): {why}{}",
                gap.describe(path)
            ));
        }
        let mut replay = Replay::scratch();
        // Replay inside the visitor: a repair happens only after every complete
        // record has been accepted by the state machine.
        let refusals = |reason: String| if rejected.is_empty() {
            reason
        } else {
            format!("{reason}; every checkpoint was refused ({})", rejected.join("; "))
        };
        let (journal, torn) = Journal::resume_with_policy(path, max_record, policy, |record| {
            replay.visit(record).map(|_| ())
        }).map_err(refusals)?;
        let (state, mut origin) = replay.finish(journal.head())?;
        origin.rejected = rejected;
        let mut engine = Self::assemble(state, journal, path, None);
        engine.appended = replay.recent_cuts;
        engine.accept_resume_handback(claimed)?;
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
    /// Evaluate the active set at this cut (final design §14.2).
    Decide {
        at_ns: u64,
    },
    Submit {
        command_id: u64,
    },
    Emergency {
        plan: Plan,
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
        if self.state.pending_commands().any(|(_, intent)| {
            matches!(
                intent.status,
                CommandStatus::Waiting | CommandStatus::Prepared
            ) && now_ns >= intent.expires_ns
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
        if let Some((command_id, _)) = self.state.pending_commands().find(|(_, intent)| {
            matches!(intent.status, CommandStatus::Prepared | CommandStatus::Waiting)
                && (self.state.check_current_command_evidence(intent).is_err()
                    || (intent.status == CommandStatus::Prepared
                        && intent.economic_cancel_filled.is_some()
                        && self.state.check_cancel_intent(intent, now_ns).is_err()))
        }) {
            return Ok(Work::Withdraw { command_id });
        }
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
            if let Some((id, _)) = self.state.pending_commands().find(|(_, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Waiting | CommandStatus::Prepared
                ) && matches!(
                    intent.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                )
            }) {
                return Ok(Work::Withdraw { command_id: id });
            }
            // Keep cancellation progressing even when a different order
            // needs reconciliation. Never cancel a target with pending work.
            if let Some((command_id, _)) = self.state.pending_commands().find(|(id, intent)| {
                matches!(intent.command.action, Action::Cancel { .. })
                    && self.state.safety_sendable(*id, now_ns)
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
            .outstanding_attempts()
            .any(|(_, intent)| intent.status == CommandStatus::Unknown)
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
        if self.state.health.as_ref().is_none_or(|health| health.expired(now_ns)) {
            return Ok(Work::RefreshHealth);
        }
        let health = self.state.health.as_ref().ok_or("account health unavailable")?;
        if self.state.session_expired(now_ns)? {
            return Ok(if self.state.session_settled() {
                Work::FinishSession
            } else {
                idle(exit)
            });
        }
        // No send is automatically replayed. Attempted commands need a response
        // or an explicit timeout event, even when a scheduler is called twice.
        for (id, command) in self.state.pending_commands() {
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
                        return Ok(Work::Withdraw { command_id: id });
                    }
                    let mut safety = self.state.safety.clone();
                    safety.tick(now_ns / 1_000_000)?;
                    if !safety.armed() {
                        return renewal_work(&safety);
                    }
                }
                return Ok(Work::Submit { command_id: id });
            }
        }
        // A new observation or assessment can supersede a dependent child
        // before its predecessor resolves. Withdraw only the unsent child;
        // do not treat that as evidence about the predecessor at the venue.
        for (id, intent) in self.state.pending_commands() {
            if intent.status == CommandStatus::Waiting
                && matches!(
                    intent.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                )
                && self.state.unsent_maker_eligibility(intent, now_ns).is_err()
            {
                return Ok(Work::Withdraw { command_id: id });
            }
        }
        // Renewed on its interval, armed or not, so that lost renewals are
        // retried while the venue's countdown still runs; never while one
        // is in flight.
        let mut safety = self.state.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if safety.renewal_needed() {
            return renewal_work(&safety);
        }
        if self.state.model.is_some() && self.state.control.is_some() {
            let at_ns = self.state.decision_review_at(now_ns)?;
            return Ok(if now_ns >= at_ns {
                Work::Decide { at_ns: now_ns }
            } else {
                Work::WaitUntil { at_ns }
            });
        }
        Ok(Work::WaitUntil {
            at_ns: health.valid_until_ns,
        })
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
impl Engine {
    /// Fork the verified source prefix after fencing the former writer.
    /// RepairTorn reports and omits an incomplete final record. The source
    /// is opened read-only.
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
        let require_unpublished = || -> Result<()> {
            match std::fs::symlink_metadata(destination) {
                Ok(_) => Err("emergency ledger already exists".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("inspect emergency ledger: {error}")),
            }
        };
        require_unpublished()?;
        let open_source = |checkpoint: Option<&crate::checkpoint::Checkpoint>| {
            Self::recovery_reader(source, max_record, policy, checkpoint)
        };
        let mut pass = |mut reader: crate::journal::RecordReader,
                        replay: &mut Replay,
                        sink: &mut Option<Journal>|
         -> Result<(u64, [u8; 32], Option<TornTail>)> {
            let mut count = 0;
            while let Some(row) = reader.next() {
                if count >= maximum_records {
                    return Err("source journal exceeds takeover record bound".into());
                }
                count += 1;
                progress()?;
                let record = row?;
                let copy = !replay.covers(record.sequence);
                replay.visit(&record)?;
                if copy && let Some(journal) = sink {
                    journal.append_verified_frame(&record, reader.verified_frame_body())?;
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
            let reader = match open_source(Some(&checkpoint)) {
                Ok(reader) => reader,
                Err(_) if checkpoint.header.wal_position.is_some() => continue,
                Err(reason) => return Err(reason),
            };
            let mut replay = Replay::from(checkpoint.clone())?;
            let verified = pass(reader, &mut replay, &mut None)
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
        let mut temporary_name = destination.as_os_str().to_os_string();
        temporary_name.push(".fork-incomplete");
        let temporary = PathBuf::from(temporary_name);
        if let Ok(existing) = temporary.canonicalize()
            && source.canonicalize().is_ok_and(|source| source == existing)
        {
            return Err("takeover temporary path aliases the primary journal".into());
        }
        // The incomplete path is never used by Trader or watchdog recovery.
        // Lock it before removing a prior interrupted copy.
        match std::fs::symlink_metadata(&temporary) {
            Ok(metadata) if metadata.is_file() => {
                let file = std::fs::OpenOptions::new().write(true).open(&temporary)
                    .map_err(|error| format!("open incomplete takeover copy: {error}"))?;
                file.try_lock().map_err(|error| format!("takeover copy in use: {error}"))?;
                std::fs::remove_file(&temporary).map_err(|error| error.to_string())?;
            }
            Ok(_) => return Err("incomplete takeover copy is not a regular file".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("inspect incomplete takeover copy: {error}")),
        }
        let (mut replay, journal, reader) = match chosen {
            Some(checkpoint) => {
                let reader = open_source(Some(&checkpoint))?;
                // The fork continues the chain where the checkpoint stands.
                let sequence = checkpoint.header.sequence;
                let hash = checkpoint.chain_hash()?;
                let journal = Journal::create_at(&temporary, max_record, sequence + 1, hash)?;
                (Replay::from(checkpoint)?, journal, reader)
            }
            None => {
                let reader = open_source(None)?;
                (Replay::scratch(), Journal::create(&temporary, max_record)?, reader)
            }
        };
        // Another fork may have finished while this one verified the source.
        // Recheck with the temporary WAL locked, before writing checkpoints.
        require_unpublished()?;
        let mut sink = Some(journal);
        let (next, hash, torn) = pass(reader, &mut replay, &mut sink)?;
        let anchored_fork = replay.base.is_some();
        let (state, _) = replay
            .finish((next, hash))
            .map_err(|e| format!("takeover source: {e}"))?;
        let mut journal = sink.ok_or("takeover journal missing")?;
        journal.commit()?;
        if journal.durable_head() != (next, hash) {
            return Err("takeover WAL does not end at the verified source cut".into());
        }
        let sequence = next - 1;
        let restored = anchored_fork.then_some(sequence);
        let mut engine = Self::assemble(state, journal, &temporary, restored);
        if anchored_fork {
            // This verified state includes publications in the copied suffix
            // whose evidence predates the destination's first record.
            let bookmark = (replay.replayed > 0)
                .then(|| engine.journal.committed_position()).transpose()?;
            let (path, _, stamp, archives) = crate::checkpoint::write_state(destination, &engine.state, sequence, hash, bookmark, None)?;
            archives.install(Arc::make_mut(&mut engine.state));
            engine.verified.push(VerifiedCheckpoint { sequence, path, checked: bookmark.map(|position| CheckpointAnchor { stamp, position, hash }) });
        }
        engine.apply(Event::Restart)?;
        engine.apply(Event::Trip {
            reason: WATCHDOG_TAKEOVER_HALT.into(),
        })?;
        engine.journal.publish_takeover(destination)?;
        engine.path = destination.to_path_buf();
        Ok((engine, torn))
    }
}

/// See `State::funded_exposure_base`.
#[derive(Clone)]
struct FundedExposureBase {
    wealth: i128,
    current_loss: i128,
    stress: Option<crate::risk::OperatingStress>,
    lower_mark: i64,
    upper_mark: i64,
    /// The signed position the base holds; `held` is its size.
    position: i64,
    held: i64,
    endpoint_loss: [i128; 2],
    endpoint_price_loss: [i128; 2],
}

impl FundedExposureBase {
    fn add_obligation(&mut self, state: &State, now: u64, id: u64, display: &OwnDisplay) -> Result<()> {
        let contract = &state.config.contract;
        let (lower_mark, upper_mark) = (self.lower_mark, self.upper_mark);
        if state.orders.get(&id).is_some_and(|order| order.reduce_only) {
            return Err("new exposure awaits settlement of reduce-only obligations".into());
        }
        let quantity = i64::try_from(display.size).map_err(|_| "stress quantity overflow")?;
        for ((total, price_total), stressed_mark) in self.endpoint_loss.iter_mut()
            .zip(self.endpoint_price_loss.iter_mut()).zip([lower_mark, upper_mark])
        {
            let mut order_loss = 0;
            let mut order_price_loss = 0;
            for &order_price in &display.prices {
                let adverse = if display.side > 0 {
                    order_price.saturating_sub(stressed_mark)
                } else {
                    stressed_mark.saturating_sub(order_price)
                };
                let price_loss = if adverse > 0 { contract.notional(adverse, quantity)? } else { 0 };
                let fee = contract.execution_fee_reserve(order_price, quantity, false, now)?;
                order_price_loss = order_price_loss.max(price_loss);
                order_loss = order_loss.max(price_loss.checked_add(fee).ok_or("stress loss overflow")?);
            }
            *total = total.checked_add(order_loss).ok_or("stress loss overflow")?;
            *price_total = price_total.checked_add(order_price_loss).ok_or("stress loss overflow")?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &self, state: &State, now: u64, health: &AccountHealth, (low, high): (i64, i64), gross: i64,
        mut funding: AccountMargin, price: i64,
    ) -> Result<()> {
        let contract = &state.config.contract;
        let mandate = &state.config.mandate;
        let mark = health.mark_price;
        let (wealth, current_loss, stress, upper_mark, held) =
            (self.wealth, self.current_loss, self.stress, self.upper_mark, self.held);
        let (endpoint_loss, endpoint_price_loss) = (self.endpoint_loss, self.endpoint_price_loss);
        let margin_price = upper_mark.max(price);
        let maximum_inventory = low.checked_abs().ok_or("stress inventory overflow")?
            .max(high.checked_abs().ok_or("stress inventory overflow")?);
        let exit = contract.exit_reserve(contract.notional(upper_mark, maximum_inventory)?)?;
        let disposal_fee = contract.execution_fee_reserve(upper_mark, maximum_inventory, true, now)?;
        let disposal = exit.checked_add(disposal_fee).ok_or("stress disposal overflow")?;
        let loss = endpoint_loss[0].max(endpoint_loss[1]).checked_add(disposal)
            .ok_or("stress loss overflow")?;
        let stressed_wealth = wealth.checked_sub(loss).ok_or("stress wealth overflow")?;
        let held_notional = contract.notional(upper_mark, held)?;
        let (equity, required, covered_exit) = if let Some(own) = health.position_equity {
            // Isolated: filling the obligations moves their initial margin
            // from free margin (checked below by `check_obligations`) into
            // the position's own wallet, which must then cover maintenance
            // and the exit of the whole reachable inventory. Flat, the
            // position's own equity is zero until that first margin arrives.
            let added = maximum_inventory.saturating_sub(held);
            let posted = contract.margin_requirement(contract.notional(price.min(mark), added)?)?;
            let reachable_notional = contract.notional(upper_mark, maximum_inventory)?;
            (
                own.checked_add(posted).ok_or("isolated equity overflow")?,
                contract.maintenance_and_exit(reachable_notional)?,
                contract.exit_reserve(reachable_notional)?,
            )
        } else {
            let (equity, required) = state.position_margin(health, held_notional)?;
            (equity, required, contract.exit_reserve(held_notional)?)
        };
        // Account margin already reserves exit slippage and the Maker fees.
        let additional_funding = endpoint_price_loss[0].max(endpoint_price_loss[1])
            .checked_add(disposal_fee).ok_or("stress funding overflow")?;
        funding.reserve_fee(additional_funding)?;
        // Every reachable inventory lies between the held position and zero:
        // no fill adds exposure, and neither the reachable inventory nor the
        // stressed loss exceeds the held position's own. Such obligations
        // are admitted when the held position alone is past the stress
        // bound (a mark move after a fill can put it there), since they can
        // only move the account back inside it. Tokyo 00:33 UTC: short 116
        // lots at the 5 USDC stress bound, every buy refused, the position
        // held until the price came back.
        let reducing = self.position != 0
            && low >= self.position.min(0)
            && high <= self.position.max(0);
        if (stress.is_some_and(|scenario| loss > scenario.maximum_incremental_loss_product_atoms)
            || stressed_wealth < mandate.protected_product_atoms
            || equity.checked_sub(loss - covered_exit).is_none_or(|left| left < required))
            && !reducing
        {
            return Err("contingent loss exceeds authorized resources".into());
        }
        funding.check_obligations(contract, margin_price, gross, upper_mark, maximum_inventory)?;
        state.safety.check_budget_with_loss(mandate, current_loss, loss)
    }
}



