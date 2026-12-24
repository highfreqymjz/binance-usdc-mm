//! Single-writer, exchange-neutral control/FSM/ledger/WAL transaction boundary.
//! Adapters consume durable commands and return evidence; this module never
//! authenticates, opens sockets, or derives facts from model predictions.
use crate::{
    Result,
    contracts::Contract,
    control::{
        execution::{ExecutionBelief, OrderFact},
        market::{MarketState, Touch},
        model::{Model, ReplacementMarket},
        select::{Choice, ControlInputs, Decision},
        snapshot::ControlSnapshot,
    },
    joint::control::{Action, Command, OrderKey, Plan},
    journal::{Class, Journal},
    ledger::{Ledger, Trade},
    orders::{Order, Pending},
    risk::RiskMandate,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
    sync::{
        Arc, OnceLock,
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
/// Trading contract identity.
pub const STATE_VERSION: u32 = 285;
mod diagnostics;
mod market_evidence;
pub use market_evidence::DepthEvidence;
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
    /// Concurrent unresolved intents, not lifetime turnover.
    pub requests: crate::request_budget::ManagedRequests,
    pub safety_policy: crate::safety::Policy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_progress: Option<crate::operating_ledger::VolumeProgress>,
}
/// Exchange observations in settlement-money atoms at the reconciled cut.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedAccountCut {
    pub wallet: [i128; 2],
    pub unrealized: [i128; 2],
    /// Total account equity less the bound symbol's isolated equity.
    /// Available balance is already part of the remainder, not an addend.
    pub other_equity: [i128; 2],
    /// Price atoms of the position-risk response's own marking cut.
    pub position_mark: [i64; 2],
}

impl IsolatedAccountCut {
    pub fn position_equity(&self) -> Result<[i128; 2]> {
        for bounds in [self.wallet, self.unrealized, self.other_equity] {
            if bounds[0] > bounds[1] {
                return Err("invalid isolated account bounds".into());
            }
        }
        if self.wallet[0] < 0 || self.position_mark[0] <= 0
            || self.position_mark[0] > self.position_mark[1]
        {
            return Err("invalid isolated wallet or position mark".into());
        }
        Ok([
            self.wallet[0].checked_add(self.unrealized[0]).ok_or("isolated equity overflow")?,
            self.wallet[1].checked_add(self.unrealized[1]).ok_or("isolated equity overflow")?,
        ])
    }
}

/// Margin already frozen by the venue, bound to the exact reconciled
/// ordinary generations. It is never added to equity or spendable cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmedOrderMargin {
    amount: i128,
    sides: [Option<ReservedGeneration>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ReservedGeneration {
    id: u64,
    generation: u64,
    price: i64,
    remaining: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountHealth {
    pub observed_ns: u64,
    pub valid_until_ns: u64,
    pub mark_price: i64,
    pub equity: i128,
    pub free_margin: i128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_orders: Option<ConfirmedOrderMargin>,
    /// The bound position's own equity when the venue margins it in
    /// isolation (Binance ISOLATED: the position's `isolatedWallet` plus
    /// `unRealizedProfit`), in money atoms: what the venue liquidates on.
    /// It must cover maintenance plus the exit reserve
    /// (`Contract::maintenance_and_exit`). None when the account's `equity`
    /// margins the position (cross margin). Left out when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_equity: Option<i128>,
    pub isolated_account: Option<IsolatedAccountCut>,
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
/// Lower bounds of the account after Maker fills booked on a verified
/// account health, until the next verified one (FINAL_SYSTEM_DESIGN
/// 成交后连续控制合同 1-2). `health` keeps the verified health's own
/// observation time, validities and mark; only the amounts the ledger and
/// the admission rule of the filled order determine are rebased
/// (`State::booked_after`). It is never `State::health`: the refresh, the
/// private balance pairing and the deadman renewal still see an account
/// that awaits verification, and only commands whose every reachable
/// prefix lies between the booked position and flat are admitted on it
/// (`State::check_booked_scope`).
#[derive(Debug, Clone)]
struct BookedAccount {
    health: AccountHealth,
    /// Ledger lineage the bounds were derived at. Any later trade or cash
    /// event ends them (`State::account_basis`).
    trades: usize,
    cash_events: usize,
    /// The booked trade whose fee the venue has not reported yet
    /// (TRADE_LITE before its ORDER_TRADE_UPDATE). The bounds apply once
    /// that fee is reported as zero.
    unpriced: Option<u64>,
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
    prepaid: i128,
    credit_reason: &'static str,
}

/// The quantity Core's disposal may reduce (final design §5.2): the
/// position less every same-side quantity that can still execute (an own
/// order, resting or in flight, with a command pending or not); an
/// obligation on the opposite side refuses. `position` is signed and
/// `obligations` are (side, quantity) with side +1 buys, −1 sells, all in
/// one unit (Core: quantity atoms; the model's disposal: lots). The one
/// rule of Core's `exit_reduce` and of the model's `DisposalPolicy`.
pub(crate) fn disposal_available(
    position: i64, obligations: impl IntoIterator<Item = (i64, i64)>,
) -> std::result::Result<i64, &'static str> {
    let side = -position.signum();
    let mut available = position.checked_abs().ok_or("position_overflow")?;
    for (obligation_side, quantity) in obligations {
        if obligation_side != side {
            return Err("own_order_on_opposite_side");
        }
        available = available.saturating_sub(quantity);
    }
    Ok(available)
}

/// A committed record: its journal sequence and the bytes it appended to
/// the WAL (frame and payload), for the release's WAL growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCommit {
    pub sequence: u64,
    pub wal_bytes: u64,
}

/// Frozen support and memory of this release, without fabricated graph counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReleaseMetrics {
    pub binding_bytes: usize,
    pub matured: u64,
}

/// The compatible Model+Value release of one decision (`State::compatible_release`).
struct CompatibleRelease<'a> {
    account: ControlAccountCut,
    memory_h: Option<Vec<Vec<f64>>>,
    model: &'a Arc<Model>,
    /// The WAL record that installed `model`.
    model_install: &'a crate::control::model::Watermark,
    control: &'a ControlSnapshot,
}

// Funded obligations and book support for one live state. A standalone clone or
// restored snapshot must never inherit a proof from a mutable predecessor.
#[derive(Debug, Default)]
struct MakerFunding(Option<OnceLock<Arc<BTreeMap<u64, OwnDisplay>>>>);

impl MakerFunding {
    fn verified(&self) -> Option<&BTreeMap<u64, OwnDisplay>> {
        self.0.as_ref()?.get().map(Arc::as_ref)
    }
}

impl Clone for MakerFunding {
    fn clone(&self) -> Self { Self::default() }
}

// Infeasible quantities are a boundary, not a missing account fact.
enum Funding<T> {
    Funded(T),
    Limited(String),
}
impl<T> Funding<T> {
    fn require(self) -> Result<T> {
        match self {
            Self::Funded(x) => Ok(x),
            Self::Limited(reason) => Err(reason),
        }
    }
}

#[derive(Clone)]
pub(crate) struct QuoteFunding<'a> {
    state: &'a State,
    depth: ExitDepth,
    obligations: BTreeMap<u64, OwnDisplay>,
    health: Option<AccountHealth>,
}

struct ControlAccountCut {
    depth: ExitDepth,
    obligations: BTreeMap<u64, OwnDisplay>,
    reachable: (i64, i64),
    funded_account: Option<(AccountHealth, AccountMargin, i64)>,
}

/// Every reachable prefix must stay between the held position and flat.
/// No pending side may add inventory, even if the joint outcome is flat.
fn only_unwinds(held: i64, low: i64, high: i64) -> bool {
    held != 0 && low <= held && held <= high && low >= held.min(0) && high <= held.max(0)
}

// One executable closing order has a linear worst-price fill loss.
// Sweep loss is convex in residual quantity (successive levels worsen).
// The maximum over all partial fills is therefore at zero or full fill.
// Keep the zero-fill reserve and charge only the excess at full fill.
fn unwind_extra_loss(fill: i128, held_exit: i128, residual_exit: i128) -> Result<i128> {
    let displaced = held_exit.checked_sub(residual_exit)
        .filter(|v| *v >= 0).ok_or("nonmonotone unwind sweep")?;
    Ok((fill - displaced).max(0))
}

#[test]
fn unwind_loss_matches_every_reachable_prefix() {
    // Marginal costs of successive sweep levels, in cash atoms.
    let sweep = [0_i128, 0, 1, 2, 5, 8];
    let exit = |n: usize| sweep[..n].iter().sum::<i128>();
    for held in 1..=sweep.len() {
        for size in 0..=held {
            for gap in 0..=10 {
                let worst = (0..=size).map(|q| gap * q as i128 + exit(held-q)).max().unwrap();
                let extra = unwind_extra_loss(gap * size as i128, exit(held), exit(held-size)).unwrap();
                assert_eq!(exit(held) + extra, worst);
            }
        }
    }
    assert_eq!(unwind_extra_loss(1_400_000, 1_400_000, 0), Ok(0));
    assert!(unwind_extra_loss(0, 1, 2).is_err());
}

/// In one-way mode a pure unwind shares principal with the position.
/// The margin price bounds both the mark and every executable limit, so
/// both the starting notional and the absolute difference after any
/// partial fill are bounded by |held| * margin_price. Do not release
/// principal until reconciliation. All expanding paths still reserve
/// gross obligations and a full opposite quote after an opening fill.
fn margin_reserve_atoms(gross: i64, held: i64, low: i64, high: i64) -> Option<i64> {
    if low > held || high < held || gross < held.checked_abs()? { return None; }
    if only_unwinds(held, low, high) {
        return held.checked_abs();
    }
    let endpoint = low.checked_abs()?.max(high.checked_abs()?);
    Some(gross.max(endpoint.checked_mul(2)?))
}

#[test]
fn counterquote_reserve_covers_either_fill_without_double_counting() {
    assert_eq!(margin_reserve_atoms(443, 0, 0, 443), Some(886));
    assert_eq!(margin_reserve_atoms(443, 0, -443, 0), Some(886));
    assert_eq!(margin_reserve_atoms(886, 0, -443, 443), Some(886));
    assert_eq!(margin_reserve_atoms(500, 443, 386, 443), Some(443));
    assert_eq!(margin_reserve_atoms(500, -443, -443, -386), Some(443));
    assert_eq!(margin_reserve_atoms(442, 221, 0, 221), Some(221));
    assert_eq!(margin_reserve_atoms(442, -221, -221, 0), Some(221));
    assert_eq!(margin_reserve_atoms(443, 221, -1, 221), Some(443));
    assert_eq!(margin_reserve_atoms(443, 221, 0, 222), Some(444));
    assert_eq!(margin_reserve_atoms(500, 443, 443, 500), Some(1000));
    assert_eq!(margin_reserve_atoms(i64::MAX, 0, 0, i64::MAX), None);
}

impl AccountMargin {
    fn at_position(health: &AccountHealth, held_atoms: i64) -> Self {
        let eligible = health.equity.max(0);
        Self {
            equity: eligible,
            free_margin: health.free_margin.min(eligible),
            held_atoms: held_atoms.saturating_abs(),
            prepaid: 0,
            credit_reason: "no verified order credit",
        }
    }

    pub(crate) fn reserve_loss(&mut self, loss: i128) -> Result<()> {
        self.equity = self
            .equity
            .checked_sub(loss)
            .ok_or("loss reserve equity overflow")?;
        self.free_margin = self
            .free_margin
            .checked_sub(loss)
            .ok_or("loss reserve margin overflow")?;
        Ok(())
    }

    /// Whether the account carries the reachable obligations: their margin
    /// at `margin_price` on `reserved_atoms` plus the safety exit liability of
    /// the reachable inventory (`exit[0]`, `State::exit_liability`) against
    /// equity, and the margin added beyond the held position plus the exit
    /// liability added beyond the held position's own (`exit[1]`) against
    /// free margin. The sweep cost is convex in the quantity, so the
    /// difference of the two liabilities is the marginal one, never less
    /// than the liability of the added quantity alone.
    fn check_obligations(
        &self,
        contract: &Contract,
        margin_price: i64,
        reserved_atoms: i64,
        exit: [i128; 2],
    ) -> Result<Funding<()>> {
        let [reachable_exit, held_exit] = exit;
        let added_exit = reachable_exit.checked_sub(held_exit).ok_or("exit liability overflow")?.max(0);
        let required = |gross| contract.margin_requirement(contract.notional(margin_price, gross)?);
        let total = required(reserved_atoms)?;
        let margin = total.checked_add(reachable_exit).ok_or("margin reserve overflow")?;
        let principal = if self.held_atoms == 0 { total }
            else if reserved_atoms <= self.held_atoms { 0 }
            else { required(reserved_atoms - self.held_atoms)? };
        let unpaid = principal - self.prepaid.min(principal);
        let added_margin = unpaid
            .checked_add(added_exit).ok_or("incremental margin overflow")?;
        if margin > self.equity {
            return Ok(Funding::Limited("reachable prefix exceeds equity".into()));
        }
        if added_margin > self.free_margin {
            let cause = if self.free_margin < 0 {
                "fill loss exceeds available margin"
            } else if unpaid > self.free_margin {
                "principal"
            } else {
                "exit reserve"
            };
            let credit = self.credit_reason;
            return Ok(Funding::Limited(format!("incremental obligation exceeds available margin ({cause}, {credit}, shortfall_atoms={}, money_decimals={})",
                added_margin.abs_diff(self.free_margin), contract.money_decimals)));
        }
        Ok(Funding::Funded(()))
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
    /// Fully executed order. The amendment or crossed-book cancel outcome remains unobservable.
    TerminalUnknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum CommandOrigin { Economic, CrossedBook, Protective, SafeExit }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    pub origin: CommandOrigin,
    /// Live diagnostics only. Never used for authorization or recovery.
    #[serde(skip)]
    pub protection_reason: Option<String>,
    /// Context only for a protective command, never its authorization.
    pub decision_sequence: Option<u64>,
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
    pub prepared_working_cut: Option<PreparedCut>,
}
/// Components are bound separately so a durable withdrawal records
/// which fact changed. Only a refresh timestamp is outside the sweep key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedCut {
    peer: Option<u64>,
    book: String,
    market: String,
    position: (bool, i64),
    orders: String,
    commands: String,
    sweep: (Option<u64>, Option<u64>, Option<u64>),
    execution: String,
}
impl PreparedCut {
    fn verify(&self, current: &Self) -> Result<()> {
        let changed = if self.book != current.book { "book epoch or validity" }
            else if self.market != current.market { "model identity, formation or degradation" }
            else if self.position != current.position { "confirmed inventory" }
            else if self.orders != current.orders { "working generation, price, fill or pending action" }
            else if self.commands != current.commands { "other command status" }
            else if self.sweep != current.sweep { "venue sweep or conditional order count" }
            else if self.execution != current.execution { "execution belief" }
            else { return Ok(()); };
        Err(format!("prepared Maker facts changed before send: {changed}"))
    }
}

// Post, Cancel and Amend have distinct handoff populations. The ring
// limits retained observations, never the TTL or the economic decision.
#[derive(Debug, Clone, Default, PartialEq)]
struct Delivery {
    protection: std::collections::VecDeque<Option<u64>>,
    protection_ns: Option<u64>,
    single: [std::collections::VecDeque<Option<u64>>;3],
    paired: [[std::collections::VecDeque<Option<u64>>;3];3],
}
impl Delivery {
    fn record(samples: &mut std::collections::VecDeque<Option<u64>>, delay: Option<u64>) {
        if samples.len() == 128 { samples.pop_front(); }
        samples.push_back(delay);
    }
    // REST protection has no economic command certificate. Keep it out
    // of the WS Cancel law. A failed cancellation has no finite stop.
    fn observe_protection(&mut self, delay: Option<u64>) {
        Self::record(&mut self.protection, delay);
        let mut sample = [u64::MAX; 128];
        for (out, observation) in sample.iter_mut().zip(&self.protection) {
            *out = observation.unwrap_or(u64::MAX);
        }
        let n = self.protection.len();
        let median = *sample[..n].select_nth_unstable(n / 2).1;
        self.protection_ns = (median != u64::MAX).then_some(median);
    }
}
fn delivery_op(intent: &Intent) -> usize {
    crate::control::model::CommandOperation::from_action(&intent.command.action)
        .expect("ordinary commands exclude protective reductions").index()
}

impl Intent {
    fn recoverable_cancel(&self) -> bool {
        self.previous_price.is_none() && match self.origin {
            CommandOrigin::Economic => self.is_ordinary(),
            CommandOrigin::Protective | CommandOrigin::CrossedBook => !self.is_ordinary(),
            CommandOrigin::SafeExit => false,
        }
    }

    /// An ordinary command: one the economic decision made (it carries its
    /// decision certificate). It goes over the ordinary command connection
    /// (ws-fapi); a protective one (no certificate) over its own REST path.
    pub fn is_ordinary(&self) -> bool {
        self.decision_certificate.is_some()
    }

    /// The request-cost kind its Attempt is admitted under
    /// (`ManagedRequests::command_costs`): an ordinary cancel is a ws-fapi
    /// `order.cancel` ("ws_cancel", the WebSocket API's own weight), a
    /// protective one a REST cancel ("cancel"); a post, an amendment and a
    /// reduction cost the same on either transport.
    pub fn cost_kind(&self) -> (&'static str, crate::request_budget::Purpose) {
        use crate::request_budget::Purpose;
        match &self.command.action {
            Action::Post { .. } => ("place", Purpose::IncreaseRisk),
            Action::Amend { .. } => ("amend", Purpose::IncreaseRisk),
            Action::Cancel { .. } if self.is_ordinary() => ("ws_cancel", Purpose::Safety),
            Action::Cancel { .. } => ("cancel", Purpose::Safety),
            Action::Reduce { .. } => ("reduce", Purpose::Safety),
        }
    }

    fn has_retired_send_state(&self) -> bool {
        matches!(self.status, CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned | CommandStatus::TerminalUnknown)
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
/// Bind both measured operation clocks before Prepare creates local orders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakerPricing {
    horizon_ns: u64,
    amend: [bool;2],
    endogenous: bool,
    planned_prices:[i64;2],
    check_planned:[bool;2],
    cancel_ns:u64,
}
// A forecast schedules repricing. Only evidence/authorization expiry
// (with the measured withdrawal reserve) forces a resting order off-book.
fn maker_cutoff(review: u64, hard: u64, cancel: u64) -> u64 {
    review.min(hard.saturating_sub(cancel))
}

#[test]
fn maker_lease_respects_both_authority_and_market_evidence() {
    assert_eq!(maker_cutoff(200, 400, 150), 200);
    assert_eq!(maker_cutoff(200, 270, 150), 120);
    assert_eq!(maker_cutoff(200, 140, 150), 0);
}

impl MakerPricing {
    fn of(decision: &crate::control::select::Decision) -> Option<Self> {
        let target=decision.target.as_deref()?;
        let fair=&target.fair;
        Some(Self {
            horizon_ns:fair.horizon_ns, amend:fair.amend?, endogenous:fair.excitation_dominant,
            cancel_ns:fair.timing.iter().find(|t|t.operation==1)?.last_ns,
            planned_prices:target.price_ticks,
            check_planned: [0,1].map(|s| target.deferred[s].is_none()
                && matches!(target.sides[s], crate::control::quote::Side::Quote { .. })),
        })
    }
}

/// The decision evidence a risk-increasing intent was prepared under: the
/// installed model, the control snapshot, the
/// decision record, and its review deadline. Checked again before every send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCertificate {
    pub pricing: Option<MakerPricing>,
    pub model_sha256: String,
    pub basis_sha256: String,
    /// Binds the selected action and its full advantage interval in the Decision WAL event.
    pub decision_sha256: String,
    pub checked_ns: u64,
    pub expires_ns: u64,
    pub risk_increasing: bool,
    /// The Core epoch of the decision (`EpochTrace::core_cut`): every
    /// Attempt and Send of the command resolves to the WAL record its
    /// decision read.
    pub core_cut: crate::control::model::Watermark,
}
/// One committed decision of the Trader (final design §9, §14.2): the
/// evaluated active set, the choice, the plan it prepared (if authorized to
/// send) and the review it is held to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    /// State sequence the decision was evaluated at.
    pub sequence: u64,
    /// The decision's Core, Model and Value epochs (final design §6.2).
    pub epochs: crate::control::snapshot::EpochTrace,
    pub decision: Decision,
    /// The plan the chosen candidate prepares; empty for Keep, Unknown or a
    /// session without send authorization.
    pub plan: Plan,
    #[serde(deserialize_with = "crate::required_option")]
    pub certificate: Option<DecisionCertificate>,
    /// When the decision lapses: the end of its cut's market applicability
    /// or a calendar node (`State::decide`).
    pub review_ns: u64,
    /// When a new decision is due without a new event: `review_ns`, or
    /// earlier at a request window reset that may make another plan legal
    /// (`decision_review_at`). Never later than `review_ns`.
    pub reevaluate_ns: u64,
    /// The session held send authorization when it decided.
    /// Fingerprint of the order and command facts at the decision.
    pub execution_signature: String,
    /// Fingerprint of the market and account facts relevant to quote valuation.
    pub economic_observation: String,
    /// Published transition cut when this record authorizes a working change.
    #[serde(deserialize_with = "Option::deserialize")]
    pub working_transition_cut: Option<String>,
    /// The sequence of the `ServiceIdentity` record of the run that decided:
    /// the source and the approved configuration it was decided under.
    #[serde(deserialize_with = "crate::required_option")]
    pub service_identity_sequence: Option<u64>,
}
impl DecisionRecord {
    pub fn sha256(&self) -> Result<String> {
        crate::joint::controller::fingerprint(&self.decision)
    }
}
/// Live print statistics for queue sizing and the latest trade boundary.
/// Positions are `State::sequence` values (the kernel's applied-event
/// count), not journal record sequences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Excitation {
    Trade(Arc<crate::facts::PublicTrade>, Option<u64>),
    Depth(u64, Arc<Vec<(crate::joint::hawkes::EventKind, i64)>>),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Replay {
    floor: u64,
    prior_trade: Option<u64>,
    events: imbl::Vector<(u64, Excitation)>,
}

impl Replay {
    fn push(&mut self, sequence: u64, event: Excitation) {
        if self.events.len() == PublicPrints::CAPACITY
            && let Some((seq, dropped)) = self.events.pop_front()
        {
            self.floor = seq.saturating_add(1);
            if let Excitation::Trade(t, _) = dropped {
                self.prior_trade = Some(t.receive_ns);
            }
        }
        self.events.push_back((sequence, event));
    }

    fn prior(&self, cut: u64) -> Option<u64> {
        self.events.iter().rev().find_map(|(seq, event)| match event {
            Excitation::Trade(t, _) if *seq < cut => Some(t.receive_ns),
            _ => None,
        }).or(self.prior_trade)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicPrints {
    replay: Replay,
    /// Latest accepted depth packet, keyed by canonical book sequence.
    pub depth_packet: Option<(u64, u64, std::sync::Arc<Vec<(crate::joint::hawkes::EventKind, i64)>>)>,
    pub trade_distance: Option<u64>,
    // Exchange milliseconds -> native book id and external bid/ask ticks.
    // An unresolved side blocks use of any older quote on that side.
    touch_history: imbl::OrdMap<u64,(u64,[Option<i64>;2])>,
    pub from_sequence: u64,
    /// (state sequence when applied, trade), oldest first.
    pub trades: imbl::Vector<(u64, Arc<crate::facts::PublicTrade>)>,
}
impl PublicPrints {
    /// Trades kept at most; older ones leave and move `from_sequence` up.
    pub const CAPACITY: usize = 8192;
    fn reset_depth(&mut self, next: u64) {
        self.depth_packet = None;
        self.touch_history.clear();
        self.replay = Replay {
            floor: next,
            prior_trade: self.trades.back().map(|(_,t)| t.receive_ns),
            events: Default::default(),
        };
    }
    fn restart(&mut self, from_sequence: u64) {
        self.from_sequence = from_sequence;
        self.replay = Replay::default();
        self.trades.clear();
        self.depth_packet = None;
        self.trade_distance = None;
        self.touch_history.clear();
    }
    fn note_touch(&mut self, ms: u64, id: u64, mut top: [Option<i64>; 2]) {
        if let Some(&(old, prior)) = self.touch_history.get(&ms) {
            if old > id { return; }
            if old == id {
                // Same native update on L1 and L2: neither is entitled to
                // override contradictory or ambiguous external liquidity.
                for side in 0..2 {
                    if top[side] != prior[side] { top[side] = None; }
                }
                if top == prior { return; }
            }
        }
        self.touch_history.insert(ms, (id, top));
        if self.touch_history.len() > Self::CAPACITY
            && let Some(&(oldest, _)) = self.touch_history.get_min()
        {
            self.touch_history.remove(&oldest);
        }
    }
    fn distance_before(&self,ms:u64,side:i8,price:i64)->Option<u64>{
        let (_,(_,top))=self.touch_history.range(..ms).next_back()?;
        let distance=match side{
            1=>price.checked_sub(top[1]?)?,
            -1=>top[0]?.checked_sub(price)?,
            _=>return None,
        };
        u64::try_from(distance).ok()
    }
    fn record(&mut self, sequence: u64, trade: &crate::facts::PublicTrade) {
        if self.trades.len() >= Self::CAPACITY
            && let Some((seq, _)) = self.trades.pop_front()
        {
            self.from_sequence = self.from_sequence.max(seq.saturating_add(1));
        }
        let trade = Arc::new(trade.clone());
        self.replay.push(sequence, Excitation::Trade(trade.clone(), self.trade_distance));
        self.trades.push_back((sequence, trade));
    }
    /// Both the state suffix and the journal authentication cut must survive.
    pub fn covers_publication(&self, cut: u64, through: u64, head: u64) -> bool {
        self.covers_since(cut) && head.checked_sub(through)
            .is_some_and(|lag| lag < Engine::APPENDED_CUTS as u64)
    }
    pub fn covers_since(&self, cut: u64) -> bool {
        cut >= self.from_sequence.max(self.replay.floor)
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
    /// The omitted prehistory's cut while its mean is not yet in `h`
    /// (`MarketState::omitted_prehistory_from_ns`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_prehistory_from_ns: Option<u64>,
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
    /// Emergency Action::Reduce only. A sub-notional Post remains a maker
    /// throughout its lifetime, including recovery and protective cancellation.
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
    #[serde(deserialize_with = "crate::required_option")]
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
    /// Built-in reasons that require inventory to be reduced: margin
    /// coverage, a stop (the stop cancels every ordinary order and reduces
    /// the inventory to zero with reduce-only orders before it exits) and a
    /// watchdog takeover. Every other reason (model faults, stale inputs,
    /// private-stream or driver faults, unknown operator reasons) only
    /// cancels and stops new risk; an operator flattens with `TripReduce`.
    pub fn of(reason: &str) -> Self {
        match reason {
            MARGIN_COVERAGE_HALT
            | SHUTDOWN_HALT
            | WATCHDOG_TAKEOVER_HALT => Self::Reduce,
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

/// Every record of the Core journal, and every transition of the state.
///
/// The type parameters are the values an event embeds whole and that are
/// encoded apart from the rest of its record: the control snapshot `C`,
/// the model of a switch `M`, the decision record `D`, the raw service
/// response `R` and the evidence frame `F`. `Event` is the enum with the
/// values themselves; the same definition with a placeholder in their
/// place gives the surrounding text used by the encoder.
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
    /// Matched heartbeat on the private stream or the aggregate trade stream.
    /// Transport evidence only. Never an execution, order ACK or health grant.
    StreamRoundTrip { private: bool, ns: u64 },
    /// A successful, timely account read on the actual order-entry socket.
    /// The timing and completion share a WAL record, so processing cannot count
    /// a raw, abandoned or already resolved response as a clock sample.
    WsAccountAnswered {
        id: u64,
        evidence_hash: String,
        sent_ns: u64,
        receive_ns: u64,
        timeout_ns: u64,
    },
    ServiceResult {
        id: u64,
        evidence_hash: Option<String>,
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
    /// The first complete cut after a clean stop can open the next ledger
    /// period while the previous shutdown halt is still mandatory. Only
    /// ClearTrip, separately journaled against the same hash, removes it.
    ResumeReconciliation(Box<crate::recovery::Snapshot>),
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
    /// model memory must still describe the latest accepted trade.
    InstallModel {
        model: M,
        now_ns: u64,
        #[serde(deserialize_with = "crate::required_option")]
        memory_cut: Option<u64>,
        cuts_verified: bool,
    },
    /// Ends the installed model's epoch: the model, its market state, its
    /// control snapshot and its last decision leave the state; the public
    /// sources take a new history origin. Refused while an order or command
    /// is unresolved.
    RetireModel {
        reason: String,
        #[serde(deserialize_with = "crate::required_option")]
        replacement_market: Option<ReplacementMarket>,
        now_ns: u64,
    },
    /// Install or replace the immutable control snapshot of the installed
    /// model (final design §11). Replaces no fact and prepares no command.
    InstallControl {
        snapshot: C,
        now_ns: u64,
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
        #[serde(skip)]
        reason: Option<String>,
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
    AuthorizeHandback { promoted_sequence: u64 },
    Health(AccountHealth),
    /// Host-derived memory admission for the two K8 correction indexes.
    CalibrationIndexBudget { bytes_per_index: u32 },
    HealthSystem {
        health: crate::health::SystemHealth,
        receive_ns: u64,
    },
    Prepare {
        origin: CommandOrigin,
        plan: Plan,
        now_ns: u64,
        expires_ns: u64,
    },
    Attempt {
        command_id: u64,
        peer: Option<u64>,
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
    /// Optional scheduling evidence. This cannot change the contract,
    /// mandate, request counters or execution permissions.
    VolumeProgress(Option<crate::operating_ledger::VolumeProgress>),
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
    ExpireUnsent {
        now_ns: u64,
    },
    /// Withdraw an unsent Maker command whose originating feedback right has
    /// lapsed, or a prepared quote that no longer passes exchange eligibility.
    WithdrawUnsent {
        command_id: u64,
        now_ns: u64,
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
        residual: i128,
        /// A transfer, conversion or bonus: booked as cash, but no trading
        /// gain or loss, so excluded from trading P&L. Left out when false.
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
    BeginSession,
    /// New statistical origin for a fenced primary. Preserve the execution
    /// epoch while orders, terminal reports or commands are outstanding.
    BeginWarmup,
    /// Final durable result after workers stop and Core records are committed.
    ServiceStopped { clean: bool },
    /// What this run of the service is: the source commit its binary was
    /// built from, whether that tree was clean, and the SHA-256 of the
    /// approved configuration file it loaded. Committed once at each start.
    ServiceIdentity {
        allocation_floor: u64,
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
    /// Statistical origin for public-only learning with no execution mandate.
    BeginPublicStudy,
}
/// Halt latched when the service is asked to stop.
pub const SHUTDOWN_HALT: &str = "shutdown_requested";
/// The position's margin buffer crossed zero (own equity below its
/// requirement): latched, cleared only by the operator after review.
pub const MARGIN_CROSSING_HALT: &str = "margin_buffer_crossed";
/// The last committed account cut cannot fund its margin and exit obligations.
pub const MARGIN_COVERAGE_HALT: &str = "margin_coverage_insufficient";
/// Real facts remain committed when a derived risk amount is unrepresentable.
pub const RISK_NUMERIC_HALT: &str = "risk_numeric_unavailable";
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
impl VenueSweep {
    fn execution_key(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        (self.ordinary_ns, self.algo_ns, self.open_algo_orders)
    }
}

#[test]
fn sweep_refresh_preserves_send_identity_but_changes_in_obligations_do_not() {
    let mut sweep = VenueSweep { ordinary_ns: Some(1), algo_ns: Some(2),
        open_algo_orders: Some(0), algo_checked_ns: Some(3) };
    let key = sweep.execution_key();
    sweep.algo_checked_ns = Some(4);
    assert_eq!(key, sweep.execution_key());
    sweep.open_algo_orders = Some(1);
    assert_ne!(key, sweep.execution_key());
    sweep.open_algo_orders = Some(0);
    sweep.ordinary_ns = Some(5);
    assert_ne!(key, sweep.execution_key());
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OwnDisplay {
    side: i64,
    prices: OwnPrices,
    size: i128,
}

/// The distinct prices (atoms) one own obligation may execute at, ascending:
/// its own and, while an amendment is unresolved, the amendment's new and
/// previous prices (`State::own_displayed_contribution`). An order has at
/// most one command pending, so at most three; held inline (no allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OwnPrices {
    len: u8,
    prices: [i64; 3],
}

impl OwnPrices {
    fn one(price: i64) -> Self {
        Self { len: 1, prices: [price, 0, 0] }
    }

    fn insert(&mut self, price: i64) -> Result<()> {
        let len = usize::from(self.len);
        let at = match self.prices[..len].binary_search(&price) {
            Ok(_) => return Ok(()),
            Err(at) => at,
        };
        if len == self.prices.len() {
            return Err("own obligation has more than three prices".into());
        }
        self.prices.copy_within(at..len, at + 1);
        self.prices[at] = price;
        self.len += 1;
        Ok(())
    }

    fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.prices[..usize::from(self.len)].iter().copied()
    }
}

/// The own executable obligations a risk or quote check reads: the state's
/// (`base`, `State::execution_obligations`) with a candidate plan's prepared
/// commands over them (`overlay`: the obligation of each order the plan
/// posts or amends once its command is prepared; one entry per order). The
/// legal domain of a live decision reads the state as preparing the plan
/// would leave it without copying the state (`State::check_live_plan`).
#[derive(Clone, Copy)]
struct Obligations<'a> {
    base: &'a BTreeMap<u64, OwnDisplay>,
    overlay: &'a [(u64, OwnDisplay)],
    // Only the resting risk review can carry a retired leg as a liability.
    retired: Option<u64>,
}

impl<'a> Obligations<'a> {
    fn of(base: &'a BTreeMap<u64, OwnDisplay>) -> Self {
        Self { base, overlay: &[], retired: None }
    }

    fn iter(self) -> impl Iterator<Item = (u64, &'a OwnDisplay)> {
        let overlay = self.overlay;
        self.base.iter()
            .filter(move |(id, _)| !overlay.iter().any(|(touched, _)| touched == *id))
            .map(|(&id, display)| (id, display))
            .chain(overlay.iter().map(|(id, display)| (*id, display)))
    }

    fn len(self) -> usize {
        self.iter().count()
    }
}

/// What the market covariates were last observed on (`State::refresh_market`):
/// the installed law, the canonical depth inside coverage, the own displayed
/// quantities and the public coverage. Equal inputs
/// give equal covariates, so they are not recomputed.
#[derive(Debug, Clone)]
struct MarketInputs {
    model: Arc<Model>,
    book: crate::facts::Book,
    own_displayed: Arc<BTreeMap<(i64, i64), i128>>,
    certain: Arc<BTreeMap<(i64, i64), i128>>,
    gap: bool,
}

impl MarketInputs {
    // Borrow the committed inputs until we know the cache has changed.
    fn same(&self, model:&Arc<Model>, book:&crate::facts::Book, own:&OwnDisplayedIndex, gap:bool) -> bool {
        Arc::ptr_eq(&self.model, model)
            && self.book.sequence == book.sequence
            && self.book.shares_queue_depth(book)
            && Arc::ptr_eq(&self.own_displayed, &own.totals)
            && Arc::ptr_eq(&self.certain, &own.certain)
            && self.book.epoch == book.epoch
            && self.gap == gap
    }
}

/// The own orders' part of the public book, at each (side, price atoms),
/// in two bounds (final design §4.3): whether an own order shows on the
/// venue's book is only known once the venue confirms it.
/// - `totals` (upper): every order that may show, at every price it may
///   show at: unconfirmed placements, unresolved amendments at both prices,
///   cancels in flight in full.
/// - `certain` (lower): what certainly shows: a confirmed order with no
///   command pending at its price; an order with an amendment pending shows
///   nothing certainly when the amendment moves its price, and
///   min(total, new total) − filled at its price when it only changes the
///   size; nothing of an unconfirmed placement or of an order being
///   cancelled.
/// A level where the two differ is ambiguous: the public book there mixes
/// own and external quantity in a way nothing observed separates.
///
/// The model-support gate (live decision, send boundary, control inputs)
/// requires the market in the support under both bounds. The market
/// covariates read the upper bound and are not censored: the effect of a
/// command in flight is represented by the kernel's phase laws, and the
/// control cut subtracts only the quantity confirmed on the book, so a
/// command in flight never stops a decision. Learning, which never acts,
/// censors the ambiguous levels (`State::own_display_ambiguous`).
#[derive(Debug, Clone, Default)]
struct OwnDisplayedIndex {
    orders: imbl::OrdMap<u64, OwnDisplay>,
    totals: Arc<BTreeMap<(i64, i64), i128>>,
    remaining_by_side: [i128; 2],
    certain_orders: imbl::OrdMap<u64, OwnDisplay>,
    certain: Arc<BTreeMap<(i64, i64), i128>>,
}

fn replace_own_display(
    orders: &mut imbl::OrdMap<u64, OwnDisplay>, totals: &mut Arc<BTreeMap<(i64, i64), i128>>,
    id: u64, next: Option<OwnDisplay>,
) -> Result<Option<OwnDisplay>> {
    let totals = Arc::make_mut(totals);
    let previous = orders.remove(&id);
    if let Some(previous) = previous {
        for price in previous.prices.iter() {
            let key = (previous.side, price);
            let size = totals.get_mut(&key).ok_or("missing own displayed level")?;
            *size = size.checked_sub(previous.size).ok_or("own displayed size overflow")?;
            if *size == 0 {
                totals.remove(&key);
            }
        }
    }
    if let Some(next) = next {
        for price in next.prices.iter() {
            let size = totals.entry((next.side, price)).or_default();
            *size = size.saturating_add(next.size);
        }
        orders.insert(id, next);
    }
    Ok(previous)
}

impl OwnDisplayedIndex {
    fn replace(&mut self, id: u64, next: Option<OwnDisplay>, certain: Option<OwnDisplay>) -> Result<()> {
        if self.certain_orders.get(&id) != certain.as_ref() {
            replace_own_display(&mut self.certain_orders, &mut self.certain, id, certain)?;
        }
        if self.orders.get(&id) == next.as_ref() {
            return Ok(());
        }
        if let Some(previous) = replace_own_display(&mut self.orders, &mut self.totals, id, next)? {
            self.remaining_by_side[usize::from(previous.side < 0)] -= previous.size;
        }
        if let Some(next) = next {
            let remaining = &mut self.remaining_by_side[usize::from(next.side < 0)];
            *remaining = remaining.checked_add(next.size).ok_or("own remaining quantity overflow")?;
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
    prepared_ticker: Option<Option<u64>>,
    continuous_prints: Option<(u64, u64)>,
    depth_ms: Option<u64>,
    commands: imbl::OrdMap<u64, Intent>,
    orders: imbl::OrdMap<u64, ManagedOrder>,
    book: crate::facts::Book,
    tick: i64,
    lot: i64,
}

#[derive(Debug,Clone)]
pub struct State {
    /// Cleared by every subsequent mutation, including restart.
    pub service_stop: Option<ServiceStop>,
    /// Consumed from the final record of the preceding run by BeginSession.
    pub previous_service_stop: Option<ServiceStop>,
    /// The identity of the running service (`Event::ServiceIdentity`).
    pub service_identity: Option<ServiceIdentity>,
    /// Source continuity only. Never authorizes a running session.
    previous_source_commit: Option<String>,
    pub source_epochs: Arc<BTreeMap<String, u64>>,
    pub public_sources: imbl::OrdMap<String, crate::input::PublicCursor>,
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    pub funding_history: Option<crate::facts::FundingHistory>,
    pub authority_sources: BTreeMap<String, crate::input::AuthorityObservation>,
    pub authority_faults: BTreeMap<String, String>,
    pub reference_price: Option<crate::facts::OfficialMark>,
    pub official_mark: Option<crate::facts::OfficialMark>,
    pub last_service_id: u64,
    pub model_fault: Option<String>,
    /// Why filtering/decisions are unavailable; no elapsed wait clears this.
    pub model_unavailable: Option<String>,
    /// Trained market law authenticated before retiring the prior basis.
    pub replacement_market: Option<ReplacementMarket>,
    /// Durable count of available -> unavailable transitions in this WAL.
    pub model_outages: u64,
    /// Clock the installed model's market state was formed at.
    pub model_since_ns: Option<u64>,
    pub services: imbl::OrdMap<u64, crate::service::Record>,
    pub adapter_binding: Option<String>,
    /// Shared: Core copies its state for every transaction and the
    /// configuration changes only when the contract is replaced.
    pub config: Arc<Config>,
    contract_identity: OnceLock<String>,
    authorization_identity: OnceLock<String>,
    complete_mandate: OnceLock<std::result::Result<(), String>>,
    pub ledger: Ledger,
    pub book: crate::facts::Book,
    pub orders: imbl::OrdMap<u64, ManagedOrder>,
    order_indexes: OnceLock<OrderIndexes>,
    own_displayed: OnceLock<Result<OwnDisplayedIndex>>,
    execution_signature_cache: OnceLock<std::result::Result<String, String>>,
    economic_observation_cache: OnceLock<(usize, std::result::Result<String, String>)>,
    working_transition_cut_cache: OnceLock<Result<String>>,
    maker_funding: MakerFunding,
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    settled_reports: crate::ledger::cold::Index<u64, TerminalReport>,
    settled_native_terminals: Vec<SettledNativeTerminal>,
    unsettled_terminal_ids: OnceLock<imbl::OrdSet<u64>>,
    pub commands: imbl::OrdMap<u64, Intent>,
    identity_watermarks: IdentityWatermarks,
    /// Exclusive ID bounds at BeginWarmup, independent of ledger retention.
    learning_origin: Option<IdentityWatermarks>,
    pending_command_index: OnceLock<PendingCommandIndex>,
    pub health: Option<AccountHealth>,
    /// See `BookedAccount`. None whenever `health` is verified.
    booked: Option<BookedAccount>,
    pub system_health: Option<crate::health::SystemHealth>,
    /// WAL-ordered budget for new K8 samples. None: no budget granted yet,
    /// sampling paused.
    calibration_index_budget: Option<u32>,
    /// The installed released model (final design §10): shared, immutable.
    pub model: Option<Arc<Model>>,
    /// The public market state under the installed model: analytic Hawkes
    /// memory, covariates and coverage (`MarketState::apply`).
    pub market: Option<Arc<MarketState>>,
    realized: realized::Realized,
    market_inputs: Option<MarketInputs>,
    /// The conditional execution belief over own orders (`ExecutionBelief::condition`).
    pub execution: ExecutionBelief,
    execution_inputs: Option<ExecutionInputs>,
    /// The immutable control snapshot the decisions read (final design §11).
    pub control: Option<Arc<ControlSnapshot>>,
    model_cuts_verified: bool,
    control_cuts_verified: bool,
    /// Public training and scoring cuts from the latest verified installation.
    /// They are retained independently of the active model and control rights.
    market_cut_receipt: Option<MarketCutReceipt>,
    /// The preceding receipt, kept during the handoff between model publications.
    previous_market_cut_receipt: Option<MarketCutReceipt>,
    /// Publication time of the most recently withdrawn control snapshot.
    control_withdrawn_through_ns: Option<u64>,
    /// The last committed decision and the review it is held to.
    pub last_decision: Option<Arc<DecisionRecord>>,
    /// Last positively reviewed maker validity, independent of worker and cache invalidations.
    pub maker_valid_until_ns: [Option<u64>;2],
    // Process-local empirical write clocks, including the WAL barrier.
    delivery: Arc<Delivery>,
    pair_withdrawals: BTreeMap<String,u64>,
    /// The analytic Hawkes memory of a retired epoch, kept for the next
    /// model whose exponential basis, mark maps and channel identities are
    /// the same (final design §11): only the baseline, excitation weights or
    /// mark law changed, so the memory is reused and no warm-up is repeated.
    pub carried_memory: Option<CarriedMemory>,
    /// Accepted public trades since the last history origin. Retained
    /// across covered basis changes, with an explicit evicted prefix.
    pub public_prints: PublicPrints,
    /// Configured protective cancel lifetime, committed before evaluating actions.
    pub feedback_cancel_ttl_ns: u64,
    /// Durable cancel obligation retained across receipts and process restart.
    pub protective_cancel_ttl_ns: Option<u64>,
    /// Live diagnostics only. Never used for authorization or recovery.
    pub protection_reason: Option<String>,
    /// Model epochs installed on this journal (`InstallModel`).
    pub model_epoch: u64,
    /// The Core WAL record (journal sequence and chain hash) of the
    /// `InstallModel` or `SwitchModel` that installed the current model:
    /// the decision's Model epoch (`EpochTrace::model_install`). Bound by
    /// the writer once that record joined the chain; cleared
    /// with the model.
    pub model_install: Option<crate::control::model::Watermark>,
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
    pub recovery: Option<crate::recovery::Report>,
    pub handback_sequence: Option<u64>,
    pub operating_opening: Option<OperatingOpening>,
    pub operating_ledger: crate::operating_ledger::OperatingLedger,
    pub transport_evidence: imbl::OrdMap<u64, String>,
    pub requests: crate::request_budget::ManagedRequests,
    pub last_public_trade: Option<crate::facts::PublicTrade>,
    pub last_ticker: Option<crate::facts::Ticker>,
    /// The ledger position agreed with a complete account snapshot and no
    /// trip, timeout, restart or rule change has cast doubt on it since.
    /// Own fills keep it true: they move ledger and account together.
    pub position_confirmed: bool,
    /// Active halts declared with `TripReduce`.
    pub reduce_halts: BTreeSet<String>,
    /// Position, receipt time and action of the most recent disputed reduction.
    last_reduce_refusal: Option<(i64, u64, Action)>,
    // Independent high-water marks for non-RPI (or unclassified) prints.
    // An unrelated later print must not clear an earlier side's uncertainty.
    service_through_ms: [Option<u64>; 2],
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
    /// Assigned from the committed reconciliation frame.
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
            (Some(mark), position) if position != 0 => Some(mark.position_value_18(contract, position)?),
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
    #[serde(deserialize_with = "crate::required_option")]
    pub residual: Option<crate::facts::SubAtoms>,
}

impl OperatingMark {
    fn position_value_18(&self, contract: &Contract, position: i64) -> Result<i128> {
        let mark = crate::facts::OfficialMark {
            price_atoms: self.price_atoms, receive_ns: self.receive_ns, residual: self.residual,
        };
        if !mark.valid() { return Err("invalid operating Mark".into()); }
        if position == 0 { return Ok(0); }
        // price_18 × position × money atoms per product / 10^money_decimals.
        // Cancel the denominator before multiplying to avoid intermediate
        // overflow and refuse amounts finer than settlement precision.
        const _: () = assert!(crate::facts::MARK_EXACT_SCALE == crate::RESIDUAL_DECIMALS);
        let mut factors = [mark.exact_atoms()?, i128::from(position), contract.notional_multiplier()?];
        let mut denominator = 10_i128.pow(u32::from(contract.money_decimals));
        for factor in &mut factors {
            if denominator == 1 { break; }
            let (mut a, mut b) = (denominator, factor.rem_euclid(denominator));
            while b != 0 { (a, b) = (b, a % b); }
            *factor /= a;
            denominator /= a;
        }
        if denominator != 1 { return Err("Mark value exceeds settlement precision".into()); }
        factors.into_iter().try_fold(1_i128, i128::checked_mul)
            .ok_or_else(|| "operating Mark value overflow".into())
    }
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

/// One committed trading-wealth observation in settlement currency.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EconomicWealth {
    pub x_receive_ns: Option<u64>,
    pub mark_receive_ns: Option<u64>,
    trading_cash_18: i128,
    inventory_x: crate::control::interval::Interval,
    inventory_m: Option<crate::control::interval::Interval>,
    pub trading_wealth_x: crate::control::interval::Interval,
    pub trading_wealth_m: Option<crate::control::interval::Interval>,
    pub basis: Option<crate::control::interval::Interval>,
}

impl EconomicWealth {
    /// Reconcile the two wealth coordinates when both endpoint bases are
    /// covered. Both enclosures use the same capital-neutral ledger cash.
    pub fn change_x_from(self, opening: Self) -> Result<crate::control::interval::Interval> {
        use crate::control::reward::booked_money;
        let cash = match self.trading_cash_18.checked_sub(opening.trading_cash_18) {
            Some(change) => booked_money(change)?,
            None => booked_money(self.trading_cash_18)?.sub(booked_money(opening.trading_cash_18)?)?,
        };
        self.change_x_with_cash(opening, cash)
    }

    fn change_x_with_cash(
        self, opening: Self, cash: crate::control::interval::Interval,
    ) -> Result<crate::control::interval::Interval> {
        use crate::control::reward::{reconcile_wealth_change, wealth_change};
        let direct = wealth_change(opening.inventory_x, self.inventory_x, cash)?;
        let (Some(opening_mark), Some(closing_mark), Some(opening_basis), Some(closing_basis)) =
            (opening.inventory_m, self.inventory_m, opening.basis, self.basis)
        else {
            return Ok(direct);
        };
        reconcile_wealth_change(direct, wealth_change(opening_mark, closing_mark, cash)?, opening_basis, closing_basis)
    }

    fn from_inventory(
        trading_cash_18: i128, x_receive_ns: Option<u64>, mark_receive_ns: Option<u64>,
        inventory_x: crate::control::interval::Interval,
        inventory_m: Option<crate::control::interval::Interval>,
        basis: Option<crate::control::interval::Interval>,
    ) -> Result<Self> {
        let cash = crate::control::reward::booked_money(trading_cash_18)?;
        Ok(Self {
            x_receive_ns, mark_receive_ns, trading_cash_18, inventory_x, inventory_m, basis,
            trading_wealth_x: cash.add(inventory_x)?,
            trading_wealth_m: inventory_m.map(|mark| cash.add(mark)).transpose()?,
        })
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
/// A freshly reconciled position still refused the same reduction.
pub const REDUCE_REFUSED_HALT: &str = "reduce_refused_repeatedly";
// The scheduling projection converts the gross ledger increment at one
// evidenced rate. A late or undated new fill cannot use that shortcut.
// Duplicates and fee/attribution updates leave gross turnover unchanged.
fn book_execution(ledger: &mut Ledger, config: &mut Arc<Config>, trade: Trade) -> Result<i64> {
    let execution_ms = trade.execution_ms;
    let delta = ledger.trade(trade)?;
    if delta != 0 && let Some(progress) = &config.volume_progress {
        let end = progress.fx_until_ns.min(progress.target_ns);
        if execution_ms.filter(|ms| *ms != 0).and_then(|ms| ms.checked_mul(1_000_000))
            .is_none_or(|ns| !(progress.as_of_ns..end).contains(&ns))
        {
            Arc::make_mut(config).volume_progress = None;
        }
    }
    Ok(delta)
}

#[derive(Clone,Copy,PartialEq,Eq)]
struct FundedLeg {
    order: OrderKey,
    price: i64,
    remaining: i64,
}

/// Process-local proof for exactly the outstanding portfolio. No
/// preparation, dispatch, renewal or release of margin can use it.
#[derive(Clone)]
pub struct FundedPortfolio {
    legs: [Option<FundedLeg>;2],
    endpoints: (i64,i64),
    position: i64,
    cash: (i128,i128),
    until: u64,
    epoch: u64,
    sequence: u64,
    exits: [Option<crate::facts::SweepPrefix>; 2],
    mark_ns: u64,
    config: Arc<Config>,
    booking_count: usize,
    cash_count: usize,
}

impl FundedPortfolio {
    pub fn expires_ns(&self) -> u64 { self.until }
}

impl State {
    // Freeze only the external price/quantity ladders needed to liquidate
    // every reachable position. A deeper update cannot change these costs.
    fn remainder_exits(&self, (low, high): (i64, i64)) -> Option<[Option<crate::facts::SweepPrefix>; 2]> {
        let own = self.own_displayed_bounds().ok()?;
        let mut exits = [None, None];
        for (s, side, quantity) in [(0, -1, high), (1, 1, low.checked_neg()?)] {
            if quantity <= 0 { continue; }
            let prefix = self.book.sweep_prefix(side, quantity, own).ok()?;
            if prefix.covered_quantity() < quantity { return None; }
            exits[s] = Some(prefix);
        }
        Some(exits)
    }

    /// Freeze all original liabilities, then consume this exact trade once.
    /// No new combinations of price, quantity or generation are reachable.
    pub fn funded_remainder(&self, frame: &crate::input::Frame, now: u64) -> Option<FundedPortfolio> {
        use crate::input::Fact;
        let flat = self.ledger.position == 0;
        if frame.source != "private/ORDER_TRADE_UPDATE"
            || !(1..=2).contains(&self.active_orders().len())
            || self.pending_commands().next().is_some() || self.protective_cancel_ttl_ns.is_some()
            || !self.authority_faults.is_empty() || !self.safety.armed()
        { return None; }
        let [Fact::Fill { order_id: id, generation: Some(g), trade: t }, rest @ ..] =
            frame.facts.as_slice() else { return None };
        let old = self.orders.get(id)?;
        if t.maker != Some(true) || t.fee != Some(0) || t.fee_residual != 0
            || t.forced_close_reason.is_some() || t.native_trade_id.is_none()
            || t.managed_order_id != Some(*id) || t.price != old.price || old.generation != *g
            || t.quantity <= 0 || t.side != old.order.side || old.order.terminal || old.reduce_only
            || old.order.pending != Pending::None || self.ledger.lookup_trade(t.id).ok()?.is_some()
        { return None; }
        let position = self.ledger.position.checked_add(t.side.checked_mul(t.quantity)?)?;
        if t.execution_ms.is_none() || t.quantity>old.order.remaining_bound() {return None;}
        if t.quantity==old.order.remaining_bound() {
            let [Fact::OrderTerminal { order, total, filled, status, receipt: None, transaction_ms }] = rest
                else { return None };
            if order.id != *id || order.generation != *g || status != "FILLED"
                || *total != old.order.total || filled != total || *transaction_ms != t.execution_ms {
                return None;
            }
        } else if !rest.is_empty() {return None;}
        let contract = &self.config.contract;
        let health = self.healthy(now).ok()?;
        // A reconciled flat isolated account has no position row. Its
        // isolated equity is explicitly zero, never cross-account equity.
        if health.expired(now) || health.position_equity.is_none()
            || (flat && health.position_equity != Some(0))
            || (!flat && health.isolated_account.is_none())
        { return None; }
        let [lo,hi] = self.risk_marks(health).ok()?;
        let mut legs=[None;2];
        let (mut low,mut high)=(position,position);
        let mut booked=false;
        for (&key,o) in self.active_orders() {
            if o.order.pending!=Pending::None || o.reduce_only || !matches!(o.order.side,-1|1) {return None;}
            let mut remaining=o.order.remaining_bound();
            if key==*id {
                booked=true;
                remaining=remaining.checked_sub(t.quantity)?;
                if remaining==0 {continue;}
            }
            if remaining<=0 {return None;}
            let leg=FundedLeg{order:OrderKey{id:key,generation:o.generation},price:o.price,remaining};
            if legs[usize::from(o.order.side<0)].replace(leg).is_some() {return None;}
            if o.order.side>0 {high=high.checked_add(remaining)?;}
            else {low=low.checked_sub(remaining)?;}
        }
        if !booked || legs==[None,None] {return None;}
        // A mixture capable of increasing risk must remain maker-favourable
        // throughout the original mark band, including the booked trade.
        let reducing=only_unwinds(position,low,high);
        if !reducing && ((t.side>0 && t.price>lo)||(t.side<0 && t.price<hi)) {return None;}
        if legs[0].is_some_and(|b| b.price>lo || (position<0 && b.price>t.price))
            || legs[1].is_some_and(|a| a.price<hi || (position>0 && a.price<t.price))
            || matches!(legs,[Some(b),Some(a)] if b.price>=a.price) {return None;}
        let until = self.renewal_health_deadline(now,0,true).ok()??
            .min(self.current_mark_until_ns(now)?).min(self.current_depth_until_ns(now)?)
            .min(self.current_inventory_funding(now).ok()?.2.0);
        let obligations=self.execution_obligations().ok()?;
        let active=Obligations::of(&obligations);
        self.model.as_ref()?;
        let cut=self.risk_cut(now,ExitDepth::default()).ok()?;
        let prior=self.check_risk_at(&cut,now,active,self.active_orders().len()).ok()?;
        let [before_min,before_max]=prior.reachable_atoms;
        let gross=i64::try_from(i128::from(high)-i128::from(low)+i128::from(position).abs()).ok()?;
        if low<before_min || high>before_max || gross>prior.gross_atoms
            || margin_reserve_atoms(gross,position,low,high)?>prior.reserved_atoms {
            return None;
        }
        let (cash,scale) = self.ledger.exact_cash_ratio(contract.money_decimals).ok()?;
        let cost = contract.notional(t.price,t.quantity).ok()?.checked_mul(scale)?.checked_mul(i128::from(t.side))?;
        Some(FundedPortfolio {
            legs, endpoints:(low,high), position, exits: self.remainder_exits((low, high))?,
            cash: (cash.checked_sub(cost)?,scale), until,
            epoch: self.book.epoch, sequence: self.book.sequence,
            mark_ns: self.official_mark.as_ref()?.receive_ns, config: self.config.clone(),
            booking_count: self.ledger.trade_count().checked_add(1)?, cash_count: self.ledger.cash_event_count(),
        })
    }

    pub fn retains_funded_remainder(&self, p: &FundedPortfolio, now: u64) -> bool {
        let Some(feeds) = &self.system_health else { return false };
        let mut safety = self.safety.clone();
        if safety.tick(now / 1_000_000).is_err() || !safety.armed() || safety.renewal_needed()
            || self.health.is_some() || now >= p.until || !self.halted.is_empty()
            || !self.position_confirmed || self.has_unsettled_terminal_reports()
            || self.protective_cancel_ttl_ns.is_some() || self.safety.emergency_reason.is_some()
            || !self.authority_faults.is_empty() || self.model_fault.is_some() || self.model_unavailable.is_some()
            || self.model.is_none() || self.pending_commands().next().is_some()
            || feeds.account.status != crate::health::FeedStatus::Missing
            || !feeds.private.is_healthy(now) || !feeds.book.is_healthy(now)
            || self.book.invalid.is_some() || self.book.epoch != p.epoch
            || self.current_depth_until_ns(now).is_none()
            || (self.book.sequence != p.sequence && self.remainder_exits(p.endpoints).as_ref() != Some(&p.exits))
            || self.official_mark.as_ref().map(|m| m.receive_ns) != Some(p.mark_ns)
            || !Arc::ptr_eq(&self.config,&p.config) || self.ledger.position != p.position
            || self.ledger.trade_count() != p.booking_count || self.ledger.cash_event_count() != p.cash_count
            || self.ledger.missing_fees() != 0 || self.active_orders().len() != p.legs.iter().flatten().count()
            || self.ledger.exact_cash_ratio(self.config.contract.money_decimals).ok() != Some(p.cash)
        { return false; }
        let mut seen=[false;2];
        let mut endpoints=(p.position,p.position);
        for (&id,o) in self.active_orders() {
            let s=usize::from(o.order.side<0);
            let Some(leg)=p.legs[s] else {return false};
            if std::mem::replace(&mut seen[s],true) || !matches!(o.order.side,-1|1)
                || id!=leg.order.id || o.generation!=leg.order.generation || o.price!=leg.price
                || o.order.pending!=Pending::None || o.reduce_only || o.order.remaining_bound()!=leg.remaining
            {return false;}
            if s==0 {
                let Some(high)=endpoints.1.checked_add(leg.remaining) else {return false};
                endpoints.1=high;
            } else {
                let Some(low)=endpoints.0.checked_sub(leg.remaining) else {return false};
                endpoints.0=low;
            }
        }
        endpoints==p.endpoints && seen==p.legs.map(|v|v.is_some())
    }
}

mod terminal_reports;
mod initialization;
mod account_health;
mod own_depth;
mod exposure;
mod continuation;
mod margin;
mod plan_preparation;
mod model_contract;
mod market_refresh;
pub mod fill_attribution;
pub mod realized;
mod external_depth;
mod decision_inputs;
mod applicability;
mod funding;
mod decision_commit;
mod quote_eligibility;
mod activation;

// A pending amendment reserves capital at the larger native price.
// This bound does not identify the requested replacement price.
fn reserved_amend_price(previous: i64, requested: i64) -> i64 {
    previous.max(requested)
}
mod working_cut;
mod settlement;
mod operating_wealth;
mod exit;
mod order_indexes;
mod event_commit;
mod receipt;
mod model_install;
mod event_reducer;

/// See `Engine::set_before_fact`.
pub type BeforeFact = Arc<dyn Fn() + Send + Sync>;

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
    // The digest of `json`, computed once for every holder of this text.
    sha256: Arc<OnceLock<String>>,
}
impl<T: ?Sized> Clone for Encoded<T> {
    fn clone(&self) -> Self {
        Self { value: Arc::clone(&self.value), json: Arc::clone(&self.json), sha256: Arc::clone(&self.sha256) }
    }
}
impl<T: Serialize + ?Sized> Encoded<T> {
    pub fn of(value: Arc<T>) -> Result<Self> {
        crate::finite::check(&*value)?;
        let json = serde_json::to_string(&*value).map_err(|e| e.to_string())?.into();
        Ok(Self { value, json, sha256: Default::default() })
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
        self.sha256.get_or_init(|| format!("{:x}", Sha256::digest(self.json.as_bytes()))).clone()
    }
}

mod account;

pub struct Engine {
    command_encoding: account::CommandEncoding,
    state: Arc<State>,
    journal: Journal,
    handback: Option<crate::control::model::Watermark>,
    /// Commands handed to the venue since this process started (each a real
    /// send attempt; observability only, never journaled).
    taken_commands: u64,
    /// Journal sequence, state sequence after it and chain hash of the
    /// recent records, oldest first (never journaled).
    appended: std::collections::VecDeque<(u64, u64, [u8; 32])>,
    /// Called before any record other than an observation is applied
    /// (`set_before_fact`; never journaled).
    before_fact: Option<BeforeFact>,
    /// In-process learning: sees every accepted record once, in WAL order,
    /// with the states before and after it (never journaled).
    observer: Option<CommitObserver>,
}
/// The single writer's learning entry (final design §1): every accepted
/// record with its chain position and the state it produced, once and in
/// chain order. Called on the event thread after the record joins the
/// chain, which gives up the event: the observer hands it on and does no
/// learning work on this thread.
type CommitObserver = Box<dyn FnMut(u64, [u8; 32], Event, &Arc<State>) + Send>;

#[derive(Debug, Clone, Serialize)]
pub struct ChainReport {
    pub certified_stop: bool,
    pub head_sequence: u64,
    pub head_sha256: String,
    pub instrument: String,
}
/// Payload form of `event` in the current journal. The encoding omits
/// from an evidence frame what the state it is applied to or the frame itself
/// already says: the identity (always the configured one, or the event is
/// refused), absent options, and receive times equal to the frame's.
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
#[derive(Serialize)]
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
}

pub fn model_publication_cuts(model: &Model) -> Vec<&crate::control::model::Watermark> {
    let mut cuts = vec![&model.built_through, &model.market.trained_through, &model.execution.evidence.through];
    if let Some(qualification) = &model.market.qualification {
        cuts.push(&qualification.scored_through);
    }
    if let Some(initialization) = &model.market.memory_initialization {
        cuts.push(&initialization.through);
    }
    if let Some(bound) = &model.market.prehistory_cut {
        cuts.push(&bound.through);
    }
    cuts
}

pub fn snapshot_publication_cuts(snapshot: &ControlSnapshot) -> Vec<&crate::control::model::Watermark> {
    let mut cuts = vec![&snapshot.evidence_through];
    let continuation = snapshot.continuation.as_ref();
    cuts.extend(continuation.official_mark_risk.iter().map(|risk| &risk.through));
    cuts.extend(continuation.funding_evidence.iter().map(|funding| &funding.through));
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
/// carry provenance forward after the bounded cut index advances.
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

/// A decision's Core cut against an index of recent (WAL record, state
/// sequence, chain hash) cuts: the record must name the state the decision
/// read. Unknown cuts are refused.
fn check_decision_cut(
    cuts: &VecDeque<(u64, u64, [u8; 32])>, record: &DecisionRecord,
) -> Result<()> {
    let cut = &record.epochs.core_cut;
    let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid decision Core cut hash")?;
    match recent_wal_cut(cuts, cut.sequence) {
        Some(&(_, state_sequence, actual)) if actual == hash && state_sequence == record.sequence => Ok(()),
        Some(_) => Err("decision Core cut differs from the WAL record of its state".into()),
        None => Err("decision Core cut is not a recent Core WAL record".into()),
    }
}

fn installation_memory_watermark(event: &Event) -> Option<(&crate::control::model::Watermark, Option<u64>)> {
    let Event::InstallModel { model, memory_cut, .. } = event else { return None };
    model.market.memory_initialization.as_ref().map(|initial| &initial.through)
        .or_else(|| model.market.prehistory_cut.as_ref().map(|bound| &bound.through))
        .map(|through| (through, *memory_cut))
}

/// A live observer owns one immutable writer cut. It never applies events.
pub struct Follower {
    state: Arc<State>,
    cut: (u64, [u8; 32]),
}
impl Follower {
    pub fn at(state: Arc<State>, cut: (u64, [u8; 32])) -> Self { Self { state, cut } }
    pub fn cut(&self) -> (u64, [u8; 32]) { self.cut }
    pub fn state(&self) -> &Arc<State> { &self.state }
    pub fn adopt(&mut self, sequence: u64, hash: [u8; 32], after: Arc<State>) -> Option<Arc<State>> {
        if self.cut.0.checked_add(1) != Some(sequence) { return None; }
        self.cut = (sequence, hash);
        Some(std::mem::replace(&mut self.state, after))
    }
}

/// A single publication covers exactly the admitted identities. An
/// inadmissible companion remains Prepared for its own scheduler review.
pub enum AttemptAdmission {
    Durable { sequence: u64, paired: bool, publish_ns: Option<u64> },
    Withdraw(u64),
}

impl Engine {
    fn assemble(state: State, journal: Journal, handback:Option<crate::control::model::Watermark>) -> Self {
        let (next, hash) = journal.head();
        // Caching is enabled only on Engine-owned immutable snapshots.
        let mut state = state;
        state.maker_funding.0 = Some(OnceLock::new());
        let mut appended = std::collections::VecDeque::new();
        if next > 1 {
            appended.push_back((next - 1, state.sequence, hash));
        }
        Self {
            state:Arc::new(state), journal, handback,
            command_encoding: Default::default(),
            taken_commands: 0,
            appended,
            observer: None,
            before_fact: None,
        }
    }
    /// Recently appended records whose cut an in-process solve may still
    /// name: its result trails the head by the solve's own duration.
    pub const APPENDED_CUTS: usize = 1 << 17;

    /// Attach the in-process learning observer.
    pub fn set_observer(&mut self, observer: impl FnMut(u64, [u8; 32], Event, &Arc<State>) + Send + 'static) {
        self.observer = Some(Box::new(observer));
    }
    /// The current state, shared: an immutable snapshot for background work.
    pub fn shared_state(&self) -> Arc<State> {
        Arc::clone(&self.state)
    }
    /// The current state with its Core cut: the WAL record (journal sequence
    /// and chain hash) after whose application it was formed. A decision
    /// taken on the state records the cut as its Core epoch
    /// (`EpochTrace::core_cut`); `commit_decision` checks it again.
    pub fn shared_cut(&self) -> Result<(Arc<State>, crate::control::model::Watermark)> {
        let &(sequence, state_sequence, hash) = self.appended.back().ok_or("no appended Core cut")?;
        if state_sequence != self.state.sequence {
            return Err("the current state is not at its last appended Core cut".into());
        }
        Ok((Arc::clone(&self.state), crate::control::model::Watermark {
            sequence, chain_sha256: crate::journal::hex(&hash),
        }))
    }

    /// Last accepted WAL record, synchronized with its live state.
    pub fn wal_sequence(&self) -> u64 {
        self.journal.head().0.saturating_sub(1)
    }

    /// Current in-memory commit identity, including public observations.
    pub fn committed_watermark(&self) -> (u64, String) {
        let (next, hash) = self.journal.head();
        (next.saturating_sub(1), crate::journal::hex(&hash))
    }

    pub fn create(path:&Path,config:Config,max_record:usize)->Result<Self> {
        let state = State::new(config)?;
        let hash = crate::joint::controller::fingerprint(&state.config)?;
        Self::publish_genesis(path, state, max_record, hash)
    }

    /// The first visible daemon image already identifies its deployment
    /// and source. A crash before ServiceIdentity grants no live capability.
    pub fn create_bound(path: &Path, config: Config, max_record: usize,
        binding: String, source: &str) -> Result<Self> {
        if !crate::control::model::is_sha256(&binding)
            || !matches!(source.len(), 40 | 64)
            || !source.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("invalid initial deployment or source identity".into());
        }
        let mut state = State::new(config)?;
        let hash = crate::joint::controller::fingerprint(&(&state.config, &binding, source))?;
        state.adapter_binding = Some(binding);
        state.previous_source_commit = Some(source.to_owned());
        Self::publish_genesis(path, state, max_record, hash)
    }

    fn publish_genesis(path: &Path, state: State, max_record: usize, hash: String) -> Result<Self> {
        let mut journal = Journal::new(path,max_record,(1,[0;32]));
        let body = account::encode(&state, &mut account::CommandEncoding::default(), None)?;
        let (sequence,hash) = journal.propose(&[&hash])?;
        journal.accept(sequence,hash,Class::Safety,Some(body))?;
        Ok(Self::assemble(state,journal,None))
    }

    pub fn verify_during_publication(path:&Path,budget:std::time::Duration)->Result<ChainReport>{
        Self::inspect_verified(path, budget).map(|(report, _)| report)
    }
    /// Export counters and the chain identity from the same authenticated cut.
    pub fn inspect_verified(path:&Path,budget:std::time::Duration)->Result<(ChainReport, State)>{
        let start=std::time::Instant::now();
        let (head_sequence,hash,body)=Journal::inspect(path,||start.elapsed()<budget)?;
        let (state,_)=account::open(&body,head_sequence,hash)?;
        Ok((ChainReport {certified_stop: state.certified_stop(),head_sequence,head_sha256:crate::journal::hex(&hash),
            instrument:state.config.contract.identity.instrument.clone()}, state))
    }
    /// See `Journal::fit_to_disk`.
    pub fn fit_journal_to_disk(&mut self, configured: u64) -> Result<()> {
        self.journal.fit_to_disk(configured)
    }
    /// Research-only, consumes diagnostic deltas without changing the estimator.
    pub fn drain_research(&mut self) -> serde_json::Value {
        let state = Arc::make_mut(&mut self.state);
        match state.market.as_mut() {
            Some(m) => Arc::make_mut(m).calibration.drain_research(),
            None => serde_json::Value::Array(Vec::new()),
        }
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn retained_wal_bytes(&self) -> u64 {
        self.journal.retained_wal_bytes()
    }
    /// Check for a failed publication. This does not flush transient records.
    pub fn commit_pending(&mut self) -> Result<()> {
        self.journal.ensure_ready()
    }
    /// See `Journal::routine_headroom_exhausted`: public market records may
    /// soon be refused by the core WAL's safety reserve.
    pub fn routine_headroom_exhausted(&self) -> bool {
        self.journal.routine_headroom_exhausted()
    }
    pub fn journal_fsyncs(&self) -> u64 {
        self.journal.fsyncs()
    }
    fn observation_only(&self, event: &Event) -> bool {
        match event {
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
                | Event::HealthSystem { .. }
                | Event::StreamRoundTrip { .. }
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
                Event::ServiceResponse { id, .. } | Event::ServiceResult { id, .. }
                | Event::WsAccountAnswered { id, .. } => self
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
            Event::StreamRoundTrip { .. } => Class::Routine,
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
            | Event::BookSnapshot(_)
            | Event::BookDelta(_) => Class::Routine,
            _ => Class::Safety,
        }
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        if matches!(&event, Event::BeginSession | Event::AuthorizeHandback { .. }) {
            return Err("session transitions require a verified ledger".into());
        }
        self.check_wal_risk_headroom()?;
        self.commit(event)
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
        self.commit_payload(event, &[], &[])
    }
    fn authenticate_publication_cuts(&mut self, cuts: Vec<&crate::control::model::Watermark>) -> Result<()> {
        if cuts.is_empty() {
            return Ok(());
        }
        let (next, _) = self.journal.head();
        let known = installed_publication_hashes(&self.state)?;
        let mut claimed = BTreeMap::new();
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
                return Err("publication cut outside authenticated live observations".into());
            }
        }
        Ok(())
    }

    /// `values`: the journal JSON of the values the event embeds, in slot
    /// order (`Encoded`), when they came with it; otherwise the event is
    /// encoded whole here.
    fn commit_payload(
        &mut self,
        event: Event,
        values: &[&str],
        digests: &[String],
    ) -> Result<u64> {
        self.commit_with_admission(event, values, &mut None, digests)
    }
    fn commit_with_admission(
        &mut self,
        mut event: Event,
        values: &[&str],
        withdraw: &mut Option<u64>,
        // The SHA-256 of each embedded value, or none.
        digests: &[String],
    ) -> Result<u64> {
        let _commit=crate::joint::timing::COMMIT.start();
        // Phase times of a slow commit (event thread budget diagnostics).
        let started = std::time::Instant::now();
        let mut phases = [std::time::Duration::ZERO; 8];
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
        if let Event::Attempt { command_id, peer, .. } = &event {
            let intent = self.state.commands.get(command_id).ok_or("missing prepared command")?;
            // The reducer checks the current publication for every Maker
            // and economic cancel before reserving the request.
            self.state.check_installation_flags(intent)?;
            if let Some(id) = peer {
                let other = self.state.commands.get(id).ok_or("missing paired command")?;
                if command_id == id || !intent.is_ordinary()
                    || intent.decision_certificate != other.decision_certificate
                    || !matches!((&intent.command.action, &other.command.action),
                        (Action::Post {..}|Action::Amend {..}, Action::Post {..}|Action::Amend {..})
                        | (Action::Cancel {..}, Action::Cancel {..}))
                {
                    return Err("invalid paired attempt".into());
                }
                self.state.check_installation_flags(other)?;
            }
        }
        if let Event::Decision { record, .. } = &event {
            // The Core epoch: the decided state is the one this writer
            // formed after that WAL record (accepted, durable or not).
            check_decision_cut(&self.appended, record)?;
        }
        if let Some((through, memory_cut)) = installation_memory_watermark(&event) {
            let hash = crate::journal::parse_hex(&through.chain_sha256).ok_or("invalid installation chain hash")?;
            if memory_cut.is_none() || self.state_sequence_at(through.sequence, &hash) != memory_cut {
                return Err("memory installation cut differs from the current session".into());
            }
        }
        if let Event::AuthorizeHandback { promoted_sequence } = &event
            && self.journal.head().0.checked_sub(1) != Some(*promoted_sequence)
        {
            return Err("handback does not name the current head".into());
        }
        self.authenticate_publication_cuts(publication_cuts(&event))?;
        // A non-finite number would be journaled as `null` and leave a
        // durable record that recovery and the Watchdog cannot read: the
        // event is refused here, before any state changes, naming the field.
        // An event that came with encoded values (`apply_embedding`: model,
        // control, decision, service response) carries them through
        // `Encoded::of`, its only constructor, which already checked them off
        // the event thread; its other fields are integers, flags and text.
        // Walking a 2 MB model again here would only repeat that check.
        if values.is_empty() {
            crate::finite::check(&event)?;
        }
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
            && !self.observation_only(&event)
        {
            hold();
        }
        lap(0);
        let mut next = { let _span=crate::joint::timing::COPY.start(); self.state.as_ref().clone() };
        // Attempt reserves request capacity and Sent records the handoff.
        // Both keep the entire pending exposure, including the sibling.
        // All other transactions start without a funding proof.
        if matches!(&event, Event::Attempt { .. } | Event::Sent { .. }) {
            next.maker_funding.0 = self.state.maker_funding.0.clone();
        }
        lap(1);
        next.apply_committed(&event, withdraw)?;
        // Hash and report only actual debits. No reservation or identity is
        // fabricated for a peer declined by the reducer.
        if let Event::Attempt { peer, .. } = &mut event
            && let Some(id) = *peer
            && next.commands.get(&id).is_some_and(|i| i.status == CommandStatus::Prepared)
        {
            *peer = None;
        }
        // A withdrawal can validate the old obligations before mutating
        // them. Enable its fresh cache only after all nested events finish.
        // Derivation may replace the market even for a bookkeeping event.
        // Never carry a validated Hawkes basis across that replacement.
        if next.maker_funding.0.is_none() || !matches!((&self.state.market, &next.market),
            (Some(old), Some(new)) if Arc::ptr_eq(old, new))
        {
            next.maker_funding.0 = Some(OnceLock::new());
        }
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
        let (sequence, hash) = self.journal.propose_embedded(&pieces, digests)?;
        // The event's tag: the first key of its record.
        let head = shell_text.split('"').nth(1);
        self.committed(event, next, sequence, hash, class, started, phases, mark, head.as_slice())
    }
    /// The record joined the chain at `sequence`: the state it produced
    /// becomes current and the observer sees the commit.
    #[allow(clippy::too_many_arguments)]
    fn committed(
        &mut self,
        event: Event,
        mut next: State,
        sequence: u64,
        hash: [u8;32],
        class: Class,
        started: std::time::Instant,
        mut phases: [std::time::Duration; 8],
        mut mark: std::time::Instant,
        head: &[&str],
    ) -> Result<u64> {
        let mut lap = |slot: usize| {
            let now = std::time::Instant::now();
            phases[slot] = now - mark;
            mark = now;
        };
        if matches!(&event, Event::Reconciliation(_) | Event::ResumeReconciliation(_)) {
            next.bind_operating_boundary(sequence, hash);
        }
        next.bind_model_install(&event, sequence, hash);
        if self.state.operating_opening.is_some() && self.state.operating_ledger.closing.is_none() {
            next.record_operating_bookings(sequence, &self.state, &event);
        }
        // Decision only reserves local identities and exposure. It cannot
        // write to the venue. The next durable account cut (at latest the
        // first Attempt) includes all prepared peers, watermarks and the
        // charged request before transport. A crash before that cut leaves
        // the original venue orders intact, including any proposed cancels.
        // Standalone protection, SafeExit, Attempt and receipts stay durable.
        // Sent changes only the local handoff clock. The preceding durable
        // Attempt already charges the entire request and is never retried:
        // BeginSession turns it into Unknown even without this stamp.
        // Include the stamp in the next durable cut (including any receipt).
        let local_only = matches!(&event, Event::Decision { .. } | Event::Sent { .. });
        // Preserve every attempt before dispatch. Read completions can
        // travel with the next durable account snapshot: on crash the
        // saved attempt remains charged and restart marks it Unknown.
        // Never defer a write response, throttle, or reconciliation.
        // The usage counters on an account query's own answer are part of
        // that completion: its attempt, already saved, keeps the request
        // charged in every window it could fall in, and the counters only
        // raise `observed` to the venue's count of requests this ledger has
        // charged. Published on their own they doubled the account-file
        // rewrites of every recovery read (Tokyo 2026-12-17: 19 reads, a
        // full cycle at 0.96–1.0 s of its 0.95 s bound).
        let read_completion = (matches!(&event, Event::ServiceResponse { .. }
            | Event::ServiceResult { .. } | Event::WsAccountAnswered { .. })
            && self.observation_only(&event))
            || matches!(&event, Event::RequestObserved { request: Some(request), .. }
                if request.strip_prefix("service/").and_then(|id| id.parse::<u64>().ok())
                    .and_then(|id| self.state.services.get(&id))
                    .is_some_and(|record| record.attempt.kind.is_query()));
        // A pure pong advances only this connection's overlap cursor.
        // Persist the first frame of each epoch, all private facts and the
        // reconciliation that consumes the cursor. A restart requires a
        // new epoch and fresh overlap after its own account reads.
        let transport_only = matches!(&event, Event::EvidenceApplied { frame, .. }
            if frame.source == "private/transport" && frame.facts.is_empty()
                && self.state.source_epochs.get(&frame.source) == Some(&frame.epoch));
        // Expired request retirement releases no live counter and
        // creates no order. Recovery from the preceding account cut
        // merely retains already expired entries until the next sweep.
        // A pure release leaves the last durable protection reserve at
        // least as large in every dimension. The next durable cut includes
        // the lower reserve and any actual debit before a request leaves.
        // Mixed changes and increases remain synchronous, even with Prepared.
        let release = matches!(&event, Event::ProtectRequests { costs }
            if crate::request_budget::reserve_covers(&self.state.requests.budget.protected, costs));
        let transient = local_only || read_completion || transport_only || release
            // Exclusive windows only advance proven time and materialize
            // empty counters. A crash before the next durable debit leaves
            // older counters and requires a fresh proof for missing windows.
            || matches!(&event, Event::RetireRequests { .. } | Event::RequestExclusiveWindows { .. })
            || class == Class::Routine || matches!(&event,
            Event::InstallModel {..} | Event::SwitchModel {..} | Event::InstallControl {..}
            | Event::WithdrawControl {..} | Event::RetireModel {..} | Event::HealthSystem {..}
            | Event::CalibrationIndexBudget {..});
        let persist = !transient || self.state.halted != next.halted
            || self.state.ledger != next.ledger
            || self.state.operating_ledger.last_booking_sequence() != next.operating_ledger.last_booking_sequence()
            || self.state.safety.consumed_loss != next.safety.consumed_loss
            || self.state.safety.emergency_reason != next.safety.emergency_reason
            || self.state.reduce_halts != next.reduce_halts
            || self.state.protective_cancel_ttl_ns != next.protective_cancel_ttl_ns
            || (!local_only && (!self.state.orders.ptr_eq(&next.orders)
                || !self.state.commands.ptr_eq(&next.commands)))
            || self.state.service_stop.is_some();
        let proof = if next.handback_sequence.is_some() { self.handback.as_ref() } else { None };
        lap(6);
        let body = persist.then(|| account::encode(&next, &mut self.command_encoding, proof)).transpose()?;
        lap(7);
        self.journal.accept(sequence,hash,class,body)?;
        if next.handback_sequence.is_none() { self.handback = None; }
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
            observer(sequence, hash, event, &self.state);
        }
        lap(5);
        if started.elapsed() >= std::time::Duration::from_millis(200) {
            let ms = |slot: usize| phases[slot].as_secs_f64() * 1e3;
            eprintln!("slow commit {:.0} ms ({head:?}): checks {:.0} clone {:.0} apply {:.0} wire {:.0} bind {:.0} encode {:.0} append {:.0} swap {:.0}",
                started.elapsed().as_secs_f64() * 1e3, ms(0), ms(1), ms(2), ms(3), ms(6), ms(7), ms(4), ms(5));
        }
        Ok(sequence)
    }
    /// Commands handed to the venue since this process started.
    pub fn taken_commands(&self) -> u64 {
        self.taken_commands
    }
    pub fn withdraw_unsent(
        &mut self, command_id: u64, now_ns: u64,
    ) -> Result<u64> {
        self.apply(Event::WithdrawUnsent {
            command_id,
            now_ns,
            check_command_evidence: true,
        })
    }

    /// Recording the attempt is the durable handoff boundary. Failure after this
    /// point is UNKNOWN; no automatic retry.
    pub fn take_command(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<()> {
        self.apply(Event::Attempt {
            command_id, peer: None,
            now_ns,
            accounting_time,
        })?;
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(())
    }
    /// A transport can only own an Attempt after its full account image
    /// has been committed. No caller may defer this check to a later poll.
    pub fn stage_command_attempt(
        &mut self,
        command_id: u64,
        peer: Option<u64>,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<AttemptAdmission> {
        self.check_wal_risk_headroom()?;
        // Only a refusal in the Attempt reducer can leave a withdrawable
        // Prepared intent. No journal or transport failure sets this flag.
        let mut withdraw = None;
        let sequence = match self.commit_with_admission(Event::Attempt {
            command_id, peer,
            now_ns,
            accounting_time,
        }, &[], &mut withdraw, &[]) {
            Err(reason) => return withdraw.map(AttemptAdmission::Withdraw).ok_or(reason),
            result => result?,
        };
        if !self.journal.sequence_durable(sequence)? {
            return Err("command Attempt lacks a committed account image".into());
        }
        let paired = peer.is_some_and(|id| self.state.commands.get(&id)
            .is_some_and(|i| i.status == CommandStatus::Attempted));
        self.taken_commands = self.taken_commands.saturating_add(1 + u64::from(paired));
        Ok(AttemptAdmission::Durable { sequence, paired, publish_ns: self.journal.last_publish_ns() })
    }
    /// Call `hold` before any record that is not an observation
    /// (`observation_only`: public market evidence, derived feed health, read-only
    /// service bookkeeping) is applied: a private report, a command
    /// outcome, a halt, a protection step, a decision, an install. The
    /// owner uses it to hold back an order write it has released until the
    /// write has been checked against the fact (K8). Observations do not
    /// call it: the write is checked against them without being held.
    pub fn set_before_fact(&mut self, hold: BeforeFact) {
        self.before_fact = Some(hold);
    }
    /// The duration of each synchronous publication of the account ledger
    /// (write, fsync, rename, directory fsync) since the last call, in
    /// nanoseconds.
    pub fn take_journal_fsync_ns(&mut self) -> Vec<u64> {
        self.journal.take_fsync_ns()
    }
    /// Install the model its publisher encoded. `memory_cut`: the state
    /// sequence of the Core cut the model's memory initialization is bound
    /// to (`state_sequence_at`).
    pub fn install_model(&mut self, model: &Encoded<Model>, now_ns: u64, memory_cut: Option<u64>) -> Result<u64> {
        self.apply_embedding(
            Event::InstallModel { model: Arc::clone(model.value()), now_ns, memory_cut, cuts_verified: false },
            &[model.json()], &[model.sha256()],
        )
    }
    /// The state sequence at a recent durable journal cut with this hash.
    /// The Learner names cuts by journal record; the kernel orders its
    /// public trade bridge by state sequence.
    pub fn state_sequence_at(&self, sequence: u64, chain_hash: &[u8; 32]) -> Option<u64> {
        if sequence >= self.journal.head().0 {
            return None;
        }
        let (_, state_sequence, hash) = recent_wal_cut(&self.appended, sequence)?;
        (hash == chain_hash).then_some(*state_sequence)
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
    /// Install the control snapshot its publisher encoded.
    pub fn install_control(&mut self, snapshot: &Encoded<ControlSnapshot>, now_ns: u64) -> Result<WalCommit> {
        self.committing(|engine| engine.apply_embedding(
            Event::InstallControl { snapshot: Arc::clone(snapshot.value()), cuts_verified: false, now_ns },
            &[snapshot.json()], &[snapshot.sha256()],
        ))
    }
    /// Switch to a model on the same memory basis, with its control
    /// snapshot if any, each encoded by its publisher.
    pub fn switch_model(
        &mut self, model: &Encoded<Model>, snapshot: Option<&Encoded<ControlSnapshot>>, now_ns: u64,
    ) -> Result<WalCommit> {
        let event = Event::SwitchModel {
            model: Arc::clone(model.value()),
            snapshot: snapshot.map(|snapshot| Arc::clone(snapshot.value())),
            cuts_verified: false,
            now_ns,
        };
        self.committing(|engine| match snapshot {
            Some(snapshot) => engine.apply_embedding(event, &[model.json(), snapshot.json()],
                &[model.sha256(), snapshot.sha256()]),
            None => engine.apply_embedding(event, &[model.json()], &[model.sha256()]),
        })
    }
    /// One commit with the WAL bytes it appended (frame and payload).
    fn committing(&mut self, commit: impl FnOnce(&mut Self) -> Result<u64>) -> Result<WalCommit> {
        let before = self.journal.appended_bytes();
        let sequence = commit(self)?;
        Ok(WalCommit { sequence, wal_bytes: self.journal.appended_bytes().saturating_sub(before) })
    }
    /// Validate a proposal on a disposable cut. No journal event, command
    /// identity allocation, transport or account mutation on the writer.
    pub fn inspect_decision(&self, record: &Encoded<DecisionRecord>, now_ns: u64) -> Result<()> {
        let decision = record.value();
        check_decision_cut(&self.appended, decision)?;
        self.state.check_new_identities(&decision.plan)?;
        let mut cut = (*self.state).clone();
        cut.apply_decision(decision, now_ns)
    }
    /// Commit the decision record its evaluator encoded.
    pub fn commit_decision(&mut self, record: &Encoded<DecisionRecord>, now_ns: u64) -> Result<()> {
        self.apply_embedding(Event::Decision { record: Arc::clone(record.value()), now_ns }, &[record.json()], &[record.sha256()]).map(|_| ())
    }
    /// Commit the raw response of service request `id`, encoded by the
    /// worker that read it.
    pub fn service_response(&mut self, id: u64, raw: &Encoded<str>) -> Result<()> {
        self.apply_embedding(Event::ServiceResponse { id, raw: Arc::clone(raw.value()) }, &[raw.json()], &[raw.sha256()]).map(|_| ())
    }
    /// Coverage returned after an outage: re-form the market memory.
    pub fn recover_market(&mut self, now_ns: u64) -> Result<u64> {
        self.apply(Event::MarketRecovered { now_ns })
    }
    /// `apply` of an event whose embedded values came with their journal
    /// JSON: the same checks, state transition, journal class and
    /// durability; the record holds the same payload.
    fn apply_embedding(&mut self, event: Event, values: &[&str], digests: &[String]) -> Result<u64> {
        self.check_wal_risk_headroom()?;
        if digests.len() != values.len() {
            return Err("an embedded value came without its digest".into());
        }
        self.commit_payload(event, values, digests)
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
    /// A working Maker at or through the observed opposite price violates
    /// the same passive boundary used for a new quote. Withdraw that
    /// generation only. A crossed observation is never a private fill.
    pub fn prepare_crossed_cancels(&mut self, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        if !self.state.config.contract.capabilities.cancel || self.state.active_orders().len() == 0 {
            return Ok(());
        }
        let Some(top) = self.state.economic_bbo_at(now_ns)? else { return Ok(()) };
        let top_ms = self.state.public_sources.get(crate::input::PublicStream::BookTicker.source())
            .and_then(|cursor| cursor.last.as_ref()?.transaction_ms);
        let mut commands = Vec::new();
        for (&id, managed) in self.state.active_orders() {
            let order = &managed.order;
            if managed.reduce_only || order.pending != Pending::None || order.remaining_bound() <= 0 {
                continue;
            }
            if (order.side > 0 && managed.price >= top.ask) || (order.side < 0 && managed.price <= top.bid) {
                // A late acknowledgement may refer to a generation that
                // did not exist at this quote. Equal ms gives no ordering.
                if self.state.generation_effective_ms(id, managed.generation)
                    .is_some_and(|effect| top_ms.is_none_or(|ms| ms <= effect))
                {
                    continue;
                }
                let key = OrderKey { id, generation: managed.generation };
                if self.state.reported_full(&key, order.total) { continue; }
                commands.push(Command {
                    id: self.state.next_command_id()?.checked_add(commands.len() as u64)
                        .ok_or("crossed cancel identity overflow")?,
                    action: Action::Cancel { key },
                });
            }
        }
        if !commands.is_empty() {
            self.apply(Event::Prepare {
                origin:CommandOrigin::CrossedBook,
                plan: Plan { commands }, now_ns,
                expires_ns: now_ns.checked_add(cancel_ttl_ns).ok_or("crossed cancel deadline overflow")?,
            })?;
        }
        Ok(())
    }

    /// Persist protection before preparing cancellations. The scheduler retains
    /// this obligation while unresolved commands are awaiting venue evidence.
    pub fn prepare_protective_cancels(&mut self, cancel_ttl_ns: u64, now_ns: u64, reason: String) -> Result<()> {
        self.configure_feedback_protection(cancel_ttl_ns, now_ns)?;
        if self.state.protective_cancel_ttl_ns != Some(cancel_ttl_ns)
            || self.state.last_decision.is_some()
        {
            self.apply(Event::ProtectiveCancelRequested {
                reason: Some(reason),
                cancel_ttl_ns,
                now_ns,
            })?;
        }
        let id = self.state.next_command_id()?;
        if let Work::ProtectiveCancel { plan, expires_ns } = self.next_work(now_ns, id)? {
            self.apply(Event::Prepare {
                origin:CommandOrigin::Protective,
                plan,
                now_ns,
                expires_ns,
            })?;
        }
        Ok(())
    }

    pub fn inspect_account(path:&Path)->Result<State> {
        Self::inspect_start(path,None)
    }

    /// Startup of a watchdog may overlap the primary's atomic publication.
    /// Retry only an unstable copy, never corruption of a stable image.
    pub fn inspect_live_account(path: &Path, budget: std::time::Duration) -> Result<State> {
        let start = std::time::Instant::now();
        let (seq, hash, bytes) = Journal::inspect(path, || start.elapsed() < budget)?;
        account::open(&bytes, seq, hash).map(|(state, _)| state)
    }

    fn check_handback(state:&State,head:(u64,[u8;32]),proof:Option<&crate::control::model::Watermark>,
        cut:&crate::control::model::Watermark)->Result<()> {
        cut.validate()?;
        let hash=crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid handback hash")?;
        let authorized = if state.handback_sequence == Some(cut.sequence) {
            proof.is_some_and(|p|p.sequence==cut.sequence && p.chain_sha256==cut.chain_sha256)
        } else { state.certified_stop() && head==(cut.sequence,hash) };
        if !authorized || !state.halted.contains(WATCHDOG_TAKEOVER_HALT)
            || !state.session_settled() || state.ledger.missing_fees()!=0 {
            return Err("unverified emergency handback".into());
        }
        Ok(())
    }
    pub fn inspect_start(path:&Path, marker:Option<&crate::control::model::Watermark>)->Result<State> {
        let (seq,hash,bytes)=Journal::read(path)?;
        let (state,proof)=account::open(&bytes,seq,hash)?;
        if let Some(cut)=marker { Self::check_handback(&state,(seq,hash),proof.as_ref(),cut)?; }
        Ok(state)
    }
    pub fn start_account(path:&Path,max_record:usize,marker:Option<&crate::control::model::Watermark>)->Result<Self> {
        Self::start_account_checked(path, max_record, marker, |_| Ok(()))
    }

    /// Check deployment bindings on the locked account before any session write.
    pub fn start_account_checked(
        path: &Path,
        max_record: usize,
        marker: Option<&crate::control::model::Watermark>,
        check: impl FnOnce(&State) -> Result<()>,
    ) -> Result<Self> {
        let (journal,bytes)=Journal::open(path,max_record)?;
        let (next,hash)=journal.head();
        let seq=next-1;
        let (state,proof)=account::open(&bytes,seq,hash)?;
        if let Some(cut) = marker {
            Self::check_handback(&state, (seq, hash), proof.as_ref(), cut)?;
        }
        check(&state)?;
        let mut engine=Self::assemble(state,journal,proof);
        if let Some(cut)=marker {
            if engine.state().handback_sequence.is_none() {
                engine.handback=Some(cut.clone());
                engine.commit(Event::AuthorizeHandback {promoted_sequence:cut.sequence})?;
            }
        }
        if !engine.state().awaiting_identity_after_stop() { engine.commit(Event::BeginSession)?; }
        Ok(engine)
    }
    pub fn authorized_handback(&self,cut:&crate::control::model::Watermark)->bool {
        self.state.handback_sequence==Some(cut.sequence) && self.handback.as_ref().is_some_and(|p|
            p.sequence==cut.sequence && p.chain_sha256==cut.chain_sha256)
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
    WaitUntil {
        at_ns: u64,
    },
}
impl Engine {
    /// Scheduler is deliberately independent of network I/O. It emits work
    /// from durable facts and the review timer; an adapter never chooses prices,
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
        // The bound service must verify both venue sweeps even when no
        // local order was posted. An empty local catalog cannot establish
        // the absence of ordinary or conditional orders at the venue.
        if sweeps(&self.state.halted)
            && self.state.adapter_binding.is_some() && self.state.service_identity.is_some()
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
        let expired = |side:i64| self.state.maker_valid_until_ns[usize::from(side<0)]
            .is_none_or(|end| now_ns>=end);
        let stale = self.state.active_orders().any(|(_,o)|!o.reduce_only && expired(o.order.side));
        if stale || self.state.protective_cancel_ttl_ns.is_some() {
            let cancel_ttl_ns=self.state.protective_cancel_ttl_ns.unwrap_or(self.state.feedback_cancel_ttl_ns);
            let global=self.state.protective_cancel_ttl_ns.is_some();
            // Withdraw dependent unsent Maker children even when their parent
            // still awaits reconciliation. Venue obligations remain live.
            if let Some((id, _)) = self.state.pending_commands().find(|(_, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Waiting | CommandStatus::Prepared
                ) && match &intent.command.action {
                    Action::Post {side,..} => global || expired(i64::from(*side)),
                    Action::Amend {key,..} => global || self.state.orders.get(&key.id)
                        .is_none_or(|o|expired(o.order.side)),
                    _=>false,
                }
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
            let mut commands = self.state.resting_cancels(next_command_id)?;
            if !global {
                commands.retain(|cmd| matches!(&cmd.action,Action::Cancel{key}
                    if self.state.orders.get(&key.id).is_some_and(|o|!o.reduce_only && expired(o.order.side))));
                for (k,cmd) in commands.iter_mut().enumerate() {
                    cmd.id=next_command_id.checked_add(k as u64).ok_or("cancel identity overflow")?;
                }
            }
            if !commands.is_empty() {
                return Ok(Work::ProtectiveCancel {
                    plan: Plan { commands },
                    expires_ns: now_ns
                        .checked_add(cancel_ttl_ns)
                        .ok_or("cancel deadline overflow")?,
                });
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
        // A booked Maker fill retires the verified health, not the review:
        // the booked basis (`State::account_basis`) keeps the decision and
        // every command confined to unwinding the booked position going
        // while the refresh runs. Its validities are the verified health's
        // own, so it expires no later. Without either, nothing below can be
        // judged and the refresh comes first.
        let Some(health) = self.state.account_basis().filter(|health| !health.expired(now_ns)) else {
            return Ok(Work::RefreshHealth);
        };
        let booked = self.state.health.is_none();
        // No send is automatically retried. Attempted commands need a response
        // or an explicit timeout event, even when a scheduler is called twice.
        for (id, command) in self.state.pending_commands() {
            if command.status == CommandStatus::Prepared && now_ns < command.expires_ns {
                if matches!(
                    command.command.action,
                    Action::Post { .. } | Action::Amend { .. }
                ) {
                    // Scheduling is not admission. The Attempt reducer
                    // projects current prices and funds all obligations
                    // before charging the request. Do not build the same
                    // target on this older scheduler clock as well.
                    if self.state.check_maker_commitment(command, now_ns).is_err() {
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
        // A renewal needs a verified account (`renewal_health_deadline`).
        // On the booked basis it waits for the refresh and the review goes
        // on; the venue countdown keeps running meanwhile.
        if safety.renewal_needed() && !booked {
            return renewal_work(&safety);
        }
        if self.state.model.is_some() && self.state.control.is_some() {
            let mut at_ns = self.state.decision_review_at(now_ns)?;
            for (_,o) in self.state.active_orders().filter(|(_,o)| !o.reduce_only) {
                if let Some(end)=self.state.maker_valid_until_ns[usize::from(o.order.side<0)] {
                    if end>now_ns { at_ns=at_ns.min(end); }
                }
            }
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
    /// Copy only the fenced account obligations into the independent emergency ledger.
    pub fn take_account(source:&Path,destination:&Path,max_record:usize,
        renew:impl FnOnce()->Result<()>,
        guard:impl FnOnce(&State)->Result<crate::fencing::Guard>)->Result<()> {
        let (seq,hash,bytes)=Journal::read(source)?;
        let (state,proof)=account::open(&bytes,seq,hash)?;
        renew()?;
        let fence=guard(&state)?;
        let journal=Journal::new(destination,max_record,(seq+1,hash));
        let mut engine=Self::assemble(state,journal,proof);
        engine.commit(Event::Trip {reason:WATCHDOG_TAKEOVER_HALT.into()})?;
        fence.finish();
        Ok(())
    }
}

/// Own orders and covered depth stay fixed during a decision. Build each
/// reducing side only on first use. A missing book side affects only
/// quantities that actually need it. No prefix survives its source cut.
#[derive(Clone, Default)]
struct ExitDepth {
    // Grow only on demand within this cut. Never clone depth into event snapshots.
    sides: std::rc::Rc<[std::cell::RefCell<Option<(i64, crate::facts::SweepPrefix)>>; 2]>,
}

impl ExitDepth {
    // Only a prefix that reached the requested limit or exhausted the
    // book can certify a size boundary. Never infer one from a failed build.
    fn exhausted_at(&self, position: i64) -> Option<i64> {
        let cache = self.sides[usize::from(position < 0)].borrow();
        let (limit, prefix) = cache.as_ref()?;
        let covered = prefix.covered_quantity();
        (*limit >= position.checked_abs()? && covered < *limit).then_some(covered)
    }

    fn exit_cost(&self, state: &State, position: i64, reference: i64) -> Result<i128> {
        if position == 0 { return Ok(0); }
        let side = if position > 0 { -1 } else { 1 };
        let quantity = position.checked_abs().ok_or("exit quantity overflow")?;
        let build = |limit: i64| state.book.sweep_prefix(side, limit, state.own_displayed_bounds()?)
            .map_err(|reason| format!("Unknown: exit liability: {reason}"));
        let mut cache = self.sides[usize::from(side > 0)].borrow_mut();
        let previous = cache.as_ref().map_or(0, |(limit, _)| *limit);
        if quantity > previous {
            let limit = quantity.max(previous.saturating_mul(2));
            *cache = Some((limit, build(limit)?));
        }
        let (_, prefix) = cache.as_ref().ok_or("missing exit depth")?;
        let adverse = prefix.adverse_product(side, reference, quantity)?;
        adverse.checked_mul(state.config.contract.notional_multiplier()?).ok_or_else(|| "exit slippage overflow".into())
    }
}

/// See `State::risk_cut`.
struct RiskCut {
    depth: ExitDepth,
    health: AccountHealth,
    base: FundedExposureBase,
}

/// Immutable market evidence for one decision or one independent send.
/// Preserve errors until a maker actually needs the corresponding fact.
struct MakerMarket {
    freshness: Result<()>,
    touch: Result<([i64; 2], DepthEvidence)>,
    band: Option<Result<[i128; 2]>>,
}

/// See `State::funded_exposure_base`.
#[derive(Clone, Copy)]
struct FundedExposureBase {
    wealth: i128,
    /// Outward price-atom bounds for the reconciled Mark.
    marks: [i64; 2],
    /// The signed position the base holds; `held` is its size.
    position: i64,
    held: i64,
    /// Worst adverse fill loss against the mark across all obligations.
    fill_loss: i128,
    // Lowest transfer price among executable generations on each side.
    transfer_price: [i64; 2],
    fill_loss_per_atom: [i128; 2],
}

impl FundedExposureBase {
    // Within a maintenance tier on either side of |held|, the requirement less the
    // transferred initial margin is affine plus convex sweep slippage.
    // Check the first and last reachable lot of each tier. Comparing
    // before rounding is sufficient since ceil is monotone and all
    // other cash flows are integral. Never pool opposite-side transfers.
    fn isolated_prefixes(&self, state: &State, cut: &RiskCut, own: i128,
        endpoints: [i64; 2], exits: [i128; 2]) -> Result<bool> {
        let contract = &state.config.contract;
        let lot = contract.units().lot;
        let unit = contract.notional(self.marks[1], lot)?;
        let (_, leverage) = contract.initial_margin_rate();
        if unit <= 0 || leverage <= 0 || self.held % lot != 0 {
            return Err("invalid isolated margin grid".into());
        }
        let held_lots = i128::from(self.held / lot);
        // For a given final position the most adverse fill pair exhausts
        // at least one order. The active constraint changes at all_filled.
        let [high, low] = endpoints;
        if low % lot != 0 || high % lot != 0 { return Err("off-grid isolated exposure".into()); }
        let buys = high.checked_sub(self.position).ok_or("buy quantity overflow")?;
        let sells = self.position.checked_sub(low).ok_or("sell quantity overflow")?;
        let all_filled = high.checked_sub(sells).ok_or("net quantity overflow")?;
        for (side, signed) in [high.max(0), low.min(0)].into_iter().enumerate() {
            if signed == 0 { continue; }
            let size = signed.checked_abs().ok_or("stress inventory overflow")?;
            let minimum = if side == 0 { low.max(lot) } else { (-high).max(lot) };
            let first_reachable = i128::from(minimum / lot);
            let end = contract.notional(self.marks[1], size)?;
            let transfer = self.transfer_price[side].min(self.marks[0]);
            let reference = self.marks[usize::from(signed > 0)];
            let kink = i128::from(all_filled / lot) * i128::from(signed.signum());
            let mut covered = false;
            for tier in &contract.maintenance {
                if tier.floor > end { break; }
                let first = (tier.floor / unit + i128::from(tier.floor % unit != 0)).max(first_reachable);
                let last = ((tier.cap - 1).min(end)) / unit;
                if first > last { continue; }
                let check = |lots: i128| -> Result<bool> {
                    let q = i64::try_from(lots).map_err(|_| "isolated lots overflow")? * lot;
                    let exit = if q == size { exits[side] } else {
                        cut.depth.exit_cost(state, q * signed.signum(), reference)?
                    };
                    let product = (lots * unit).checked_mul(tier.rate_numerator).ok_or("margin overflow")?;
                    let posted = if transfer == 0 || q <= self.held { 0 }
                        else { contract.notional(transfer, q - self.held)? };
                    let target = q * signed.signum();
                    let bought = buys.min(target.checked_sub(low).ok_or("buy prefix overflow")?);
                    let sold = sells.min(high.checked_sub(target).ok_or("sell prefix overflow")?);
                    let loss = self.fill_loss_per_atom[0] * i128::from(bought)
                        + self.fill_loss_per_atom[1] * i128::from(sold);
                    let left = own.checked_sub(loss).and_then(|x| x.checked_add(posted / leverage))
                        .ok_or("isolated equity overflow")?;
                    let right = (product / tier.rate_denominator).checked_sub(tier.cumulative)
                        .and_then(|x| x.checked_add(exit)).ok_or("isolated requirement overflow")?;
                    // With no unchecked interior lot, compare the two
                    // venue ceilings exactly. On longer intervals retain
                    // the affine bound so rounding cannot hide a deficit.
                    if last - first <= 1 {
                        let credit = left.checked_add(i128::from(posted % leverage != 0))
                            .ok_or("isolated equity overflow")?;
                        let debit = right.checked_add(i128::from(product % tier.rate_denominator != 0))
                            .ok_or("isolated requirement overflow")?;
                        return Ok(credit >= debit);
                    }
                    if left != right { return Ok(left > right); }
                    let credit = (posted % leverage).checked_mul(tier.rate_denominator);
                    let debit = (product % tier.rate_denominator).checked_mul(leverage);
                    Ok(credit.ok_or("transfer fraction overflow")? >= debit.ok_or("maintenance fraction overflow")?)
                };
                // Split at the transfer threshold and at the fill-loss
                // kink. Between them loss is affine and exit is convex.
                if !check(last)? || (first < last && !check(first)?) { return Ok(false); }
                if first < held_lots && held_lots < last && !check(held_lots)? { return Ok(false); }
                if kink != held_lots && first < kink && kink < last && !check(kink)? { return Ok(false); }
                if end < tier.cap { covered = true; break; }
            }
            if !covered { return Err("unsupported margin bracket".into()); }
        }
        Ok(true)
    }

    fn add_obligation(&mut self, state: &State, display: &OwnDisplay, quantity: i64) -> Result<()> {
        let contract = &state.config.contract;
        let side = usize::from(display.side < 0);
        let mark = self.marks[side];
        let mut worst_gap = 0;
        for order_price in display.prices.iter() {
            self.transfer_price[side] = self.transfer_price[side].min(order_price);
            let adverse = if display.side > 0 { order_price.saturating_sub(mark) } else { mark.saturating_sub(order_price) };
            worst_gap = worst_gap.max(adverse);
        }
        if worst_gap > 0 && quantity > 0 {
            let unit = contract.notional(worst_gap, 1)?;
            self.fill_loss_per_atom[side] = unit;
            self.fill_loss = unit.checked_mul(i128::from(quantity))
                .and_then(|loss| self.fill_loss.checked_add(loss)).ok_or("fill loss overflow")?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &self, state: &State, cut: &RiskCut, (low, high): (i64, i64), gross: i64,
        mut funding: AccountMargin, price: i64,
    ) -> Result<Funding<crate::control::select::FundingAudit>> {
        let contract = &state.config.contract;
        let health = &cut.health;
        let [lower_mark, upper_mark] = self.marks;
        let held = self.held;
        let margin_price = upper_mark.max(price);
        let short = cut.depth.exit_cost(state, low.min(0), lower_mark)?;
        let long = cut.depth.exit_cost(state, high.max(0), upper_mark)?;
        let exit = short.max(long);
        let held_exit = if self.position == low.min(0) { short }
            else if self.position == high.max(0) { long }
            else { cut.depth.exit_cost(state, self.position, self.marks[usize::from(self.position >= 0)])? };
        let reducing = only_unwinds(self.position, low, high);
        let extra_loss = if reducing && self.fill_loss > 0 {
            let residual = if self.position > 0 { low } else { high };
            let reference = if self.position > 0 { upper_mark } else { lower_mark };
            let residual_exit = cut.depth.exit_cost(state, residual, reference)?;
            unwind_extra_loss(self.fill_loss, held_exit, residual_exit)?
        } else {
            self.fill_loss
        };
        let loss = extra_loss.checked_add(exit).ok_or("contingent loss overflow")?;
        if loss > self.wealth {
            return Ok(Funding::Limited("contingent loss exceeds authorized resources".into()));
        }
        let covered = if reducing {
            true
        } else if let Some(own) = health.position_equity {
            // Each wallet test must combine fills, transfers and liquidation
            // at the SAME reachable inventory. Charging both full orders at
            // the largest |inventory| invents an unreachable combination and
            // can make a larger request pass after a smaller one failed.
            // Whole-account loss and principal remain reserved below.
            self.isolated_prefixes(state, cut, own, [high, low], [long, short])?
        } else {
            let required = contract.margin_requirement(contract.notional(upper_mark, held)?)?
                .checked_add(held_exit).ok_or("margin reserve overflow")?;
            health.equity.checked_sub(loss - held_exit).is_some_and(|left| left >= required)
        };
        // A pure unwind keeps its original principal and exit reserve.
        // Charge only the additional loss at the other reachable endpoint.
        funding.reserve_loss(extra_loss)?;
        if !covered {
            return Ok(Funding::Limited("contingent loss exceeds authorized resources".into()));
        }
        let reserved = margin_reserve_atoms(gross, self.position, low, high)
            .ok_or("counterquote reserve overflow")?;
        if let Funding::Limited(reason) = funding.check_obligations(contract, margin_price, reserved, [exit, held_exit])? {
            return Ok(Funding::Limited(reason));
        }
        state.safety.check_margin()?;
        Ok(Funding::Funded(crate::control::select::FundingAudit {
            reachable_atoms: [low, high], gross_atoms: gross, reserved_atoms: reserved,
        }))
    }
}

#[test]
fn print_distance_requires_strictly_prior_external_side() {
    let mut p = PublicPrints {
        replay: Default::default(),
        depth_packet: None, trade_distance: None, touch_history: Default::default(),
        from_sequence: 0, trades: Default::default(),
    };
    p.note_touch(10, 1, [Some(99), Some(101)]);
    p.note_touch(11, 3, [None, Some(103)]);
    p.note_touch(11, 2, [Some(98), Some(102)]);
    assert_eq!(p.distance_before(10, 1, 101), None);
    assert_eq!(p.distance_before(11, 1, 103), Some(2));
    assert_eq!(p.distance_before(11, -1, 98), Some(1));
    assert_eq!(p.distance_before(12, -1, 98), None);
    assert_eq!(p.distance_before(12, 1, 102), None);
    // The later L2 delivery cannot displace an already known newer
    // ticker. A conflict at the very same id affects only that side.
    assert_eq!(p.distance_before(12, 1, 103), Some(0));
    p.note_touch(11, 3, [Some(99), Some(104)]);
    assert_eq!(p.distance_before(12, 1, 104), None);
    assert_eq!(p.distance_before(12, -1, 99), None);
    p.note_touch(12, 4, [Some(100), Some(102)]);
    assert_eq!(p.distance_before(12, 1, 102), None);
    assert_eq!(p.distance_before(13, 1, 102), Some(0));
    p.restart(2);
    assert_eq!(p.distance_before(13, 1, 103), None);
}

// Research-only observer. Preserve the learner's order and never suppress a
// record on a slow recorder. Serialization is done by the capture thread.
impl Engine {
    pub fn record_public_cuts(&mut self, path:&Path, bytes:usize)
        -> Result<std::thread::JoinHandle<Result<u64>>> {
        use std::io::Write;
        if !self.state.public_study() {return Err("public cut recording requires a study".into());}
        let file=std::fs::File::create_new(path).map_err(|e|e.to_string())?;
        let mut out=std::io::BufWriter::new(flate2::write::GzEncoder::new(std::io::BufWriter::new(file),flate2::Compression::fast()));
        let seed=(self.wal_sequence(),&self.state.config,&self.state.adapter_binding);
        serde_json::to_writer(&mut out,&seed).map_err(|e|e.to_string())?;
        writeln!(out).map_err(|e|e.to_string())?;
        type Item=(u64,[u8;32],Event,(u64,u64,u64,Option<i64>,Option<i64>));
        let (tx,rx)=std::sync::mpsc::sync_channel::<Item>(bytes/std::mem::size_of::<Item>());
        let handle=std::thread::Builder::new().name("public-cuts".into()).spawn(move || {
            let mut count=0;
            for item in rx {
                serde_json::to_writer(&mut out,&item).map_err(|e|e.to_string())?;
                writeln!(out).map_err(|e|e.to_string())?;
                count+=1;
            }
            let encoder=out.into_inner().map_err(|e|e.to_string())?;
            encoder.finish().and_then(|mut file|file.flush()).map_err(|e|e.to_string())?;
            Ok(count)
        }).map_err(|e|e.to_string())?;
        let mut learner=self.observer.take().ok_or("missing public learner")?;
        self.set_observer(move |seq,hash,event,state| {
            let item=(seq,hash,event.clone(),state.public_replay_cut());
            learner(seq,hash,event,state);
            // A failed receiver propagates its IO error on join.
            let _=tx.send(item);
        });
        Ok(handle)
    }
}

impl State {
    fn public_replay_cut(&self)->(u64,u64,u64,Option<i64>,Option<i64>) {
        (self.sequence,self.clock_ns,self.book.sequence,
         self.book.bids.last_key_value().map(|x|*x.0),
         self.book.asks.first_key_value().map(|x|*x.0))
    }
}

#[test]
#[ignore="requires public study cuts"]
fn replay_public_cuts() {
    use std::io::BufRead;
    let replay=||{
        let input=std::fs::File::open(std::env::var_os("ETH_CUTS").unwrap()).unwrap();
        let mut lines=std::io::BufReader::new(flate2::read::MultiGzDecoder::new(input)).lines();
        let (mut seq,config,fingerprint):(u64,Config,String)=serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        let mut state=State::new(config).unwrap();
        state.apply_committed(&Event::BindAdapter{fingerprint},&mut None).unwrap();
        state.apply_committed(&Event::BeginPublicStudy,&mut None).unwrap();
        let mut counts=[0_u64;4];
        let mut summary=Vec::new();
        let mut timings=Vec::new();
        let mut identities=Vec::new();
        for line in lines {
            let (i,hash,mut event,expected):(u64,[u8;32],Event,_)=serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(i,seq+1);
            seq=i;
            match &mut event {
                Event::InstallModel{cuts_verified,..}|Event::InstallControl{cuts_verified,..}|Event::SwitchModel{cuts_verified,..}=>{
                    *cuts_verified=true;counts[1]+=1;
                }
                Event::Decision{..}=>counts[2]+=1,
                Event::HealthSystem{..}=>counts[3]+=1,
                _=>{}
            }
            let start=std::time::Instant::now();
            let mut next=state.clone();
            let cloned=start.elapsed().as_nanos();
            // Serialized cuts lose the immutable identity cache populated
            // by Model::encoded. Charge its reconstruction to total too.
            if let Event::SwitchModel{model,..}|Event::InstallModel{model,..}=&event {
                let identity=std::time::Instant::now();
                model.sha256().unwrap();
                identities.push(identity.elapsed().as_nanos());
            }
            next.apply_committed(&event,&mut None).unwrap_or_else(|e|panic!("cut {i}: {e}"));
            next.bind_model_install(&event,i,hash);
            assert_eq!(next.public_replay_cut(),expected,"cut {i}");
            counts[0]+=1;
            summary.push((expected,next.model_install.as_ref().map(|x|x.sequence),next.model_unavailable.is_some(),
                next.execution.orders.len(),next.commands.len(),next.ledger.position));
            state=next;
            let total=start.elapsed().as_nanos();
            let group=match event {
                Event::InstallModel{..}|Event::InstallControl{..}|Event::SwitchModel{..}=>"install",
                Event::EvidenceApplied{public_transport:true,..}=>"public",
                _=>"other",
            };
            timings.push((cloned,total,group));
        }
        for group in ["clone","total","install","public","other"] {
            let mut ns=timings.iter().filter_map(|&(copy,elapsed,kind)| match group {
                "clone"=>Some(copy),
                "total"=>Some(elapsed),
                _ if kind==group=>Some(elapsed),
                _=>None,
            }).collect::<Vec<_>>();
            if ns.is_empty() { continue; }
            ns.sort_unstable();
            eprintln!("{group} ns count={} p50={} p99={} max={} sum={}",ns.len(),ns[ns.len()/2],ns[ns.len()*99/100],ns.last().unwrap(),ns.iter().sum::<u128>());
        }
        eprintln!("identity within total ns count={} sum={}",identities.len(),identities.iter().sum::<u128>());
        assert!(counts[0]>0);
        eprintln!("records installs decisions health={counts:?} last={seq}");
        summary
    };
    let a=replay();
    let b=replay();
    assert_eq!(a.len(),b.len());
    for (i,(x,y)) in a.iter().zip(&b).enumerate(){assert_eq!(x,y,"event {i}");}
}
