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
/// Current serialized State and replay-semantics identity.
pub const STATE_VERSION: u32 = 249;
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
    fn margin_basis(&self, contract: &crate::contracts::Contract, position: i64) -> Result<[i128; 2]> {
        let equity = self.position_equity()?;
        let quantity = position.checked_abs().ok_or("isolated quantity overflow")?;
        let endpoint = |index: usize| -> Result<i128> {
            let price = self.position_mark[if position > 0 { 1 - index } else { index }];
            let value = contract.notional(price, quantity)? * i128::from(position.signum());
            equity[index].checked_sub(value).ok_or_else(|| "isolated basis overflow".into())
        };
        Ok([endpoint(0)?, endpoint(1)?])
    }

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
    reserve_bound: bool,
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
    pub observations: usize,
    pub parameter_bytes: usize,
    pub matured: u64,
    pub interrupted: u64,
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

/// A safety exit liability (`State::exit_liability`), money atoms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExitLiability {
    pub slippage: i128,
    pub fee: i128,
}

impl ExitLiability {
    pub(crate) fn total(self) -> Result<i128> {
        self.slippage.checked_add(self.fee).ok_or_else(|| "exit liability overflow".into())
    }
}

struct ControlAccountCut {
    depth: ExitDepth,
    obligations: BTreeMap<u64, OwnDisplay>,
    reachable: (i64, i64),
    funded_account: Option<(AccountHealth, AccountMargin, i64)>,
}

impl ControlAccountCut {
    fn margin(&self) -> Option<(AccountMargin, i64)> {
        self.funded_account.as_ref().map(|(_, margin, price)| (*margin, *price))
    }
}

/// Every reachable prefix must stay between the held position and flat.
/// No pending side may add inventory, even if the joint outcome is flat.
fn only_unwinds(held: i64, low: i64, high: i64) -> bool {
    held != 0 && low <= held && held <= high && low >= held.min(0) && high <= held.max(0)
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
            reserve_bound: health.reserved_orders.is_some(),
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
    ) -> Result<[i128; 2]> {
        let [reachable_exit, held_exit] = exit;
        let added_exit = reachable_exit.checked_sub(held_exit).ok_or("exit liability overflow")?.max(0);
        let required = |gross, exit: i128| -> Result<i128> {
            contract.margin_requirement(contract.notional(margin_price, gross)?)?
                .checked_add(exit)
                .ok_or_else(|| "margin reserve overflow".into())
        };
        let margin = required(reserved_atoms, reachable_exit)?;
        let principal = required(reserved_atoms.saturating_sub(self.held_atoms).max(0), 0)?;
        let added_margin = (principal - self.prepaid.min(principal))
            .checked_add(added_exit).ok_or("incremental margin overflow")?;
        if margin > self.equity {
            return Err("reachable prefix exceeds equity".into());
        }
        if added_margin > self.free_margin {
            let cause = if principal - self.prepaid.min(principal) > self.free_margin {
                "principal"
            } else {
                "exit reserve"
            };
            let credit = match (self.reserve_bound, self.prepaid) {
                (false, _) => "no bound reserve",
                (true, 0) => "bound reserve not credited",
                (true, _) => "bound reserve credited",
            };
            return Err(format!("incremental obligation exceeds available margin ({cause}, {credit})"));
        }
        Ok([margin, added_margin])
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
    fn predict(&self, room: u64) -> [[f64;3];3] {
        // Conditional on first handoff. In the shared-WAL path the second
        // write has no second fsync. Its standalone total latency serves
        // as a conservative proxy until paired writes are observed.
        let hits = |samples: &std::collections::VecDeque<Option<u64>>| samples.iter()
            .filter(|t| t.is_some_and(|d| d < room)).count() as f64;
        let pooled_n = self.single.iter().map(|v|v.len()).sum::<usize>();
        let pooled = (self.single.iter().map(hits).sum::<f64>() + 0.5)/(pooled_n as f64+1.);
        let prior = self.single.each_ref().map(|v| (hits(v)+pooled)/(v.len() as f64+1.));
        std::array::from_fn(|i| std::array::from_fn(|j| {
            let v = &self.paired[i][j];
            (hits(v)+prior[j])/(v.len() as f64+1.)
        }))
    }
}
fn delivery_op(intent: &Intent) -> usize {
    match intent.command.action {
        Action::Post{..} => 0, Action::Cancel{..} => 1, Action::Amend{..} => 2,
        Action::Reduce{..} => unreachable!("ordinary commands exclude protective reductions"),
    }
}

impl Intent {
    /// An ordinary command: one the economic decision made (it carries its
    /// decision certificate). It goes over the ordinary command connection
    /// (ws-fapi); a protective one (no certificate) over its own REST path.
    pub fn is_ordinary(&self) -> bool {
        self.decision_certificate.is_some()
    }

    /// Positive waiting time before handoff, with the whole network
    /// timeout reserved strictly inside the immutable intent deadline.
    pub fn admission_slack(deadline_ns: u64, now_ns: u64, timeout_ns: u64) -> Option<u64> {
        deadline_ns.checked_sub(now_ns)?
            .checked_sub(timeout_ns)?
            .checked_sub(1)
            .filter(|slack| *slack > 0)
    }

    pub fn no_delivery_window(&self, now_ns: u64, timeout_ns: u64) -> bool {
        self.status == CommandStatus::Prepared && self.is_ordinary()
            && self.attempted_ns.is_none() && self.sent_ns.is_none()
            && timeout_ns > 0
            && Self::admission_slack(self.expires_ns, now_ns, timeout_ns).is_none()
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
/// Bounded suffix of accepted aggregate trades in application order.
/// A new memory basis needs the trades before and after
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
    /// Last eviction in this observation origin. A preceding origin is
    /// represented by the stationary prehistory, never a truncated suffix.
    #[serde(deserialize_with = "crate::required_option")]
    pub prior_receive_ns: Option<u64>,
    /// (state sequence when applied, trade), oldest first.
    pub trades: imbl::Vector<(u64, crate::facts::PublicTrade)>,
}
impl PublicTradeBridge {
    /// Trades kept at most; older ones leave and move `from_sequence` up.
    pub const CAPACITY: usize = 8192;
    fn restart(&mut self, from_sequence: u64) {
        self.from_sequence = from_sequence;
        self.prior_receive_ns = None;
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
    /// The timing and completion share a WAL record, so replay cannot count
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
    /// model's memory initialization is bound to; the accepted trades
    /// applied since are replayed into that memory. Without it the market
    /// state is formed from rest at `now_ns`.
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
        /// Present only when an immutable delivery deadline forces
        /// withdrawal. Recheck the actual time inequality during replay.
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery_timeout_ns: Option<u64>,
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
    Restart,
    /// New statistical origin for a fenced primary. Preserve the execution
    /// epoch while orders, terminal reports or commands are outstanding.
    BeginWarmup,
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
    /// What of each order in `overlay` certainly shows on the book once the
    /// plan is prepared (the lower bound of `OwnDisplayedIndex`;
    /// `State::certain_display`): nothing of a post, an amended order by
    /// its amendment.
    certain: &'a [(u64, Option<OwnDisplay>)],
}

impl<'a> Obligations<'a> {
    fn of(base: &'a BTreeMap<u64, OwnDisplay>) -> Self {
        Self { base, overlay: &[], certain: &[] }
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
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.model, &other.model)
            && self.book.sequence == other.book.sequence
            && self.book.shares_queue_depth(&other.book)
            && Arc::ptr_eq(&self.own_displayed, &other.own_displayed)
            && Arc::ptr_eq(&self.certain, &other.certain)
            && self.book.epoch == other.book.epoch
            && self.gap == other.gap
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LearningOrigin {
    ids: IdentityWatermarks,
    awaiting_retirement: bool,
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

/// Runtime estimators have no payload at the final settled cut. In
/// particular their internal schemas must never be read to reopen that cut.
/// An active checkpoint always carries the full estimator, even if empty.
#[derive(Debug, Clone, Default)]
pub struct Rebuildable<T> {
    value: T,
    retired: bool,
}

impl<T> std::ops::Deref for Rebuildable<T> {
    type Target = T;
    fn deref(&self) -> &T { &self.value }
}
impl<T> std::ops::DerefMut for Rebuildable<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.retired = false;
        &mut self.value
    }
}
impl<T: Serialize> Serialize for Rebuildable<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.retired { serializer.serialize_none() } else { self.value.serialize(serializer) }
    }
}
fn read_estimator<'de, D, T>(decoder: D) -> std::result::Result<Rebuildable<T>, D::Error>
where D: serde::Deserializer<'de>, T: Deserialize<'de> + Default {
    Ok(match Option::<T>::deserialize(decoder)? {
        Some(value) => Rebuildable { value, retired: false },
        None => Rebuildable { value: T::default(), retired: true },
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Cleared by every subsequent mutation, including restart.
    #[serde(deserialize_with = "crate::required_option")]
    pub service_stop: Option<ServiceStop>,
    /// Consumed from the final record of the preceding run by Restart.
    #[serde(deserialize_with = "crate::required_option")]
    pub previous_service_stop: Option<ServiceStop>,
    /// The identity of the running service (`Event::ServiceIdentity`).
    #[serde(deserialize_with = "crate::required_option")]
    pub service_identity: Option<ServiceIdentity>,
    pub source_epochs: BTreeMap<String, u64>,
    pub public_sources: imbl::OrdMap<String, crate::input::PublicCursor>,
    #[serde(deserialize_with = "crate::required_option")]
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    #[serde(deserialize_with = "crate::required_option")]
    pub funding_history: Option<crate::facts::FundingHistory>,
    pub authority_sources: BTreeMap<String, crate::input::AuthorityObservation>,
    pub authority_faults: BTreeMap<String, String>,
    #[serde(deserialize_with = "crate::required_option")]
    pub reference_price: Option<crate::facts::OfficialMark>,
    #[serde(deserialize_with = "crate::required_option")]
    pub official_mark: Option<crate::facts::OfficialMark>,
    pub last_service_id: u64,
    #[serde(deserialize_with = "crate::required_option")]
    pub model_fault: Option<String>,
    /// Why filtering/decisions are unavailable; no elapsed wait clears this.
    #[serde(deserialize_with = "crate::required_option")]
    pub model_unavailable: Option<String>,
    /// Trained market law authenticated before retiring the prior basis.
    #[serde(deserialize_with = "crate::required_option")]
    pub replacement_market: Option<ReplacementMarket>,
    /// Durable count of available -> unavailable transitions in this WAL.
    pub model_outages: u64,
    /// Clock the installed model's market state was formed at.
    #[serde(deserialize_with = "crate::required_option")]
    pub model_since_ns: Option<u64>,
    pub services: imbl::OrdMap<u64, crate::service::Record>,
    #[serde(deserialize_with = "crate::required_option")]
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
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    settled_reports: crate::ledger::cold::Index<u64, TerminalReport>,
    #[serde(skip)]
    settled_native_terminals: Vec<SettledNativeTerminal>,
    #[serde(skip)]
    unsettled_terminal_ids: OnceLock<imbl::OrdSet<u64>>,
    pub commands: imbl::OrdMap<u64, Intent>,
    identity_watermarks: IdentityWatermarks,
    /// Exclusive ID bounds at BeginWarmup, independent of ledger retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    learning_origin: Option<LearningOrigin>,
    /// Derived from the durable command table. A decoded checkpoint rebuilds it once.
    #[serde(skip)]
    pending_command_index: OnceLock<PendingCommandIndex>,
    #[serde(deserialize_with = "crate::required_option")]
    pub health: Option<AccountHealth>,
    #[serde(deserialize_with = "crate::required_option")]
    pub system_health: Option<crate::health::SystemHealth>,
    /// WAL-ordered budget for new K8 samples. None: no budget granted yet,
    /// sampling paused.
    #[serde(deserialize_with = "crate::required_option")]
    calibration_index_budget: Option<u32>,
    /// The installed released model (final design §10): shared, immutable.
    #[serde(deserialize_with = "crate::required_option")]
    pub model: Option<Arc<Model>>,
    /// The public market state under the installed model: analytic Hawkes
    /// memory, covariates and coverage (`MarketState::apply`).
    #[serde(deserialize_with = "crate::required_option")]
    pub market: Option<Arc<MarketState>>,
    #[serde(skip)]
    market_inputs: Option<MarketInputs>,
    /// The conditional execution belief over own orders (`ExecutionBelief::condition`).
    #[serde(deserialize_with = "read_estimator")]
    pub execution: Rebuildable<ExecutionBelief>,
    #[serde(skip)]
    execution_inputs: Option<ExecutionInputs>,
    /// The immutable control snapshot the decisions read (final design §11).
    #[serde(deserialize_with = "crate::required_option")]
    pub control: Option<Arc<ControlSnapshot>>,
    model_cuts_verified: bool,
    control_cuts_verified: bool,
    /// Public training and scoring cuts from the latest verified installation.
    /// They are retained independently of the active model and control rights.
    #[serde(deserialize_with = "crate::required_option")]
    market_cut_receipt: Option<MarketCutReceipt>,
    /// The preceding receipt, kept during the handoff between model publications.
    #[serde(deserialize_with = "crate::required_option")]
    previous_market_cut_receipt: Option<MarketCutReceipt>,
    /// Publication time of the most recently withdrawn control snapshot.
    #[serde(deserialize_with = "crate::required_option")]
    control_withdrawn_through_ns: Option<u64>,
    /// The last committed decision and the review it is held to.
    #[serde(deserialize_with = "crate::required_option")]
    pub last_decision: Option<Arc<DecisionRecord>>,
    /// Coordinates only, rebuilt on a live scan. No checkpoint or WAL warm start.
    #[serde(skip)]
    quote_seed: [Option<(i64, i64)>; 2],
    // Process-local empirical write clocks, including the WAL barrier.
    #[serde(skip)]
    delivery: Arc<Delivery>,
    #[serde(skip)]
    pair_withdrawals: BTreeMap<String,u64>,
    /// The analytic Hawkes memory of a retired epoch, kept for the next
    /// model whose exponential basis, mark maps and channel identities are
    /// the same (final design §11): only the baseline, excitation weights or
    /// mark law changed, so the memory is reused and no warm-up is repeated.
    #[serde(deserialize_with = "crate::required_option")]
    pub carried_memory: Option<CarriedMemory>,
    /// Accepted public trades since the last history origin. Retained
    /// across covered basis changes, with an explicit evicted prefix.
    pub public_trade_bridge: PublicTradeBridge,
    /// Configured protective cancel lifetime, committed before evaluating actions.
    pub feedback_cancel_ttl_ns: u64,
    /// Durable cancel obligation retained across receipts and process restart.
    #[serde(deserialize_with = "crate::required_option")]
    pub protective_cancel_ttl_ns: Option<u64>,
    /// Live diagnostics only. Never used for authorization or recovery.
    #[serde(skip)]
    pub protection_reason: Option<String>,
    /// Model epochs installed on this journal (`InstallModel`).
    pub model_epoch: u64,
    /// The Core WAL record (journal sequence and chain hash) of the
    /// `InstallModel` or `SwitchModel` that installed the current model:
    /// the decision's Model epoch (`EpochTrace::model_install`). Bound by
    /// the writer and by replay once that record joined the chain; cleared
    /// with the model.
    #[serde(deserialize_with = "crate::required_option")]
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
    #[serde(deserialize_with = "crate::required_option")]
    pub recovery: Option<crate::recovery::Report>,
    #[serde(deserialize_with = "crate::required_option")]
    pub handback_sequence: Option<u64>,
    #[serde(deserialize_with = "crate::required_option")]
    pub operating_opening: Option<OperatingOpening>,
    pub operating_ledger: crate::operating_ledger::OperatingLedger,
    pub transport_evidence: imbl::OrdMap<u64, String>,
    pub requests: crate::request_budget::ManagedRequests,
    #[serde(deserialize_with = "crate::required_option")]
    pub last_public_trade: Option<crate::facts::PublicTrade>,
    #[serde(deserialize_with = "crate::required_option")]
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
    #[serde(deserialize_with = "read_estimator")]
    pub(crate) surface: Rebuildable<crate::control::surface::Surface>,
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
    mark_ns: u64,
    config: Arc<Config>,
    booking_count: usize,
    cash_count: usize,
}

impl FundedPortfolio {
    pub fn expires_ns(&self) -> u64 { self.until }
}

impl State {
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
            if remaining<=0 || contract.execution_fee_reserve(o.price,remaining,false,now).ok()?!=0 {return None;}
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
            legs, endpoints:(low,high), position,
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
            || self.book.invalid.is_some() || (self.book.epoch,self.book.sequence) != (p.epoch,p.sequence)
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
                || self.config.contract.execution_fee_reserve(leg.price,leg.remaining,false,now).ok()!=Some(0)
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

impl State {
    /// Recover the settled native boundary for an exact generation from the
    /// durable terminal index, including when its WAL record was compacted.
    pub fn settled_native_terminal(&self, key: &OrderKey) -> Result<Option<SettledNativeTerminal>> {
        Ok(self.settled_reports.get(&key.id)?
            .filter(|report| &report.order == key)
            .and_then(|report| report.settled_native_terminal()))
    }

    /// Venue price in atoms. A market reduction stores the risk mark in
    /// ManagedOrder, but the venue reports zero for its absent limit.
    pub fn venue_order_price(&self, id: u64) -> Result<i64> {
        let managed = self.orders.get(&id).ok_or("unknown venue order")?;
        if managed.reduce_only {
            match self.commands.get(&id).map(|intent| &intent.command.action) {
                Some(Action::Reduce { limit: None, .. }) => return Ok(0),
                Some(Action::Reduce { limit: Some(_), .. }) => {}
                _ => return Err("reduce order lacks its originating command".into()),
            }
        }
        Ok(managed.price)
    }

    pub fn terminal_report_count(&self) -> usize {
        self.terminal_reports.len() + self.settled_reports.len()
    }

    /// The ledger checks net position and each order checks its cumulative
    /// quantity independently. Also prove the identity join in both directions,
    /// without building another index over historical executions.
    pub(crate) fn validate_execution_ownership(&self) -> Result<()> {
        let mut remaining = self.orders.values().try_fold(0usize, |count, managed| {
            count.checked_add(managed.order.trades().count())
                .ok_or("recovered execution count overflow")
        })?;
        self.ledger.visit_executions(|trade| {
            if trade.forced_close_reason.is_some() { return Ok(()); }
            let managed = trade.managed_order_id.and_then(|id| self.orders.get(&id))
                .ok_or("recovered execution lacks a managed order")?;
            if managed.order.side != trade.side || managed.order.trade_quantity(trade.id) != Some(trade.quantity) {
                return Err("recovered order and ledger execution disagree".into());
            }
            remaining = remaining.checked_sub(1).ok_or("execution missing from recovered orders")?;
            Ok(())
        })?;
        if remaining != 0 { return Err("recovered order execution lacks a unique ledger entry".into()); }
        Ok(())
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
        let closed = || Event::OrderClosed {
            order_id: id,
            generation: report.order.generation,
            total: report.total,
            filled: report.filled,
            evidence: report.evidence,
        };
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
                self.apply_scoped(&closed(), joint_frame)?;
            } else if !managed.order.terminal
                || managed.order.total != report.total
                || (intent.status == CommandStatus::Rejected) == receipt.outcome.confirms_command()
            {
                return Err("resolved command conflicts with terminal report".into());
            }
        } else if managed.order.pending == Pending::None {
            self.apply_scoped(&closed(), joint_frame)?;
        } else {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
        }
        Ok(())
    }


    fn interrupt_observation(&mut self, reason: &str) -> Result<()> {
        self.surface.interrupt(if reason.contains("time discontinuity") { "clock" }
            else if reason.contains("connection") { "disconnect" } else { "gap" });
        if self.model.is_some() && self.market.is_some() && self.model_unavailable.is_none() {
            self.apply_inner(&Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: self.clock_ns,
            })?;
        }
        Ok(())
    }
    pub fn new(mut config: Config) -> Result<Self> {
        // Genesis has no reconciled closing WAL anchor.
        config.volume_progress = None;
        config.contract.validate()?;
        config.mandate.validate()?;
        // The strategy ledger records self-financing gains and losses only.
        // Account equity and operating capital come from reconciled exchange
        // facts of the dedicated account.
        let ledger = Ledger::with_contract(&config.contract)?;
        let requests = config.requests.clone();
        let safety = crate::safety::Safety::new(config.safety_policy.clone())?;
        let book = crate::facts::Book::new(*config.contract.units())?;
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
            model_since_ns: None,
            carried_memory: None,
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
            learning_origin: None,
            pending_command_index: OnceLock::from(PendingCommandIndex::default()),
            health: None,
            system_health: None,
            calibration_index_budget: None,
            model: None,
            market: None,
            execution: Default::default(),
            execution_inputs: None,
            market_inputs: None,
            control: None,
            model_cuts_verified: false,
            control_cuts_verified: false,
            market_cut_receipt: None,
            previous_market_cut_receipt: None,
            control_withdrawn_through_ns: None,
            last_decision: None,
            quote_seed: [None; 2],
            delivery: Default::default(),
            pair_withdrawals: Default::default(),
            feedback_cancel_ttl_ns,
            protective_cancel_ttl_ns: None,
            protection_reason: None,
            model_epoch: 0,
            model_install: None,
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
            position_confirmed: false,
            reduce_halts: BTreeSet::new(),
            last_reduce_refusal: None,
            service_through_ms: [None; 2],
            surface: Default::default(),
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
        frame.validate()?;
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
            .ok_or("Unknown: missing reconciled account facts")?;
        if now < health.observed_ns
            || now >= health.valid_until_ns
            || self.ledger.missing_fees() != 0
            || health.reconciled_position != self.ledger.position
            || self.halted.contains("reconciliation_required")
        {
            return Err("Unknown: stale or unresolved core facts".into());
        }
        Ok(health)
    }
    /// A pending request still needs valid health but already owns the
    /// in-flight slot. A new attempt must also be able to claim that slot.
    /// This check never advances the authoritative clock or generation.
    pub fn renewal_health_deadline(&self, now: u64, admission_ns: u64, pending: bool) -> Result<Option<u64>> {
        let end = now.checked_add(admission_ns).ok_or("renewal admission overflow")?;
        let Ok(health) = self.healthy(end) else { return Ok(None) };
        if now < health.observed_ns { return Ok(None); }
        let Some(feeds) = &self.system_health else { return Ok(None) };
        let deadline = [
            health.valid_until_ns, health.public_valid_until_ns, health.private_valid_until_ns,
            health.transport_valid_until_ns, feeds.book.valid_until_ns.unwrap_or(0),
            feeds.private.valid_until_ns.unwrap_or(0), feeds.account.valid_until_ns.unwrap_or(0),
        ].into_iter().min().ok_or("empty health deadlines")?;
        if end >= deadline { return Ok(None); }
        let mut safety = self.safety.clone();
        let rules = self.config.contract.identity.rules_version;
        safety.tick(now / 1_000_000)?;
        if !safety.healthy(rules) || (!pending && safety.renewal_in_flight()) {
            return Ok(None);
        }
        safety.tick(end / 1_000_000)?;
        Ok(safety.healthy(rules).then_some(deadline))
    }

    fn healthy(&self, now: u64) -> Result<&AccountHealth> {
        self.check_risk_feeds(now)?;
        self.reconciled(now)
    }

    fn check_risk_feeds(&self, now: u64) -> Result<()> {
        if !self.halted.is_empty() {
            return Err("core risk halt active".into());
        }
        if let Some(h) = &self.system_health
            && let Some((name, feed)) = h.risk_blocker(now)
        {
            return Err(format!("Unknown: unusable risk feed {name} {:?}, expired_ns={:?}",
                feed.status, feed.valid_until_ns.map(|end| now.saturating_sub(end))));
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
    /// Enclose the latest Mark in integer price atoms. The upper end
    /// bounds margin and long liquidation slippage. The lower end
    /// bounds short cover slippage and the loss on a pending bid.
    fn risk_marks(&self, h: &AccountHealth) -> Result<[i64; 2]> {
        match &self.official_mark {
            Some(mark) if mark.receive_ns > h.observed_ns =>
                Ok([mark.floor_ticks(1)?, mark.margin_atoms()?]),
            _ => Ok([h.mark_price; 2]),
        }
    }

    fn exit_reference(&self, h: &AccountHealth, position: i64) -> Result<i64> {
        Ok(self.risk_marks(h)?[usize::from(position >= 0)])
    }

    /// The account health judged at the latest mark (`latest_mark`): the
    /// account equity follows the latest Mark; free margin and isolated
    /// collateral only credit increases after private reconciliation. A market frame thus never clears the
    /// account health (FINAL_SYSTEM_DESIGN 15.6.1), and nothing that
    /// depends on the mark is judged at an older one.
    fn marked(&self, h: &AccountHealth) -> Result<AccountHealth> {
        let [lower, upper] = self.risk_marks(h)?;
        let adverse = if self.ledger.position > 0 { lower } else { upper };
        let value = if adverse == 0 { 0 } else { self.ledger.marked_position(adverse)? };
        let mut updated = h.clone();
        if let Some(cut) = h.isolated_account {
            // The isolated PnL belongs to the position-risk response's own
            // Mark. Take the endpoint giving the largest possible loss.
            let anchor = cut.position_mark[usize::from(self.ledger.position > 0)];
            let loss = value
                .checked_sub(self.ledger.marked_position(anchor)?)
                .ok_or("isolated mark change overflow")?.min(0);
            updated.position_equity = Some(cut.position_equity()?[0]
                .checked_add(loss).ok_or("position equity overflow")?);
        }
        if lower == h.mark_price && upper == h.mark_price {
            return Ok(updated);
        }
        let change = value
            .checked_sub(self.ledger.marked_position(h.mark_price)?)
            .ok_or("mark change overflow")?;
        let loss = change.min(0);
        let held = self
            .ledger
            .position
            .checked_abs()
            .ok_or("position overflow")?;
        // The venue's margin of the held position moves with the Mark; the
        // safety exit liability is the observed book's, charged where the
        // health is checked (`State::safety_health`), not in free margin.
        let margin = |price| -> Result<i128> {
            self.config
                .contract
                .margin_requirement(self.config.contract.notional(price, held)?)
        };
        let rise = margin(upper)?
            .checked_sub(margin(h.mark_price)?)
            .ok_or("margin change overflow")?
            .max(0);
        updated.mark_price = upper;
        updated.equity = h.equity.checked_add(change).ok_or("equity overflow")?;
        updated.free_margin = h
            .free_margin
            .checked_add(loss)
            .and_then(|m| m.checked_sub(rise))
            .ok_or("free margin overflow")?;
        if h.isolated_account.is_none() {
            updated.position_equity = h
                .position_equity
                .map(|own| own.checked_add(loss).ok_or("position equity overflow"))
                .transpose()?;
        }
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
        // Account facts are evidence and are never refused here: a held
        // position whose exit liability is not certifiable on the observed
        // book (`State::exit_liability`) leaves the interlock unhealthy, so
        // no new risk is sent, while cancels and reductions go on.
        let (isolated_equity, margin) = self.position_margin_without_exit(&marked, notional)?;
        let maintenance_and_exit = match self.exit_liability(
            self.ledger.position, self.exit_reference(&marked, self.ledger.position)?, marked.mark_price, h.observed_ns,
        ) {
            Ok(exit) => Some(margin.checked_add(exit.total()?).ok_or("margin reserve overflow")?),
            Err(reason) if reason.starts_with("Unknown") => None,
            Err(reason) => return Err(reason),
        };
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
    /// Peak marked trading loss since the operating opening. Transfers are
    /// excluded by the trading ledger. This statistic never gates trading.
    fn observe_trading_loss(&mut self, mark: OperatingMark) -> Result<()> {
        let Some(opening) = &self.operating_opening else {
            return Ok(());
        };
        let decimals = self.config.contract.money_decimals;
        let factor = 10_i128.pow(u32::from(crate::RESIDUAL_DECIMALS - decimals));
        if self.ledger.missing_fees() != 0 || self.operating_ledger.closing.is_some() {
            return Ok(());
        }
        let opening = opening.trading_wealth_18()?;
        let (cash, _) = self.ledger.exact_trading_cash_ratio(decimals)?;
        // An unrepresentable sub-settlement observation cannot update a
        // diagnostic and must not reject the venue frame.
        let Ok(position) = mark.position_value_18(&self.config.contract, self.ledger.position) else {
            return Ok(());
        };
        let loss = cash.checked_add(position).and_then(|wealth| opening.checked_sub(wealth))
            .ok_or("trading loss overflow")?;
        let loss = loss.div_euclid(factor)
            .checked_add(i128::from(loss.rem_euclid(factor) != 0))
            .ok_or("trading loss rounding overflow")?;
        self.safety.consumed_loss = self.safety.consumed_loss.max(loss);
        Ok(())
    }

    /// Dedicated account equity in the BBO coordinate, from the current
    /// committed private cut. Used to invalidate an incompatible publication.
    pub fn reconciled_economic_wealth(&self) -> Result<crate::control::interval::Interval> {
        self.economic_equity_at_account(self.economic_bbo_at(self.clock_ns)?)
    }

    fn economic_equity_at_account(
        &self, bbo: Option<&crate::facts::Ticker>,
    ) -> Result<crate::control::interval::Interval> {
        use crate::control::{interval::Interval, reward::{AccountingMark, EconomicPrice, inventory_basis}};
        // Move directly from the private equity and its own Mark to X.
        // The conservative margin price and adverse equity use different
        // endpoints and cannot serve as one accounting observation.
        let health = self.reconciled(self.clock_ns)?;
        if !self.position_confirmed || self.clock_ns >= health.private_valid_until_ns {
            return Err("Unknown: operating wealth needs current reconciled private evidence".into());
        }
        let contract = &self.config.contract;
        let equity = Interval::from_integer(health.equity)
            .div_positive(Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals))))?;
        let x = bbo.map(|ticker| EconomicPrice::from_bbo_atoms(ticker.bid, ticker.ask)).transpose()?;
        let exact_mark = i128::from(health.mark_price)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .ok_or("account Mark scale overflow")?;
        let mark = AccountingMark::from_exact_atoms(exact_mark)?;
        equity.add(inventory_basis(contract, self.ledger.position, x, Some(mark))?)
    }

    /// Upper bound on our visible size at each price. An unresolved amend
    /// can be visible at either price until the exchange confirms its effect.
    pub fn own_displayed_bounds(&self) -> Result<&BTreeMap<(i64, i64), i128>> {
        Ok(self.own_displayed_index()?.totals.as_ref())
    }

    /// Lower bound on our visible size at each price: what certainly shows
    /// on the venue's book (`OwnDisplayedIndex`). Where it differs from
    /// `own_displayed_bounds` the level is ambiguous: an observation of it
    /// cannot tell own from external quantity and is censored.
    pub fn own_displayed_certain(&self) -> Result<&BTreeMap<(i64, i64), i128>> {
        Ok(self.own_displayed_index()?.certain.as_ref())
    }

    /// Whether the public level (side, price atoms) mixes own and external
    /// quantity ambiguously (the two bounds differ there).
    pub fn own_display_ambiguous(&self, side: i64, price: i64) -> Result<bool> {
        let index = self.own_displayed_index()?;
        Ok(index.totals.get(&(side, price)) != index.certain.get(&(side, price)))
    }

    fn own_displayed_index(&self) -> Result<&OwnDisplayedIndex> {
        self.own_displayed
            .get_or_init(|| {
                let mut index = OwnDisplayedIndex::default();
                for (&id, _) in self.active_orders() {
                    index.replace(id, self.own_displayed_contribution(id)?, self.own_certain_contribution(id)?)?;
                }
                Ok(index)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The obligation an own order holds: its remaining bound at its price
    /// and, while an amendment is unresolved, also at the amendment's new
    /// and previous prices (`amend`, atoms). None when nothing of it can
    /// execute. The one rule of the Core's index and of a prepared plan's
    /// orders (`check_live_plan`).
    fn display_of(managed: &ManagedOrder, amend: Option<(i64, i64)>) -> Result<Option<OwnDisplay>> {
        let order = &managed.order;
        let size = i128::from(order.remaining_bound());
        if order.terminal || size == 0 {
            return Ok(None);
        }
        let mut prices = OwnPrices::one(managed.price);
        if let Some((new, previous)) = amend {
            prices.insert(new)?;
            prices.insert(previous)?;
        }
        Ok(Some(OwnDisplay { side: order.side, prices, size }))
    }

    fn own_displayed_contribution(&self, id: u64) -> Result<Option<OwnDisplay>> {
        let Some(managed) = self.orders.get(&id).filter(|managed| !managed.order.terminal) else {
            return Ok(None);
        };
        let order = &managed.order;
        if order.remaining_bound() == 0 {
            return Ok(None);
        }
        let amend = self.pending_amend_prices(id, managed)?.map(|(_, new, old)| (new, old));
        Self::display_of(managed, amend)
    }

    /// What of an own order certainly shows on the venue's book (the lower
    /// bound of `OwnDisplayedIndex`), with its unresolved amendment `amend`
    /// (new price, previous price; atoms):
    /// - confirmed, no command pending: in full at its price;
    /// - an amendment pending that changes the price: nothing (the venue may
    ///   already have moved it, the old price no longer holding it);
    /// - one that keeps the price: min(total, new total) − filled there;
    /// - a placement unconfirmed or a cancel pending: nothing.
    fn certain_display(managed: &ManagedOrder, amend: Option<(i64, i64)>) -> Result<Option<OwnDisplay>> {
        let order = &managed.order;
        if order.terminal {
            return Ok(None);
        }
        match order.pending {
            Pending::None => Self::display_of(managed, None),
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total } => {
                let (new, previous) = amend.ok_or("unresolved amend lacks price evidence")?;
                if new != previous {
                    return Ok(None);
                }
                let size = i128::from(order.total.min(new_total).checked_sub(order.filled).ok_or("own remaining quantity overflow")?);
                Ok((size > 0).then_some(OwnDisplay { side: order.side, prices: OwnPrices::one(previous), size }))
            }
            Pending::Place | Pending::UnknownPlace | Pending::Cancel | Pending::UnknownCancel => Ok(None),
        }
    }

    fn own_certain_contribution(&self, id: u64) -> Result<Option<OwnDisplay>> {
        let Some(managed) = self.orders.get(&id).filter(|managed| !managed.order.terminal) else {
            return Ok(None);
        };
        Self::certain_display(managed, self.pending_amend_prices(id, managed)?.map(|(_, new, old)| (new, old)))
    }

    /// Pending replacement generation, new price and previous confirmed
    /// price in atoms. No reservation is interpreted as a venue update.
    fn pending_amend_prices(&self, id: u64, managed: &ManagedOrder) -> Result<Option<(u64, i64, i64)>> {
        let mut amend = None;
        if matches!(managed.order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. }) {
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
            if let Action::Amend { new_generation, price, .. } = &intent.command.action {
                amend = Some((
                    *new_generation,
                    price
                        .checked_mul(self.config.contract.units().tick)
                        .ok_or("amend price overflow")?,
                    intent.previous_price.ok_or("unresolved amend lacks previous price")?,
                ));
            }
        }
        Ok(amend)
    }

    /// Prefix exposure and visible exit liquidity need no private balance.
    /// They do not establish margin, reconciliation or whole-path safety.
    fn check_prefix_exposure(&self, now: u64, obligations: Obligations<'_>, active: usize) -> Result<((i64, i64), i64)> {
        if active.max(obligations.len()) > self.venue_order_limit(now) {
            return Err("active order capacity exceeded".into());
        }
        let (low, high) = self.reachable_inventory_from(obligations)?;
        // Gross: |position| plus every remaining order on both sides.
        let gross = i128::from(high) - i128::from(low) + i128::from(self.ledger.position).abs();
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
                        side: i64::from(*side), prices: OwnPrices::one(price), size: i128::from(quantity),
                    });
                }
                Action::Amend { key, price, total_lots, .. } => {
                    let managed = self.orders.get(&key.id).ok_or("pending amendment lacks an order")?;
                    if managed.order.terminal { continue; }
                    let (price, total) = self.units(*price, *total_lots)?;
                    let residual = total.checked_sub(managed.order.filled).ok_or("pending residual overflow")?.max(0);
                    let display = obligations.entry(key.id).or_insert_with(|| OwnDisplay {
                        side: managed.order.side, prices: OwnPrices::one(managed.price), size: 0,
                    });
                    display.size = display.size.max(i128::from(residual));
                    display.prices.insert(price)?;
                    if let Some(previous) = intent.previous_price {
                        display.prices.insert(previous)?;
                    }
                }
                _ => {}
            }
        }
        Ok(obligations)
    }

    fn reachable_inventory_from(&self, obligations: Obligations<'_>) -> Result<(i64, i64)> {
        let mut buy = 0i128;
        let mut sell = 0i128;
        for (_, display) in obligations.iter() {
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

    /// The reconciled inventory lattice and gross obligations used to size
    /// a continuation. The gross count must fit the continuation's encoding.
    pub fn funded_continuation_domain(&self, now_ns: u64)
        -> Result<(std::ops::RangeInclusive<i64>, u32)> {
        let account = self.control_account_cut(now_ns)?;
        let lattice = self.funded_inventory_lattice(now_ns, &account)?;
        // Buy and sell residuals can coexist. At this cut their joint
        // upper bound is the width of the reachable interval, which
        // already includes live orders. Count the booked position once.
        let held = self.ledger.position / self.config.contract.units().lot;
        let gross = held.unsigned_abs().checked_add(lattice.end().abs_diff(*lattice.start()))
            .ok_or("funded gross support overflow")?;
        let gross = u32::try_from(gross).map_err(|_| "funded gross lots exceed continuation encoding")?;
        Ok((lattice, gross))
    }

    fn check_account_lattice(&self, account: &ControlAccountCut) -> Result<()> {
        let (low, high) = account.reachable;
        self.check_complete_mandate()?;
        if !self.position_confirmed || self.unsettled_terminal_ids().iter().any(|id| {
            self.orders.get(id).is_none_or(|managed| {
                let report = &self.terminal_reports[id];
                report.order.generation != managed.generation
                    || report.filled < managed.order.filled || report.filled > report.total
            })
        }) {
            return Err("Unknown: inventory lattice requires confirmed inventory and bounded execution obligations".into());
        }
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        if lot <= 0 || low % lot != 0 || high % lot != 0 || self.ledger.position % lot != 0 {
            return Err("Unknown: account obligations outside the inventory lot lattice".into());
        }
        Ok(())
    }

    fn funded_inventory_lattice(
        &self,
        now_ns: u64,
        account: &ControlAccountCut,
    ) -> Result<std::ops::RangeInclusive<i64>> {
        let (low, high) = account.reachable;
        let mandate = &self.config.mandate;
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        let (health, margin, price) = account.funded_account.as_ref()
            .ok_or("Unknown: inventory lattice requires a reconciled private account")?;
        let marks = self.risk_marks(health)?;
        let price = *price;
        let position = self.ledger.position;
        // Search additional lots. The current endpoints already contain
        // existing same-side orders, so never append their residual twice.
        let gross_base = (i128::from(high) - i128::from(low) + i128::from(position).abs())
            / i128::from(lot);
        let gross_base = i64::try_from(gross_base).map_err(|_| "inventory obligation overflow")?;
        let capacity = (i64::MAX / lot - gross_base).max(0);
        let liability = |signed| {
            account.depth.liability(self, signed, marks[usize::from(signed >= 0)], price, now_ns).and_then(ExitLiability::total)
        };
        let held_exit = liability(position);
        // Per direction: the liability of each current extreme is read
        // only where it is defined. Expanding one direction does not change
        // the other extreme, which was funded when its order was admitted
        // and stays under its own protection; an opposite extreme whose
        // exit is not certifiable now (its reducing book side) is that
        // side's Unknown and does not veto this direction. A defined
        // opposite liability still enters the max: only one extreme is
        // realized, and the larger one is what the account must carry.
        let extremes = [low.min(0), high.max(0)];
        let extreme_exit = extremes.map(|q| if q == position { held_exit.clone() } else { liability(q) });
        let funded_in = |direction: i64| -> i64 {
            if !mandate.allows_side(direction) { return 0; }
            let Ok(held) = held_exit.as_ref() else { return 0 };
            let side = usize::from(direction > 0);
            let Ok(same) = extreme_exit[side].as_ref() else { return 0 };
            let existing = extreme_exit[1 - side].as_ref().map_or(*same, |other| (*same).max(*other));
            let can_fund = |lots: i64| -> bool {
                let gross = (gross_base + lots) * lot;
                let endpoints = if direction > 0 { (low, high + lots * lot) } else { (low - lots * lot, high) };
                let Some(reserved) = margin_reserve_atoms(gross, position, endpoints.0, endpoints.1) else { return false };
                let signed = if direction > 0 { endpoints.1.max(0) } else { endpoints.0.min(0) };
                let net = signed.abs().max(low.abs()).max(high.abs());
                contract.notional(price, net)
                    .and_then(|notional| crate::risk::maintenance(notional, &contract.maintenance))
                    .and_then(|_| if signed == extremes[side] { Ok(*same) } else { liability(signed) })
                    .and_then(|exit| margin.check_obligations(contract, price, reserved, [exit.max(existing), *held]))
                    .is_ok()
            };
            // Bracket the funded size before bisecting the arithmetic ceiling.
            let mut funded = 0;
            let mut upper = capacity.min(1);
            while upper > funded {
                if !can_fund(upper) {
                    upper -= 1;
                    break;
                }
                funded = upper;
                upper = upper.saturating_mul(2).min(capacity);
            }
            while funded < upper {
                let middle = upper - (upper - funded) / 2;
                if can_fund(middle) {
                    funded = middle;
                } else {
                    upper = middle - 1;
                }
            }
            funded
        };
        // Retain the booked position, all live obligations and the path
        // to flat even when no further opening capacity is certifiable.
        let minimum = (low / lot - funded_in(-1)).min(0);
        let maximum = (high / lot + funded_in(1)).max(0);
        Ok(minimum..=maximum)
    }

    /// The safety exit liability of the signed inventory `position`
    /// (quantity atoms; final closeout §4): what reducing it now costs
    /// beyond its value at `reference` (price atoms, the Mark the check
    /// values the inventory at), in money atoms. Its slippage is the adverse
    /// part of sweeping |position| through the authoritative covered book
    /// on the reducing side, the maximum own displayed quantity excluded
    /// (`Book::sweep_prefix`); its fee the reduce-only taker fee reserve at
    /// `fee_price`. It is a liability on the observed depth, not an
    /// expectation: the expected exit cost under the conditional disposal
    /// depth law, command latency and price evolution is valued once, in V
    /// (the disposal terminal G); the authorized stress price move is
    /// charged by the stress check, and the slippage is measured against
    /// the book the move would carry with it. Err (Unknown) when the book
    /// is not valid or its covered depth does not absorb the quantity: the
    /// liability is then not certifiable and whatever new risk depends on
    /// it is refused. Cancels and reductions never read it.
    pub(crate) fn exit_liability(&self, position: i64, reference: i64, fee_price: i64, now_ns: u64) -> Result<ExitLiability> {
        let depth = ExitDepth::default();
        depth.liability(self, position, reference, fee_price, now_ns)
    }

    /// Construct the inventory boundary directly from authoritative facts.
    /// A settled, unfunded flat lattice has exactly zero future trading wealth,
    /// quadratic variation and Funding under its only admissible policy.
    #[allow(clippy::too_many_arguments)]
    pub fn local_continuation_from_facts(
        &self, model: &Model, now_ns: u64, through: &crate::control::model::Watermark,
        inputs: crate::control::snapshot::ContinuationInputs,
        started: std::time::Instant,
        check_solver_resources: fn(usize) -> Result<()>,
        release_solver_scratch: fn(u64),

    ) -> Result<(crate::control::snapshot::LocalContinuation, Option<ReleaseMetrics>)> {
        use crate::control::{
            inventory::{InventoryBoundary, InventoryFunding, SolverWork, reserve_solver_items},
            snapshot::{ContinuationApproximation, LocalContinuation},
        };
        self.check_model_contract(model)?;
        through.validate()?;
        if now_ns != self.clock_ns || !model.evidence_covered_by(through) {
            return Err("Unknown: continuation must start at the committed account and model evidence cut".into());
        }
        let (lattice, maximum_gross_lots) = self.funded_continuation_domain(now_ns)?;
        let settled_flat = lattice == (0..=0) && self.confirmed_flat_disposal(now_ns);
        let end = if settled_flat {
            // No position, commands or transitions. Recheck the exact
            // zero domain at use; a statistical review cannot end it.
            u64::MAX
        } else {
            let end = inputs.funding.as_ref().map_err(Clone::clone)?.operating_end_ns;
            if end <= now_ns {
                return Err("Unknown: Funding valuation horizon has elapsed".into());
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
            let mark = inputs.official_mark.map_err(|reason| {
                format!("Unknown: inventory {}..={} lacks {reason}", lattice.start(), lattice.end())
            })?;
            let funding_scope = inputs.funding?;
            let solver = inputs.solver;
            solver.validate()?;
            let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(now_ns)?;
            // Structural end only: the next official settlement window. The
            // clock proof's freshness does not end the valuation: the proof
            // is renewed, and each use maps the settlement again with the
            // current proof and requires its window inside the priced one
            // (`check_inventory_funding_at`), refusing only when it is not.
            // Forecast age is rechecked at use.
            let valid_until_ns = valid_until_ns.min(earliest_ns);
            let model_sha = model.sha256()?;
            let cut_sha = self.working_transition_cut()?;
            let authorization_sha = self.authorization_identity()?.to_owned();
            if !through.covers(&mark.through) {
                return Err("Unknown: continuation inputs exceed the committed evidence watermark".into());
            }
            if funding_scope.disposal_cutoff_ns < end {
                return Err("Unknown: horizon Funding evidence ends its disposal before the valuation end".into());
            }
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
            // Time-homogeneous release (A0, rolling remaining time): no
            // Funding settlement in (now, T_g], so rows, rewards and the
            // terminal do not depend on absolute time. Its values then
            // depend only on the remaining economic time, and every later
            // cut reads it at this cut's table time, with the same
            // look-ahead T − now, while the window it reads still ends
            // before the next settlement can start: until
            // earliest(next) − (T_g − now). The account, orders, Mark,
            // fees and proofs are the later cut's own, rechecked at each
            // use. Inside a calendar boundary the release stays absolute.
            let window_ns = funding_scope.disposal_cutoff_ns.saturating_sub(now_ns);
            let rolling_until_ns = (funding_scope.settlements.is_empty() && funding_scope.disposal.is_empty())
                .then(|| funding_scope.first_excluded_earliest_ns.saturating_sub(window_ns))
                .filter(|&until| until > now_ns);
            let valid_until_ns = match rolling_until_ns {
                Some(until) => until,
                None => valid_until_ns.min(funding_scope.valid_until_ns)
                    .min(funding_scope.settlements.last().map_or(end, |next| next.earliest_ns)),
            };
            if valid_until_ns <= now_ns {
                return Err("Unknown: continuation order or Funding evidence has expired".into());
            }
            // The compute deadline is where this cut's release could no
            // longer serve, less its measured delivery: for an absolute
            // release its applicability end, for a rolling one the end of
            // its calendar window. It is never T: a short economic horizon
            // is not a solve deadline, and a longer solve does not lengthen
            // the look-ahead. Memory admission and the work budget bound
            // the solve's resources independently.
            let solve_until_ns = valid_until_ns.saturating_sub(inputs.publication_reserve_ns);
            let mut work = crate::control::inventory::ResourceLimitedWork::new(solver.maximum_solver_work, check_solver_resources, started, crate::control::inventory::ResourceLimitedWork::budget(now_ns, solve_until_ns))?
                .with_scratch_release(release_solver_scratch);
            if let Some(headroom) = inputs.memory_headroom {
                work = work.with_headroom(headroom);
            }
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
                    .filter(|next| next.settlement_ms == forecast.next_funding_ms
                        && next.earliest_ns > now_ns && next.earliest_ns <= earliest_ns && next.latest_ns >= latest_ns)
                    .ok_or("Unknown: horizon Funding evidence lacks the next official settlement")?;
                let forecast_rate = forecast.rate_interval()?;
                if next.rate.lower > forecast_rate.lower || next.rate.upper < forecast_rate.upper {
                    return Err("Unknown: horizon Funding rate does not enclose the current forecast".into());
                }
                // SettlementCash is a per-lot function with sparse overrides.
                // The signed schedule already owns it. Charge its actual
                // entries for validation, never the Cartesian inventory grid.
                let count = funding_scope.settlements.len();
                work.charge(count)?;
                reserve_solver_items::<InventoryFunding>(&mut work, count)?;
                let mut previous = None;
                let mut funding = Vec::with_capacity(count);
                for settlement in &funding_scope.settlements {
                    work.charge(settlement.cash.conditional_per_long_lot.len())?;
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
                    let remaining = end.saturating_sub(settlement.latest_ns) as f64 / 1e9;
                    let earliest_remaining = end.saturating_sub(settlement.earliest_ns) as f64 / 1e9;
                    funding.push(InventoryFunding {
                        settlement_ms: settlement.settlement_ms,
                        earliest_ns: settlement.earliest_ns,
                        earliest_remaining_seconds: earliest_remaining,
                        settlement_ns: settlement.latest_ns,
                        remaining_seconds: remaining,
                        cash: Arc::clone(&settlement.cash),
                    });
                }
                funding
            };
            // The commands the release's disposal may still need: through
            // its cutoff T_g, where the release stops valuing.
            let request_horizon_ms = funding_scope.disposal_cutoff_ns.checked_sub(now_ns)
                .ok_or("Unknown: disposal request horizon has elapsed")?.div_ceil(1_000_000);
            let maximum_command_attempts = self.config.requests.maximum_command_attempts(
                request_horizon_ms,
                clock.accounting_time_policy.ok_or("Unknown: request bound lacks its accounting-time policy")?,
            )?;
            let boundary = InventoryBoundary {
                inventory_lattice: lattice.clone(), funding,
                maximum_solver_work: solver.maximum_solver_work,
                maximum_command_attempts,
            };
            // An expiring release has no authority to switch the exit tier.
            let rolling = rolling_until_ns.is_some();
            let (released, fee_schedule_until_ns, solve) = self.release_from_facts(
                model, now_ns, end,
                // A rolling release's switch horizon H is economic, inside
                // (now, T]; only an absolute one is cut at its validity.
                if rolling { end } else { valid_until_ns },
                rolling, &mut work,
            )?;
            // Do not read the publication beyond the fee schedule.
            let valid_until_ns = fee_schedule_until_ns.map_or(valid_until_ns, |until| {
                valid_until_ns.min(if rolling { until.saturating_sub(window_ns) } else { until })
            });
            if valid_until_ns <= now_ns {
                return Err("Unknown: the official fee schedule ends at the continuation's cut".into());
            }
            let valid_until_ns = if rolling { valid_until_ns } else { valid_until_ns.min(released.bridge_ns) };
            if valid_until_ns <= now_ns {
                return Err("Unknown: the release's selected horizon ends at the continuation's cut".into());
            }
            // Publication bookkeeping is independent of execution outcomes.
            let states = released.observations.max(1);
            work.reserve_memory(crate::joint::controller::FINGERPRINT_BUFFER_BYTES)?;
            let solve_bytes_per_state = work.peak_bytes() as f64 / states as f64;
            let evidence_sha256 = crate::joint::controller::fingerprint(&(
                "continuation-facts-v9", through, &cut_sha, &mark,
                &funding_scope, &boundary, now_ns, valid_until_ns,
            ))?;
            let continuation = LocalContinuation {
                evidence_sha256, market_parameters_sha256: model.market.parameters_sha256.clone(),
                operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
                maximum_remaining_seconds: remaining, maximum_gross_lots, maximum_order_portfolio_lots: maximum_gross_lots,
                approximation: ContinuationApproximation::Released,
                official_mark_risk: Some(mark), inventory_boundary: boundary,
                funding_evidence: Some(funding_scope),
                released: Some(released),
                solve_bytes_per_state: Some(solve_bytes_per_state),
            };
            continuation.validate()?;
            self.check_official_mark_risk_units(&continuation)?;
            self.check_inventory_funding_at(&continuation, now_ns)?;
            return Ok((continuation, Some(solve)));
        }
        // The exact flat policy has no event transitions and no
        // approximation error.
        let boundary = InventoryBoundary {
            inventory_lattice: 0..=0,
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
            official_mark_risk: None, funding_evidence: None, inventory_boundary: boundary,
            released: None, solve_bytes_per_state: None,
        };
        continuation.validate()?;
        self.check_inventory_funding_at(&continuation, now_ns)?;
        Ok((continuation, None))
    }

    fn release_from_facts(
        &self,model:&Model,now_ns:u64,operating_end_ns:u64,valid_until_ns:u64,rolling:bool,
        work:&mut dyn crate::control::inventory::SolverWork,
    )->Result<(crate::control::publication::SurfaceBinding, Option<u64>, ReleaseMetrics)>{
        use crate::control::{publication,reward::FeeCut};
        work.charge(1)?;
        let contract=&self.config.contract;
        let market=self.market.as_deref().filter(|m|m.degraded.is_none()).ok_or("Unknown: market unavailable")?;
        let installed=self.model.as_deref().ok_or("Unknown: missing market basis")?;
        if !model.market.shares_memory_basis(&installed.market){return Err("Unknown: market basis changed".into())}
        let account=self.control_account_cut(now_ns)?;
        let (cut, _)=self.control_inputs_for_model(model,market,now_ns,&account,None)?;
        if cut.economic_wealth.is_none_or(|v|v.lower<=0.) {return Err("Unknown: operating wealth".into())}
        let fees = FeeCut::new(contract, now_ns)?;
        fees.valuation(&model.execution.fee_residual)?;
        let until = fees.until_ns;
        let bridge_ns=valid_until_ns.min(operating_end_ns).min(until.unwrap_or(u64::MAX));
        let observations=self.surface.len();
        let table=publication::SurfaceBinding{rolling,start_ns:now_ns,operating_end_ns,bridge_ns,
            valuation_touch:cut.touch.clone(),parameters:model.market.parameters_sha256.clone(),observations};
        table.validate()?;
        let bytes=std::mem::size_of_val(&table)+table.parameters.len();
        work.reserve_memory(bytes)?;
        Ok((table,until,ReleaseMetrics{observations,parameter_bytes:bytes,matured:self.surface.matured,interrupted:self.surface.dropped}))
    }

    pub fn confirmed_order_margin(&self, amount: i128) -> Option<ConfirmedOrderMargin> {
        if amount <= 0 || self.active_orders().len() > 2 { return None; }
        let mut sides = [None; 2];
        for (&id, managed) in self.active_orders() {
            let order = &managed.order;
            if managed.reduce_only || order.pending != Pending::None || order.terminal { return None; }
            let remaining = order.total.checked_sub(order.filled)?;
            let slot = usize::from(order.side < 0);
            if remaining <= 0 || sides[slot].is_some() { return None; }
            sides[slot] = Some(ReservedGeneration {
                id, generation: managed.generation, price: managed.price, remaining,
            });
        }
        sides.iter().any(Option::is_some).then_some(ConfirmedOrderMargin { amount, sides })
    }

    // Only subtract principal already secured for the very same order.
    // An aggregate cannot be apportioned after one member changes. New
    // siblings, counterquote capacity, fees and exit costs get no credit.
    fn prepaid_order_margin(&self, health: &AccountHealth, obligations: Obligations<'_>) -> Result<i128> {
        let Some(proof) = health.reserved_orders else { return Ok(0) };
        let mut covered = 0i128;
        for (slot, member) in proof.sides.iter().enumerate() {
            let Some(bound) = member else { continue };
            let Some(current) = self.orders.get(&bound.id) else { return Ok(0) };
            let side = if slot == 0 { 1 } else { -1 };
            if current.generation != bound.generation || current.price != bound.price
                // A cancel cannot enlarge or reprice the confirmed order.
                // Until its outcome, both the full obligation and the
                // matching frozen principal remain in the same cut. Never
                // infer a release of funds or bind a new proof mid-cancel.
                || !matches!(current.order.pending, Pending::None | Pending::Cancel)
                || current.order.terminal || current.reduce_only
                || current.order.side != side || current.order.total.checked_sub(current.order.filled) != Some(bound.remaining)
                || !obligations.iter().any(|(id, d)| id == bound.id && d.side == side
                    && d.size == i128::from(bound.remaining) && d.prices == OwnPrices::one(bound.price))
            { return Ok(0); }
            let principal = self.config.contract.opening_order_margin(
                self.ledger.position, side as i8, bound.remaining, bound.price.min(health.mark_price))?;
            covered = covered.checked_add(principal).ok_or("confirmed margin overflow")?;
        }
        Ok(covered.min(proof.amount))
    }

    fn funded_margin_and_price_from(
        &self,
        health: &AccountHealth,
        now: u64,
        obligations: Obligations<'_>,
        mut exposure: Option<&mut FundedExposureBase>,
    ) -> Result<(AccountMargin, i64)> {
        let contract = &self.config.contract;
        let mut margin =
            AccountMargin::at_position(health, self.ledger.position);
        margin.prepaid = self.prepaid_order_margin(health, obligations)?;
        // Preserve error precedence: all margin errors precede exposure failures.
        let mut exposure_result: Result<()> = Ok(());
        let mut sides = [false; 2];
        let mut worst_price = health.mark_price;
        for (id, display) in obligations.iter() {
            let quantity = i64::try_from(display.size).map_err(|_| "obligation quantity overflow")?;
            let reducing = self.orders.get(&id).is_some_and(|order| order.reduce_only);
            let mut fee = 0;
            // Alternatives share quantity, but each loss must use its own fee.
            let mut fees = display.prices.prices.map(|_| 0i128);
            for (open_price, slot) in display.prices.iter().zip(&mut fees) {
                worst_price = worst_price.max(open_price);
                if !reducing {
                    *slot = contract.execution_fee_reserve(open_price, quantity, false, now)?;
                    fee = fee.max(*slot);
                }
            }
            // A reduce-only fill only retires inventory the reachable exit
            // liability already prices with its taker fee (`ExitDepth::
            // liability`, charged once in `check_obligations`); reserving
            // its fee again, at the PRICE_FILTER maximum, charged the same
            // trade twice. Its price still bounds the margin price.
            if !reducing {
                margin.reserve_fee(fee)?;
            }
            if let Some(base) = exposure.as_deref_mut() {
                exposure_result = exposure_result.and_then(|()| {
                    if reducing {
                        return Err("new exposure awaits settlement of reduce-only obligations".into());
                    }
                    base.add_obligation(self, display, quantity, &fees)?;
                    if std::mem::replace(&mut sides[usize::from(display.side > 0)], true) {
                        return Err("more than one executable ordinary order on a side".into());
                    }
                    Ok(())
                });
            }
        }
        exposure_result?;
        Ok((margin, worst_price))
    }

    fn control_account_cut(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let account = self.account_obligations(now_ns)?;
        self.check_account_lattice(&account)?;
        Ok(account)
    }

    // A status inquiry may concern a pure cancellation. It needs the
    // outstanding obligations but does not require a quoting lattice.
    fn account_obligations(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let obligations = self.execution_obligations()?;
        let reachable = self.reachable_inventory_from(Obligations::of(&obligations))?;
        let funded_account = if self.health.is_some() {
            let health = self.marked(self.reconciled(now_ns)?)?;
            let (margin, price) = self.funded_margin_and_price_from(&health, now_ns, Obligations::of(&obligations), None)?;
            Some((health, margin, price))
        } else {
            None
        };
        Ok(ControlAccountCut { depth: ExitDepth::default(), obligations, reachable, funded_account })
    }

    pub fn check_risk(&self, now: u64) -> Result<()> {
        let obligations = self.execution_obligations()?;
        self.model.as_ref().ok_or("Unknown: no installed model for live risk")?;
        self.check_risk_from(now, Obligations::of(&obligations))
    }

    /// Live obligations only. Hypothetical plans supply their own active count.
    fn check_risk_from(&self, now: u64, obligations: Obligations<'_>) -> Result<()> {
        let cut = self.risk_cut(now, ExitDepth::default())?;
        self.check_risk_at(&cut, now, obligations, self.active_orders().len()).map(|_| ())
    }

    /// The candidate-independent part of the risk gate at `now`: the
    /// mandate, the marked account and the funded-exposure base
    /// at the held position. Built once per decision; a candidate adds only
    /// its obligations (`check_risk_at`).
    fn risk_cut(&self, now: u64, depth: ExitDepth) -> Result<RiskCut> {
        self.check_complete_mandate()?;
        self.risk_at_mark(depth, self.marked(self.healthy(now)?)?)
    }

    fn risk_at_mark(&self, depth: ExitDepth, health: AccountHealth) -> Result<RiskCut> {
        let base = self.funded_exposure_base(&depth, &health, self.ledger.position)?;
        Ok(RiskCut { health, base, depth })
    }

    /// One read of common maker evidence for all candidates. This proves
    /// official request limits without reserving or consuming live quota.
    fn plan_risk_cut(&self, now: u64, depth: ExitDepth, marked: Option<AccountHealth>) -> Result<RiskCut> {
        self.authority_rate_gate(now).map_err(|reason| format!("Unknown: {reason}"))?;
        // Both callers consume the account built by control_account_cut at
        // this exact time. Dispatch uses risk_cut and reads fresh evidence.
        self.check_complete_mandate()?;
        self.check_risk_feeds(now)?;
        self.risk_at_mark(depth, marked.ok_or("Unknown: missing reconciled account facts")?)
    }

    /// The risk gate on `obligations` with `active` own orders, from its
    /// cut: prefix exposure, funded margin, and the funded-exposure base
    /// with every obligation added (margin, fee reserve, the authorized
    /// stress loss). Reads obligations in place and shares reducing depth across candidates.
    fn check_risk_at(&self, cut: &RiskCut, now: u64, obligations: Obligations<'_>, active: usize) -> Result<crate::control::select::FundingAudit> {
        let (reachable, gross) = self.check_prefix_exposure(now, obligations, active)?;
        let mut base = cut.base;
        let (funding, price) = self.funded_margin_and_price_from(&cut.health, now, obligations, Some(&mut base))?;
        base.check(self, now, cut, reachable, gross, funding, price)
    }

    /// One immutable state per admission. Attempt creation and socket
    /// admission use different states and must each establish this proof.
    fn check_maker_send(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        let model = self.check_maker_commitment(intent, now_ns)?;
        model.market.prehistory_cut_at(self.model_since_ns, now_ns)?;
        let orders = self.execution_obligations()?;
        let obligations = Obligations::of(&orders);
        self.check_risk_from(now_ns, obligations)?;
        self.check_model_available()?;
        self.authority_rate_gate(now_ns)?;
        self.quote_gate_for_model([&intent.command.action], &self.maker_market(now_ns), model, Some(obligations))
    }

    /// The candidate-independent part of the funded-exposure gate at one
    /// position: its margin, operating equity, the stress band
    /// and the held position's stress loss. Obligations are added one by
    /// one; the result equals evaluating them all in one pass.
    fn funded_exposure_base(&self, depth: &ExitDepth, health: &AccountHealth, position: i64) -> Result<FundedExposureBase> {
        let mark = health.mark_price;
        let held = position.checked_abs().ok_or("position overflow")?;
        let position_notional = self.config.contract.notional(mark, held)?;
        let (own, needed) = self.position_margin(health, position_notional, depth)?;
        if own < needed {
            return Err("position equity below its margin requirement".into());
        }
        let wealth = health.equity;
        if wealth <= 0 {
            return Err("no reconciled operating equity".into());
        }
        if !self.position_confirmed || self.has_unsettled_terminal_reports()
            || self.safety.health.is_none()
            || self.ledger.missing_fees() != 0
        {
            return Err("Unknown: contingent loss requires reconciled inventory, orders and fees".into());
        }
        // The funded domain is priced at the reconciled Mark: no configured
        // price scenario widens it (solvency, margin tiers, exit liability
        // and pending duties carry the account's real risk).
        Ok(FundedExposureBase { wealth, marks: self.risk_marks(health)?, position, held, fill_loss: 0, fill_price_loss: 0 })
    }

    /// The equity that margins the open position and what it must cover:
    /// an isolated position's own equity against maintenance, or (cross
    /// margin) the account equity against the margin requirement, each
    /// plus the safety exit liability of the held position at the Mark
    /// (`State::exit_liability`, slippage on the observed book and the
    /// reduce-only fee). Err (Unknown) while that liability is not
    /// certifiable.
    fn position_margin(&self, h: &AccountHealth, notional: i128, depth: &ExitDepth) -> Result<(i128, i128)> {
        let (equity, margin) = self.position_margin_without_exit(h, notional)?;
        let exit = depth.liability(self, self.ledger.position, self.exit_reference(h, self.ledger.position)?, h.mark_price, h.observed_ns)?.total()?;
        Ok((equity, margin.checked_add(exit).ok_or("margin reserve overflow")?))
    }

    /// `position_margin` before the exit liability.
    fn position_margin_without_exit(&self, h: &AccountHealth, notional: i128) -> Result<(i128, i128)> {
        let contract = &self.config.contract;
        Ok(match h.position_equity {
            Some(own) => (own, crate::risk::maintenance(notional, &contract.maintenance)?),
            None => (h.equity, contract.margin_requirement(notional)?),
        })
    }
    /// A retained model may settle its orders but cannot resume pricing.
    pub fn awaiting_previous_model_retirement(&self) -> bool {
        self.learning_origin.is_some_and(|origin| origin.awaiting_retirement)
            && self.model.is_some()
    }

    pub(crate) fn learns_order(&self, id: u64) -> bool {
        self.learning_origin.is_some_and(|origin| id > origin.ids.order)
    }

    pub(crate) fn learns_command(&self, command: &Command) -> bool {
        self.learning_origin.is_some_and(|origin| command.id > origin.ids.command)
            && self.learns_order(Self::command_order_id(command))
    }

    /// Exclude reconciliation actions targeting orders from a previous run.
    pub fn learning_commands(&self) -> impl Iterator<Item = (&u64, &Intent)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let floor = self.learning_origin.map_or(u64::MAX, |origin| origin.ids.command);
        self.commands.range((Excluded(floor), Unbounded))
            .filter(move |(_, intent)| self.learns_command(&intent.command))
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

    /// Whether the last decision's `plan` still stands at `now`, for the
    /// status page. Once committed its commands are in the Core: each must
    /// be alive (not rejected or abandoned, and not past its expiry while
    /// unsent) and the Core's risk gate must hold on the obligations they
    /// left (`check_risk`). Before that, the plan must lie in the live
    /// decision's legal domain until `expires_ns` under the installed
    /// model (`check_live_plan`, with this cut's account and risk base).
    pub(crate) fn check_decision_plan_now(&self, plan: &Plan, now: u64, expires_ns: u64) -> Result<()> {
        let committed = plan.commands.iter().filter(|command| self.commands.contains_key(&command.id)).count();
        if committed == plan.commands.len() && committed > 0 {
            for command in &plan.commands {
                let intent = &self.commands[&command.id];
                match intent.status {
                    CommandStatus::Rejected | CommandStatus::Abandoned => {
                        return Err("a command of the last decision failed".into());
                    }
                    CommandStatus::Waiting | CommandStatus::Prepared if now >= intent.expires_ns => {
                        return Err("a command of the last decision expired unsent".into());
                    }
                    _ => {}
                }
            }
            return self.check_risk(now);
        }
        if committed > 0 {
            return Err("the last decision's plan is only partly in the Core".into());
        }
        let model = self.model.as_deref().ok_or("no installed model")?;
        let account = self.account_obligations(now)?;
        let risk = self.check_model_available()
            .and_then(|_| self.plan_risk_cut(now, account.depth, account.funded_account.map(|(health, _, _)| health)));
        let mut overlay = Vec::new();
        let mut certain = Vec::new();
        let mut work = usize::MAX;
        self.check_live_plan(plan, now, expires_ns, model, &account.obligations, &risk, &self.maker_market(now), (&mut overlay, &mut certain), &mut work).map(|_| ())
    }
    fn venue_order_limit(&self, now: u64) -> usize {
        self.authority_sources.get("/fapi/v1/exchangeInfo")
            .filter(|proof| proof.receive_ns <= now && proof.valid_until_ns.is_some_and(|end| now < end))
            .and_then(|proof| proof.max_open_orders)
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(0)
    }

    /// Actual distinct order identities, plus one prospective quote per side.
    pub fn protection_order_scope(&self) -> Result<u64> {
        let mut ids: std::collections::BTreeSet<_> = self.active_order_ids().iter().copied().collect();
        ids.extend(self.pending_command_index().by_order.keys().copied());
        ids.extend(self.unsettled_terminal_ids().iter().copied());
        u64::try_from(ids.len()).ok().and_then(|count| count.checked_add(2))
            .ok_or_else(|| "protection order scope overflow".into())
    }

    /// A quote replacement can carry a cancel for the old order and a post
    /// for the replacement. The venue-backed order limit bounds both sets.
    fn pending_command_headroom(&self) -> usize {
        self.venue_order_limit(self.clock_ns).saturating_mul(2)
            .saturating_sub(self.pending_command_index().ids.len())
    }

    fn validate_plan_prefix(&self, plan: &Plan, now: u64, expires: u64) -> Result<usize> {
        if now < self.clock_ns {
            return Err("core monotonic clock regression".into());
        }
        if expires <= now {
            return Err("expired core intent".into());
        }
        // Reject identities known to the Core and duplicates within this plan.
        plan.validate_after(|id| self.commands.contains_key(&id))?;
        let makers = plan.commands.iter().filter(|command| {
            matches!(command.action, Action::Post { .. } | Action::Amend { .. })
        }).count();
        let headroom = if makers > 0 {
            self.pending_command_headroom()
        } else {
            // One cancel per live target and at most one position reduction.
            self.active_order_ids().len().saturating_add(1)
        };
        if plan.commands.len() > headroom {
            return Err("plan exceeds available command capacity".into());
        }
        Ok(makers)
    }

    fn prepare(&mut self, plan: &Plan, now: u64, expires: u64, origin: CommandOrigin, decision_sequence: Option<u64>) -> Result<()> {
        self.validate_plan_prefix(plan, now, expires)?;
        self.clock_ns = now;
        for command in &plan.commands {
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
            if let Some(index) = self.pending_command_index.get_mut() {
                let order_id = Self::command_order_id(command);
                index.note_command(command);
                index.insert(command.id, order_id);
            }
            self.identity_watermarks.note(command);
            self.commands.insert(
                command.id,
                Intent {
                    origin,decision_sequence,
                    protection_reason: if origin == CommandOrigin::Protective { self.protection_reason.clone() } else { None },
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

    /// The installed model binds the current instrument and money contract.
    pub(crate) fn check_model_contract(&self, model: &Model) -> Result<()> {
        let units = self.config.contract.units();
        model.execution.check_depth_units(units.tick, units.lot)?;
        if model.contract_sha256 != self.contract_identity()? {
            return Err("model money-contract identity does not match current contract".into());
        }
        if model.market.instrument != self.config.contract.identity.instrument {
            return Err("model belongs to another instrument".into());
        }
        Ok(())
    }
    /// The one constructor of a Value release (final design §6.2): the
    /// immutable `ControlSnapshot` that publishes `continuation`, solved by
    /// `local_continuation_from_facts` for `model` at this state's committed
    /// cut `evidence_through`, under this state's authorization. Model and Value are one compatible
    /// whole: the snapshot names `model` and is checked against it
    /// (`check_control_binding`) and against this cut's Funding domain
    /// (`check_inventory_funding`) before it is returned; nothing partial
    /// or defaulted is ever returned.
    ///
    /// Renewal is scheduled from measured solve and delivery time.
    pub fn control_snapshot(
        &self, model: &Model, continuation: Arc<crate::control::snapshot::LocalContinuation>,
        evidence_through: crate::control::model::Watermark,
    ) -> Result<ControlSnapshot> {
        // A value release is published at the cut it was solved at
        // (`ControlSnapshot::validate`). The exact settled flat policy has
        // no release and its continuation may be reused from an earlier
        // cut while it still applies: it is published now, inside that
        // continuation's validity, never at the earlier cut (a publication
        // must follow any withdrawal).
        let published_at_ns = if continuation.released.is_some() {
            continuation.valid_from_ns
        } else {
            self.clock_ns.max(continuation.valid_from_ns)
        };
        let valid_until_ns = continuation.valid_until_ns;
        let snapshot = ControlSnapshot {
            sha256_cache: Default::default(),
            schema_version: crate::control::snapshot::SNAPSHOT_SCHEMA_VERSION,
            model_sha256: model.sha256()?,
            market_scope_sha256: ControlSnapshot::market_scope(model)?,
            authorization_sha256: self.authorization_identity()?.to_owned(),
            valuation_cut_sha256: self.working_transition_cut()?,
            published_at_ns,
            valid_until_ns,
            review_at_ns: model.review_at_ns,
            evidence_through,
            continuation,
        };
        self.check_control_binding(model, &snapshot)?;
        self.check_inventory_funding(&snapshot, published_at_ns)?;
        Ok(snapshot)
    }

    /// The control snapshot binds the installed model and the authorization.
    pub(crate) fn check_control_contract(&self, snapshot: &ControlSnapshot) -> Result<()> {
        let model = self.model.as_ref().ok_or("control snapshot without an installed model")?;
        self.check_control_binding(model, snapshot)
    }
    fn check_control_binding(&self, model: &Model, snapshot: &ControlSnapshot) -> Result<()> {
        snapshot.validate()?;
        let continuation = snapshot.continuation.as_ref();
        if let Some(table) = &continuation.released {
            table.validate_model_binding(model)?;
        }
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
        if let Some(funding) = &continuation.funding_evidence
            && funding.disposal_cutoff_ns < funding.operating_end_ns
        {
            return Err("Unknown: the release's disposal ends before its valuation end".into());
        }
        if snapshot.model_sha256.as_str() != model.sha256()?
            || snapshot.market_scope_sha256 != ControlSnapshot::market_scope(model)?
        {
            return Err("control snapshot belongs to another model".into());
        }
        if snapshot.authorization_sha256
            != self.authorization_identity()?
        {
            return Err("control snapshot belongs to another authorization".into());
        }
        if snapshot.review_at_ns != model.review_at_ns {
            return Err("control snapshot carries a different model review watermark".into());
        }
        if !model.evidence_covered_by(&snapshot.evidence_through) {
            return Err("control snapshot does not cover the model evidence cut".into());
        }
        self.config.mandate.operating.as_ref()
            .ok_or("control snapshot without operating authorization")?;
        if continuation.market_parameters_sha256 != model.market.parameters_sha256
            || !continuation.covers_time(continuation.valid_from_ns)
        {
            return Err("control snapshot continuation coverage does not match the operating cut".into());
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

    /// A gap in the history the installed market memory reads: the
    /// aggregate trades that excite it (`Event::PublicTrade`). The depth,
    /// Mark and book-ticker streams carry no history into the memory: each
    /// consumer checks its own stream's current gap-free run
    /// (`has_current_depth_coverage`, `current_official_mark`,
    /// `current_book_ticker`), so a gap there degrades only what reads it
    /// and never retires the model epoch.
    pub fn has_model_input_gap(&self) -> bool {
        self.public_sources.get(crate::input::PublicStream::AggregateTrade.source())
            .is_some_and(crate::input::PublicCursor::identified_gap)
    }

    /// A gap in the depth stream the market covariates read now.
    fn has_depth_gap(&self) -> bool {
        self.public_sources.get(crate::input::PublicStream::DepthDelta.source())
            .is_some_and(crate::input::PublicCursor::identified_gap)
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
            return Err("ModelUnavailable: public trade history gap".into());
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
        let Some(model) = self.model.clone().filter(|_| {
            self.market.is_some() && self.model_unavailable.is_none()
        }) else {
            if self.market_inputs.take().is_some() || self.surface.current_ns() != 0 {
                self.surface.interrupt("model");
            }
            return Ok(());
        };
        self.surface.bind_market(&model.market)?;
        let own = self.own_displayed_index()?;
        let inputs = MarketInputs {
            own_displayed: Arc::clone(&own.totals),
            certain: Arc::clone(&own.certain),
            book: self.book.clone(),
            gap: self.has_model_input_gap() || self.has_depth_gap(),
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
            market.degrade("identified public trade history or depth gap");
        } else {
            market.observe_book(&inputs.model.market, &inputs.book, &inputs.own_displayed, &inputs.certain)?;
        }
        // Never start a window on a cached book after a model change, gap
        // or private event. Its timestamp would precede its own features.
        let fresh = self.market_inputs.as_ref().is_some_and(|last| {
            last.book.epoch != inputs.book.epoch || last.book.sequence != inputs.book.sequence
        });
        let ambiguous = inputs.own_displayed != inputs.certain;
        if market.degraded.is_some() {
            self.surface.interrupt(if inputs.book.invalid.is_some() { "book" }
                else if inputs.gap { "gap" } else { "features" });
        } else if !fresh && self.market_inputs.as_ref().is_some_and(|last|
            last.own_displayed != inputs.own_displayed || last.certain != inputs.certain
        ) {
            // Reusing the cached external ladder would keep a cancelled own
            // quantity subtracted or let a fresh own order serve itself.
            self.surface.private_transition(self.clock_ns);
        } else if fresh && inputs.book.receive_ns > self.surface.current_ns() {
            use crate::control::decide::{external_book, origin_clocks};
            let observation = external_book(
                &inputs.book, inputs.book.receive_ns,
                self.control.as_ref().map(|c| i64::from(c.continuation.maximum_gross_lots)),
                &inputs.own_displayed,
            );
            if let Ok(mut b) = observation {
                // Both external depth bounds must agree on the touch price.
                // Uncertain sizes cannot establish a rank. The guaranteed
                // external ladder bounds any terminal sweep from below in size.
                if ambiguous && !external_book(&inputs.book,inputs.book.receive_ns,None,&inputs.certain)
                    .is_ok_and(|upper| upper.price == b.price)
                {
                    self.surface.interrupt("ambiguous");
                    self.market_inputs = Some(inputs);
                    return Ok(());
                }
                if let Some(fee) = self.config.contract.fee_schedule.as_ref()
                    .filter(|f| f.usable_at(self.clock_ns / 1_000_000)) {
                    b.bind_fee_distance(fee.maker_fee_millibp);
                }
                let origin = (|| {
                    if ambiguous { return None; }
                    let now = self.clock_ns;
                    let market = self.market.as_deref()?;
                    let memory = Self::decayed_memory(&inputs.model, market, now).ok()?;
                    let clocks = origin_clocks(&mut b, &inputs.model, &memory, market.features.as_deref()?,
                        &self.config.contract, self.ledger.position / inputs.book.units.lot,
                        self.execution.orders.values()).ok()?;
                    Some((clocks, memory))
                })();
                let (clocks, memory) = origin.unzip();
                self.surface.observe_clocks(b, clocks, memory.unwrap_or_default(), &inputs.model.market,
                    self.ledger.position / inputs.book.units.lot, |side, tick| {
                    let book = &inputs.book;
                    let coverage = book.coverage.as_ref()?;
                    let price = tick.checked_mul(book.units.tick)?;
                    if price < coverage.bid_floor || price > coverage.ask_ceiling { return None; }
                    let (levels, direction) = if side == 0 { (&book.bids, 1) } else { (&book.asks, -1) };
                    let own = inputs.own_displayed.get(&(direction, price)).copied().unwrap_or(0);
                    if ambiguous && inputs.certain.get(&(direction,price)).copied().unwrap_or(0) != own {
                        return None;
                    }
                    let external = i128::from(levels.get(&price).copied().unwrap_or(0)) - own;
                    let lot = i128::from(book.units.lot);
                    if external < 0 || lot <= 0 || external % lot != 0 { return None; }
                    i64::try_from(external / lot).ok()
                });
                if ambiguous { self.surface.private_transition(self.clock_ns); }
            } else {
                self.surface.interrupt("ladder");
            }
        } else if fresh {
            // A second update at the same timestamp cannot reuse old depth.
            self.surface.interrupt("clock");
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

    /// The cold-start throughput probe (`ExecutionBelief::queue_filter_probe`):
    /// the real book and the real prints received since its last depth
    /// update (the most recent print alone when none), at `allocation`,
    /// bounded by the caller's `states` and `stop`. Reads the state only.
    pub fn queue_filter_probe(&self, allocation: f64, states: u64, stop: &mut dyn FnMut() -> bool) -> Result<(u64, bool)> {
        let units = *self.config.contract.units();
        let print = |trade: &crate::facts::PublicTrade| {
            let lots = trade.normal_quantity.map_or(0, |quantity| quantity / units.lot);
            (trade.receive_ns / 1_000_000, lots, usize::from(trade.side > 0))
        };
        let mut prints: Vec<(u64, i64, usize)> = self.public_trade_bridge.trades.iter().rev()
            .take_while(|(_, trade)| trade.receive_ns > self.book.receive_ns)
            .map(|(_, trade)| print(trade)).collect();
        prints.reverse();
        if prints.is_empty()
            && let Some(trade) = &self.last_public_trade
        {
            prints.push(print(trade));
        }
        crate::control::execution::ExecutionBelief::queue_filter_probe(&self.book, units.lot, &prints, allocation, states, stop)
    }

    fn refresh_execution(&mut self, public_advanced: bool) -> Result<()> {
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
                // New BBO/mark frames can fund another chunk even if
                // the depth clock and active generations did not move.
                && !(public_advanced && self.execution.orders.values().any(|o| o.removal_pending()))
        }) {
            return Ok(());
        }
        // Both new placements see the same immutable BBO and depth clocks.
        // Resolve lazily so an unrelated event never needs a ticker.
        let mut anchors = None;
        let mut facts = Vec::with_capacity(self.active_order_ids().len());
        for (&id, managed) in self.active_orders() {
            let unacknowledged =
                matches!(managed.order.pending, Pending::Place | Pending::UnknownPlace);
            let receipt = self.generation_receipt(id, managed.generation);
            // The maximum of the two limits and totals reserves risk.
            // The old queue keeps its own limit and remaining quantity
            // until the replacement acquires its own venue evidence.
            let amend = self.pending_amend_prices(id, managed)?;
            let remaining_atoms = if amend.is_some() {
                (managed.order.total - managed.order.filled).max(0)
            } else {
                managed.order.remaining_bound()
            };
            let post_anchor = if managed.order.pending == Pending::Place
                && self.pending_commands_for_order(id).any(|(_,intent)|
                    intent.status == CommandStatus::Prepared && matches!(intent.command.action, Action::Post { .. }))
                && !self.execution.orders.contains_key(&OrderKey { id, generation: managed.generation })
            {
                let side = usize::from(managed.order.side < 0);
                let (top, evidence) = match anchors {
                    Some(pair) => pair,
                    None => {
                        let top = self.economic_bbo_at(self.clock_ns)?;
                        let pair = (top, self.depth_evidence_at(self.clock_ns, top));
                        anchors = Some(pair);
                        pair
                    }
                };
                top.filter(|t| managed.price == [t.bid, t.ask][side])
                    .and_then(|_| evidence.post_anchor(side))
            } else { None };
            facts.push(OrderFact {
                post_anchor,
                service_through_ms: self.service_through_ms[usize::from(managed.order.side < 0)],
                order_id: id,
                generation: managed.generation,
                side: managed.order.side as i8,
                price_atoms: amend.map_or(managed.price, |(_, _, previous)| previous),
                remaining_atoms,
                filled_atoms: managed.order.filled,
                resting: !unacknowledged,
                command_pending: managed.order.pending != Pending::None,
                reduce_only: managed.reduce_only,
                effective_ms: receipt.and_then(|r| r.effective_ms.or(r.placed_ms)),
                effect_confirmed: receipt.is_some_and(|r| r.effective_ms.is_some()),
                pending_amend: amend.map(|(generation, price, _)| (generation, price)),
            });
        }
        // The privately calibrated odds of the removal allocation; the
        // uniform base allocation without a released law (final design §6).
        let removal_odds = self.model.as_ref().and_then(|model| model.execution.queue_removal.as_ref())
            .map_or(1.0, |law| law.ahead_odds);
        // The installed model's admission of the FIFO expansions (none
        // before a measured one: queue laws Unknown).
        let budget = self.model.as_ref().and_then(|model| model.queue_filter_budget);
        self.execution
            .condition(facts, &self.book, units.tick, units.lot, removal_odds, budget, public_advanced)?;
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
    fn check_quote_quantity(&self, action: &Action) -> Result<()> {
        let (kind, lots) = match action {
            Action::Post { lots, .. } => ("post", *lots),
            Action::Amend { total_lots, .. } => ("amend", *total_lots),
            _ => return Ok(()),
        };
        let contract = &self.config.contract;
        if lots <= 0 || lots > contract.limits.max_quantity / contract.units().lot {
            return Err(format!(
                "OutOfDomain: {kind} of {lots} lots outside the venue order quantity limit"
            ));
        }
        Ok(())
    }

    /// A candidate's two legs share one book overlay and observation time.
    fn support_gate(&self, model: &Model, market: &MakerMarket, obligations: Option<Obligations<'_>>) -> Result<()> {
        market.freshness.as_ref().map_err(Clone::clone)?;
        // Both bounds of the own part of the book (§4.3): the market is in
        // the support only if it is whichever way the unconfirmed own
        // orders show (with a prepared plan's orders over the index).
        let (overlay, certain) = obligations.map_or((&[][..], &[][..]), |obligations| (obligations.overlay, obligations.certain));
        let (upper, lower) = self.external_touch_bounds(overlay, certain)?;
        self.check_touch_support(model, &upper, lower.as_ref()).map_err(String::from)
    }

    fn check_touch_support(
        &self, model: &Model, upper: &Touch, lower: Option<&Touch>,
    ) -> std::result::Result<(), &'static str> {
        let support = &model.support;
        let ceiling = self.config.contract.limits.quote_spread_ceiling_ticks();
        for touch in std::iter::once(upper).chain(lower) {
            let spread = touch.spread_ticks();
            if spread <= 0 || spread > ceiling {
                return Err("OutOfDomain: spread outside the model support");
            }
            if touch.mark_floor_ticks < support.minimum_mark_ticks || touch.mark_floor_ticks > support.maximum_mark_ticks {
                return Err("OutOfDomain: mark outside the model support");
            }
        }
        Ok(())
    }
    /// Ordinary decisions require snapshot coverage and a gap-free native
    /// depth source. A connected socket alone does not prove either.
    pub fn has_current_depth_coverage(&self) -> bool {
        self.book.invalid.is_none()
            && self.book.coverage.is_some()
            && self.public_sources.get(crate::input::PublicStream::DepthDelta.source())
                .is_some_and(|cursor| !cursor.identified_gap())
    }

    fn matching_sides(&self, ticker: &crate::facts::Ticker) -> [bool; 2] {
        [
            self.book.bids.last_key_value() == Some((&ticker.bid, &ticker.bid_quantity)),
            self.book.asks.first_key_value() == Some((&ticker.ask, &ticker.ask_quantity)),
        ]
    }

    /// Exclusive depth deadline from the connection carrying the book.
    pub fn current_depth_until_ns(&self, now_ns: u64) -> Option<u64> {
        if !self.has_current_depth_coverage() { return None; }
        self.depth_transport_until_ns(now_ns)
    }

    fn depth_transport_until_ns(&self, now_ns: u64) -> Option<u64> {
        if self.book.receive_ns > now_ns { return None; }
        let health = &self.system_health.as_ref()?.book;
        if !health.is_healthy(now_ns) || health.last_receive_ns.is_none_or(|at| at > now_ns) {
            return None;
        }
        health.valid_until_ns
    }

    /// The external touch of the canonical book at the latest official mark,
    /// with every own order that may show removed (the upper bound of
    /// `OwnDisplayedIndex`).
    pub fn external_touch(&self) -> Result<Touch> {
        let own = self.own_displayed_index()?;
        self.project_touch::<OwnDisplay>(&own.totals, &own.orders, &[])
    }

    /// Replace only orders affected by this candidate. The upper projection
    /// includes every executable price. The lower projection allows None
    /// for unconfirmed posts, cancels and price-changing amendments.
    fn project_touch<T: Copy + Into<Option<OwnDisplay>>>(
        &self, totals: &BTreeMap<(i64, i64), i128>,
        orders: &imbl::OrdMap<u64, OwnDisplay>, overlay: &[(u64, T)],
    ) -> Result<Touch> {
        let units = self.config.contract.units();
        let mark = self.official_mark.as_ref().ok_or("official mark evidence missing")?;
        Touch::of_book_with(&self.book, |side, price| {
            let at = |display: OwnDisplay| {
                if display.side == side && display.prices.iter().any(|p| p == price) {
                    display.size
                } else {
                    0
                }
            };
            let mut own = totals.get(&(side, price)).copied().unwrap_or(0);
            for &(id, next) in overlay {
                own -= orders.get(&id).copied().map_or(0, at);
                own += next.into().map_or(0, at);
            }
            own
        }, mark, units.tick, units.lot)
    }

    /// A prepared overlay can separate the bounds even on an empty book
    /// of own orders. Only share the touch for identical displayed totals.
    fn external_touch_bounds(
        &self, overlay: &[(u64, OwnDisplay)], certain: &[(u64, Option<OwnDisplay>)],
    ) -> Result<(Touch, Option<Touch>)> {
        let index = self.own_displayed_index()?;
        let upper = self.project_touch(&index.totals, &index.orders, overlay)?;
        if overlay.is_empty() && certain.is_empty() && index.totals == index.certain {
            return Ok((upper, None));
        }
        let lower = self.project_touch(&index.certain, &index.certain_orders, certain)?;
        Ok((upper, Some(lower)))
    }

    fn cut_features(
        &self, model: &Model, market: &MarketState,
        economic_bbo: Option<&crate::facts::Ticker>, scope: DepthEvidence,
    ) -> Result<Option<Vec<f64>>> {
        // Each feature runs on its own observation clock. A multi-level
        // imbalance stays at its measured L2 cut. It cannot supply any
        // current rank, executable size or exit coverage.
        let features = if scope.book_matches() {
            market.features.clone()
        } else {
            let own = self.own_displayed_index()?;
            model.market.features.iter().enumerate().map(|(i, feature)| match feature {
                crate::control::model::MarketFeature::Intercept => Some(1.0),
                crate::control::model::MarketFeature::DepthImbalance { levels: 1 } => {
                    let ticker = economic_bbo?;
                    let external = |side, price, quantity: i64| {
                        let key = (side, price);
                        let upper = own.totals.get(&key).copied().unwrap_or(0);
                        let lower = own.certain.get(&key).copied().unwrap_or(0);
                        let lots = i128::from(quantity) - upper;
                        (upper == lower && lots > 0).then_some(lots)
                    };
                    let bid = external(1, ticker.bid, ticker.bid_quantity)?;
                    let ask = external(-1, ticker.ask, ticker.ask_quantity)?;
                    Some((bid - ask) as f64 / (bid + ask) as f64)
                }
                crate::control::model::MarketFeature::DepthImbalance { levels }
                    if *levels > 1 && scope.usable() => market.features.as_ref()?.get(i).copied(),
                _ => None,
            }).collect::<Option<Vec<_>>>()
        };
        Ok(features)
    }

    /// Everything the controller reads at `now_ns`, from committed facts.
    pub fn control_inputs(&self, now_ns: u64) -> Result<ControlInputs<'_>> {
        let model = self.model.as_deref().ok_or("no installed model")?;
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = self.control_account_cut(now_ns)?;
        self.control_inputs_for_model(model, market, now_ns, &account, None).map(|(inputs, _)| inputs)
    }

    fn control_inputs_for_model(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        account: &ControlAccountCut,
        checked_memory: Option<Vec<Vec<f64>>>,
    ) -> Result<(ControlInputs<'_>, u64)> {
        if let Some(reason) = market.degraded.as_ref().or(self.model_unavailable.as_ref()) {
            return Err(format!("Unknown: market coordinates unavailable: {reason}"));
        }
        if now_ns < self.clock_ns {
            return Err("decision clock regression".into());
        }
        let contract = &self.config.contract;
        let units = contract.units();
        units.validate()?;
        let depth_until = self.current_depth_until_ns(now_ns)
            .ok_or("Unknown: canonical depth outside current coverage or transport freshness")?;
        let (mark, mark_until) = self.live_mark(now_ns)
            .ok_or("Unknown: canonical Mark outside source or receive freshness")?;
        let (touch, lower) = self.external_touch_bounds(&[], &[])?;
        self.check_touch_support(model, &touch, lower.as_ref())
            .map_err(|_| "market outside the model support")?;
        // A background cut and the Trader may have different excitations
        // at the same nanosecond. Read only this cut's immutable memory.
        let memory_h = match checked_memory {
            Some(h) => h,
            None => Self::decayed_memory(model, market, now_ns)?,
        };
        let inventory_lots = self.ledger.position / units.lot;
        let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
        let money_per_lot_tick = contract.notional(units.tick, units.lot)? as f64 / money_scale;
        contract
            .fee_schedule
            .as_ref()
            .filter(|schedule| schedule.usable_at(now_ns / 1_000_000))
            .ok_or("Unknown: no eligible official fee schedule")?;
        // Capacity before checking each candidate's price and minimum notional.
        let (low, high) = account.reachable;
        let lattice = self.funded_inventory_lattice(now_ns, account)?;
        // funded_inventory_lattice proved mandate completeness, positive
        // lot size and alignment. Keep the path back to flat on either side.
        if low > high || lattice.is_empty() {
            return Err("invalid authorized quote-domain inputs".into());
        }
        let venue_max = contract.limits.max_quantity / units.lot;
        let legal = |side: i8, room: i64| -> Result<Option<i64>> {
            if !self.config.mandate.allows_side(i64::from(side)) { return Ok(None); }
            self.margin_headroom_lots(account, side, room.min(venue_max).max(0))
        };
        let bid_lots = legal(1, lattice.end().saturating_sub(high / units.lot))?;
        let ask_lots = legal(-1, (low / units.lot).saturating_sub(*lattice.start()))?;
        let (_, funding_clock, (earliest_funding_ns, _)) =
            self.current_inventory_funding(now_ns)?;
        let funding_review_limit_ns = earliest_funding_ns.min(funding_clock.valid_until_ns.unwrap_or(now_ns));
        let next_command_id = self.next_command_id()?;
        let next_order_id = self.next_order_id()?;
        let economic_bbo = self.economic_bbo_at(now_ns)?;
        let scope = self.depth_evidence_at(now_ns, economic_bbo);
        let features = self.cut_features(model, market, economic_bbo, scope)?;
        let economic_wealth = account.funded_account.as_ref().map(|_| {
            self.economic_equity_at_account(economic_bbo)
                .and_then(crate::control::reward::positive_wealth)
        }).transpose()?;
        Ok((ControlInputs {
            display_bound: self.own_displayed_bounds()?,
            display_certain: self.own_displayed_certain()?,
            display_ambiguous: lower.is_some(),
            ladder_lots: self.control.as_ref().map(|c| i64::from(c.continuation.maximum_gross_lots)),
            previous_quotes: self.quote_seed,
            protective: self.exit_tier() == ExitTier::Reduce,
            protection_ns: self.delivery.protection_ns,
            pair_handoff: self.delivery.predict(self.control.as_ref()
                .map_or(funding_review_limit_ns, |ctl| Self::economic_review_deadline(ctl,funding_review_limit_ns))
                .saturating_sub(now_ns)),
            volume_rate: self.config.volume_progress.as_ref().and_then(|v| v.required_rate(self, now_ns)),
            now_ns,
            economic_wealth,
            isolated_basis: account.funded_account.as_ref()
                .and_then(|(health, _, _)| health.isolated_account)
                .map(|cut| cut.margin_basis(contract, self.ledger.position)).transpose()?,
            official_mark: mark,
            inventory_lots,
            touch,
            economic_bbo,
            depth: scope,
            book: &self.book,
            contract,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            memory_h,
            features,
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
                    waiting: intent.status == CommandStatus::Waiting,
                    post,
                    amend,
                }))
            }).collect::<std::result::Result<Vec<_>, _>>()?,
            // Protective reductions the Core holds unresolved (#PendingReduce):
            // unanswered Reduce commands and reduce-only orders still working.
            reductions: {
                let mut ids: std::collections::BTreeSet<u64> = self.pending_commands()
                    .filter(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
                    .map(|(id, _)| id).collect();
                let unresolved = ids.clone();
                ids.extend(self.active_orders().filter(|(_, managed)| managed.reduce_only).map(|(id, _)| *id));
                ids.into_iter().map(|command_id| {
                    let intent = self.commands.get(&command_id)
                        .ok_or("a working reduce-only order has no Core Reduce command")?;
                    let Action::Reduce { side, lots, limit } = intent.command.action else {
                        return Err("a reduce-only order's command is not a Reduce");
                    };
                    // Whole lots or an error, never a truncation.
                    let whole = |atoms: i64| if atoms % units.lot == 0 {
                        Ok(atoms / units.lot)
                    } else {
                        Err("a reduction's filled quantity is not whole lots")
                    };
                    let booked = self.orders.get(&command_id).map_or(0, |managed| managed.order.filled);
                    let unbooked = self.unsettled_terminal_ids().contains(&command_id)
                        .then(|| self.terminal_reports.get(&command_id)).flatten()
                        .map(|report| whole(report.filled.checked_sub(booked)
                            .filter(|&qty| qty >= 0).ok_or("terminal reduction below booked fills")?)).transpose()?;
                    Ok(crate::control::select::PendingReduce {
                        command_id, side, lots, limit_ticks: limit,
                        attempted_ns: intent.attempted_ns, sent_ns: intent.sent_ns,
                        booked_filled_lots: whole(booked)?, unbooked_filled_lots: unbooked,
                        resolved: !unresolved.contains(&command_id),
                    })
                }).collect::<std::result::Result<Vec<_>, _>>()?
            },
            reachable_inventory_lots: [low / units.lot, high / units.lot],
            unallocated: self.unallocated_inventory_lots().map_err(|reason| reason.to_string()),
            bid_lots,
            ask_lots,
            amend_allowed: contract.capabilities.amend_loses_priority,
            cancel_allowed: contract.capabilities.cancel,
            money_per_lot_tick,
            request_headroom: self.pending_command_headroom().min(u32::MAX as usize) as u32,
            request_windows: {
                // The cost of one economic Post, Cancel and Amend in a
                // dimension (an economic cancel is a ws-fapi one); a
                // dimension none of them spends needs no baseline (it
                // constrains no economic command).
                let costs = |dimension: &str| ["place", "ws_cancel", "amend"].map(|kind| self.requests.command_costs.get(kind)
                    .and_then(|costs| costs.get(dimension)).copied().unwrap_or(0));
                self.requests.budget.window_states(|dimension| costs(dimension) != [0; 3])
                    .map(|states| states.into_iter().map(|state| {
                        crate::control::select::RequestWindow { costs: costs(&state.dimension), state }
                    }).collect()).map_err(|reason| reason.to_string())
            },
            earliest_funding_ns,
            funding_review_limit_ns,
            next_order_id,
            next_command_id,
        }, depth_until.min(mark_until)))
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
        let mut working = [None; 2];
        for (_, managed) in self.active_orders() {
            let order = &managed.order;
            if order.pending != Pending::None { return Ok(None); }
            if managed.reduce_only { continue; }
            let side = usize::from(order.side < 0);
            if working[side].is_some() { return Ok(None); }
            working[side] = Some((order.side as i8, order.total - order.filled, managed.price));
        }
        crate::control::reward::economic_margin_atoms(
            contract, position, price, working.into_iter().flatten().map(Ok),
        ).map(Some)
    }
    /// Whether the command spends the authorization's request rate: an
    /// economic Post, Amend or Cancel. A protective Reduce is sent under the
    /// independent protection authority and is not a priced request.
    pub fn is_economic_command(&self, command_id: u64) -> Result<bool> {
        let intent = self.commands.get(&command_id).ok_or("unknown command")?;
        Ok(!matches!(intent.command.action, Action::Reduce { .. }))
    }
    /// The fill forecasts of `decision`'s chosen plan (Keep when none was
    /// chosen), formed at this state, the cut the decision read, off the
    /// decision path (final design §6.3, §12): the labels' frozen
    /// forecasts. The decision's model and publication must be this
    /// state's; the work is the publication's solver bound and half the
    /// decision's review span (`ResourceLimitedWork::budget`). A failure
    /// leaves their forecasts missing and never reaches the decision.
    pub fn decision_fill_forecasts(
        &self,
        decision: &crate::control::select::Decision,
        check_solver_resources: fn(usize) -> Result<()>,
        release_solver_scratch: fn(u64),
    ) -> Result<crate::control::select::FillForecastOutcome> {
        let started = std::time::Instant::now();
        let CompatibleRelease { model, control, account, memory_h, .. } = self.compatible_release(decision.now_ns)?;
        if control.model_sha256 != decision.model_sha256 {
            return Err("the decision's model is not this cut's".into());
        }
        if control.sha256()? != decision.basis_sha256 {
            return Err("the decision's publication is not this cut's".into());
        }
        let market = self.market.as_deref().ok_or("no market state")?;
        let (inputs, _) = self.control_inputs_for_model(model, market, decision.now_ns, &account, memory_h)?;
        use crate::control::inventory::{ResourceLimitedWork, ResourceRefusal, SolverWork};
        use crate::control::select::{FillForecastOutcome, ForecastRefusal, fill_exposures_of_decision};
        // The exposure is known before any moment solve. Never recreate
        // inputs or infer a different release after a solver refusal.
        let fees = crate::control::reward::FeeCut::new(&self.config.contract, decision.now_ns)?;
        let mut outcome = FillForecastOutcome {
            orders: fill_exposures_of_decision(&inputs, decision)?,
            maker_fee: fees.maker,
            joint: None,
            corrected_error: None,
            base_error: None,
            queue_states: 0,
        };
        if outcome.orders.is_empty() { return Ok(outcome); }
        let mut work = ResourceLimitedWork::new(
            control.continuation.inventory_boundary.maximum_solver_work,
            check_solver_resources, started,
            ResourceLimitedWork::budget(decision.now_ns, decision.review_ns),
        )?.with_scratch_release(release_solver_scratch);
        let before = work.refusals();
        if let Err(error) = crate::control::decide::forecasts(
            &self.surface, &inputs, model, fees.until_ns, &mut outcome, &mut work,
        ) {
            let cause = match work.refusals().since(before) {
                Some(ResourceRefusal::Work) => ForecastRefusal::Work,
                Some(ResourceRefusal::Memory) => ForecastRefusal::Memory,
                None => ForecastRefusal::Law,
            };
            outcome.corrected_error = Some((cause, error));
        }
        Ok(outcome)
    }

    /// Resolve the current published action at this cut. Without a current
    /// economic control nothing is quoted.
    ///
    /// `core_cut` is the Core WAL record after which this state was formed
    /// (`Engine::shared_cut`): the decision's Core epoch.
    pub fn decide(
        &self, now_ns: u64, core_cut: crate::control::model::Watermark,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<DecisionRecord> {
        let started = std::time::Instant::now();
        // The one compatible Model+Value release, read once (§6.2).
        let release = self.compatible_release(now_ns)?;
        let model = release.model;
        self.check_model_contract(model)?;
        self.check_model_available()?;
        if !self.model_cuts_verified {
            return Err("Unknown: installed model requires WAL cut verification".into());
        }
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = release.account;
        let execution_signature = self.execution_signature()?;
        let pending_command_headroom = self.pending_command_headroom();
        let economic_observation = self.economic_observation_with_headroom(pending_command_headroom)?;
        if !self.control_cuts_verified {
            return Err("Unknown: installed control requires WAL cut verification".into());
        }
        let (inputs, market_until) = self.control_inputs_for_model(model, market, now_ns, &account, release.memory_h)?;
        // Unreadable request windows make the decision Unknown before any
        // search is paid for.
        let window_reset_ns = Self::next_window_reset_ns(&inputs, now_ns)?;
        let epochs = crate::control::snapshot::EpochTrace::of(
            core_cut.clone(), release.model_install.clone(), release.control.model_sha256.clone(), release.control,
        )?;
        let decision = {
            let control = release.control;
            let deadline = Self::economic_review_deadline(control, inputs.funding_review_limit_ns);
            // The decision holds while its cut applies: until the market
            // facts it read lapse or a calendar node (`deadline`); a new
            // relevant event supersedes it earlier. Certificate, send limit,
            // labels and compute budget all use this.
            let review_ns = market_until.min(deadline);
            // The legal domain's candidate-independent parts, once per
            // decision (`check_live_plan`).
            let risk = self.plan_risk_cut(now_ns, account.depth, account.funded_account.map(|(health, _, _)| health));
            // The input builder already proved both freshness deadlines.
            // Overlay-dependent support and individual prices remain local.
            let maker = MakerMarket {
                freshness: Ok(()),
                touch: inputs.economic_bbo.map(|t| ([t.bid, t.ask], inputs.depth))
                    .ok_or_else(|| "Unknown: missing current Maker BBO".into()),
                band: inputs.contract.price_band.as_ref().map(|b| b.quote_bounds(inputs.official_mark)),
            };
            let overlay = std::cell::RefCell::new((
                Vec::new(), Vec::new(),
            ));
            crate::control::select::optimize_live_quotes(
                &inputs, model, control, &self.surface, &epochs, review_ns, started, check_solver_resources,
                |plan, review_ns, work| {
                    let mut buffers = overlay.borrow_mut();
                    let (overlay, certain) = &mut *buffers;
                    self.check_live_plan(
                        plan, now_ns, review_ns, model, &account.obligations, &risk, &maker, (overlay, certain), work,
                    )
                },
            )?
        };
        let review_ns = decision.review_ns;
        let mut plan = Plan::default();
        let mut certificate = None;
        if let Choice::Candidate(index) = decision.choice {
            let chosen = &decision.evaluated[index];
            plan = chosen.candidate.plan.clone();
            certificate = Some(DecisionCertificate {
                model_sha256: decision.model_sha256.clone(),
                basis_sha256: decision.basis_sha256.clone(),
                decision_sha256: crate::joint::controller::fingerprint(&decision)?,
                checked_ns: now_ns,
                expires_ns: review_ns,
                risk_increasing: chosen.candidate.risk_increasing,
                core_cut: core_cut.clone(),
            });
        }
        let working_transition_cut = (!plan.commands.is_empty())
            .then(|| self.working_transition_cut_from(&execution_signature, &economic_observation))
            .transpose()?;
        let reevaluate_ns = window_reset_ns.map_or(review_ns, |reset| reset.min(review_ns));
        Ok(DecisionRecord {
            reevaluate_ns,
            sequence: self.sequence,
            epochs,
            decision,
            plan,
            certificate,
            review_ns,
            execution_signature,
            economic_observation,
            working_transition_cut,
            service_identity_sequence: self.service_identity.as_ref().map(|identity| identity.sequence),
        })
    }
    fn current_exchange_clock(&self, now_ns: u64) -> Option<&crate::input::AuthorityObservation> {
        let endpoint = "/fapi/v1/time";
        self.authority_sources.get(endpoint).filter(|proof| {
            !self.authority_faults.contains_key(endpoint)
                && proof.receive_ns <= now_ns
                && proof.valid_until_ns.is_some_and(|until| now_ns < until)
        })
    }

    /// The current Official Mark's validity (closeout contract §3.3: per
    /// source, no shared market age): the gap-free stream's latest Mark,
    /// current until its earliest plausible exchange event time plus the
    /// stream's continuity bound (`facts::MARK_CONTINUITY_NS`, from the
    /// official publication period), and within the exchange clock proof.
    pub fn current_mark_until_ns(&self, now_ns: u64) -> Option<u64> {
        self.live_mark(now_ns).map(|(_, until)| until)
    }

    fn live_mark(&self, now_ns: u64) -> Option<(&crate::facts::OfficialMark, u64)> {
        let (mark, source) = self.mark_source()?;
        let until = Self::mark_deadline(mark, source, self.current_exchange_clock(now_ns)?, now_ns)?;
        Some((mark, until))
    }

    fn mark_deadline(
        mark: &crate::facts::OfficialMark, source: &crate::input::PublicCursor,
        clock: &crate::input::AuthorityObservation, now_ns: u64,
    ) -> Option<u64> {
        let (earliest_event, _) = clock.exchange_clock_bounds_ns(source.last.as_ref()?.event_ms?)?;
        if earliest_event > mark.receive_ns || mark.receive_ns > now_ns {
            return None;
        }
        let end = earliest_event.saturating_add(crate::facts::MARK_CONTINUITY_NS)
            .min(clock.valid_until_ns?);
        (now_ns < end).then_some(end)
    }

    /// Earliest expiry of depth transport and the native Mark used at this cut.
    /// Funding shares the Mark update and has separate calendar/clock bounds.
    pub fn market_applicable_until_ns(&self, now_ns: u64) -> u64 {
        let depth = self.current_depth_until_ns(now_ns).unwrap_or(now_ns);
        let mark = self.current_mark_until_ns(now_ns).unwrap_or(now_ns);
        depth.min(mark)
    }

    /// The next reset of a request window in use (`WindowState::to_reset_ms`,
    /// an upper bound on the true reset). A reset only adds request
    /// capacity: it never invalidates a decision, but it may make a plan
    /// legal that was not, so a new decision is due then.
    /// Request windows the cut cannot read leave the next legal change of
    /// the command set unknown: the decision is Unknown, not one that
    /// ignores the windows.
    fn next_window_reset_ns(inputs: &crate::control::select::ControlInputs<'_>, now_ns: u64) -> Result<Option<u64>> {
        let windows = inputs.request_windows.as_ref()
            .map_err(|reason| format!("Unknown: request windows unavailable at the decision cut: {reason}"))?;
        Ok(windows.iter()
            .filter(|window| window.state.to_reset_ms > 0
                && (window.state.remaining < window.state.capacity || window.state.in_flight > 0))
            .map(|window| now_ns.saturating_add(window.state.to_reset_ms.saturating_mul(1_000_000)))
            .min())
    }

    fn economic_review_deadline(control: &ControlSnapshot, funding_limit_ns: u64) -> u64 {
        control.valid_until_ns.min(funding_limit_ns.saturating_sub(1))
    }

    /// Ordinary quoting is ready when the installed model is current, so its
    /// structural market, FIFO, command and exit laws apply, and a current
    /// economic control with a nonflat gross domain is installed for it.
    pub fn economic_control_ready(&self, now_ns: u64) -> bool {
        self.applicable_installed_control(now_ns)
            .is_ok_and(|control| control.continuation.maximum_gross_lots > 0)
    }

    /// The one immutable Model+Value release a decision reads (final design
    /// §6.2): the installed model, its epoch, and the current control
    /// snapshot published for that model. Both are shared immutable values
    /// of this immutable state, so the hot path reads one compatible pair;
    /// a snapshot of another model is never paired with this one.
    ///
    /// The release must also have been solved under the Core's current
    /// authorization: the trace's authorization is then the Core's, not
    /// only the one the release was solved under.
    fn compatible_release(&self, now_ns: u64) -> Result<CompatibleRelease<'_>> {
        let model = self.model.as_ref().ok_or("no installed model")?;
        let model_install = self.model_install.as_ref()
            .ok_or("Unknown: the installed model has no bound installation record")?;
        let (control, account, memory_h) = self.publication_with_account(now_ns)?;
        if control.model_sha256.as_str() != model.sha256()? {
            return Err("Unknown: the published value release belongs to another model".into());
        }
        if control.authorization_sha256 != self.authorization_identity()? {
            return Err("Unknown: the published value release was solved under another authorization".into());
        }
        Ok(CompatibleRelease { model, model_install, control, account, memory_h })
    }

    fn current_publication(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.publication_with_account(now_ns).map(|(control, _, _)| control)
    }

    fn publication_with_account(&self, now_ns: u64) -> Result<(&ControlSnapshot, ControlAccountCut, Option<Vec<Vec<f64>>>)> {
        let control = self.control.as_deref().ok_or("Unknown: no published continuation")?;
        if !control.covers(now_ns) {
            return Err("Unknown: local operating publication expired or not yet active".into());
        }
        let model = self.model.as_ref().ok_or("Funding validation lacks an installed model")?;
        let (account, memory_h) = self.applicable_account(model, control, now_ns)?;
        Ok((control, account, memory_h))
    }

    fn decayed_memory(model: &Model, market: &MarketState, now_ns: u64) -> Result<Vec<Vec<f64>>> {
        let mut memory = market.memory.clone();
        memory.advance(&model.market.parameters, model.model_time(now_ns)?)?;
        Ok(memory.h)
    }

    /// A pending switch must use the candidate's excitation parameters
    /// on the carried memory. Recheck after any packets since the solve.
    pub fn check_control_memory(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.checked_control_memory(model, control, now_ns).map(|_| ())
    }

    // Owned by one immutable release read. Never carried across a later cut,
    // a pending switch, or a dispatch verification.
    fn checked_control_memory(
        &self, model: &Model, control: &ControlSnapshot, now_ns: u64,
    ) -> Result<Option<Vec<Vec<f64>>>> {
        let Some(table) = &control.continuation.released else { return Ok(None) };
        table.validate_model_binding(model)?;
        let market = self.market.as_deref().filter(|m| m.degraded.is_none())
            .ok_or("Unknown: degraded market")?;
        Self::decayed_memory(model, market, now_ns).map(Some)
    }

    fn continuation_account(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let account = self.control_account_cut(now_ns)?;
        account.funded_account.as_ref().ok_or("Unknown: continuation requires a reconciled private account")?;
        Ok(account)
    }

    /// The applicability domain of a control snapshot at the current cut.
    ///
    /// A snapshot's validity ends only at structural facts: the operating
    /// end, the next Funding window it does not price, the official clock
    /// proof and the model and market law it priced. The facts
    /// it priced are its domain, and each use checks the current facts,
    /// under their own freshness checks, against it:
    /// - Funding: the next official window lies inside the priced window,
    ///   the current forecast rate inside the priced signed rate, and the
    ///   calendar is covered through the terminal reconciliation horizon;
    /// - inventory and account: all current execution obligations fit.
    ///   Additional capacity only affects which candidates can be priced.
    /// - model and market law: checked by the callers' model identity.
    /// An installed release applies while its Funding calendar is current
    /// and the account carries confirmed, lattice-aligned obligations. It
    /// is not retired because the current portfolio or the funded domain
    /// left its lattice: each decision checks its baseline and every
    /// candidate's reachable inventory against the released lattice
    /// (`check_reachable`), so the release stays installed and serves again
    /// as soon as the portfolio is back inside, while a successor for the
    /// wider domain is built.
    fn applicable_account(
        &self, model: &Model, control: &ControlSnapshot, now_ns: u64,
    ) -> Result<(ControlAccountCut, Option<Vec<Vec<f64>>>)> {
        let memory_h = self.checked_control_memory(model, control, now_ns)?;
        self.check_inventory_funding_current(control, now_ns)?;
        let account = self.continuation_account(now_ns)?;
        Ok((account, memory_h))
    }

    pub fn check_control_applicability(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        let (account, _) = self.applicable_account(model, control, now_ns)?;
        self.check_portfolio_at(&control.continuation, &account)
    }

    /// Current obligations have to fit before serving a release. Potential
    /// posts and amendments are checked separately on their joint target.
    pub fn check_continuation_obligations(
        &self, continuation: &crate::control::snapshot::LocalContinuation, now_ns: u64,
    ) -> Result<()> {
        let account = self.continuation_account(now_ns)?;
        self.check_portfolio_at(continuation, &account)
    }

    fn check_portfolio_at(
        &self, continuation: &crate::control::snapshot::LocalContinuation, account: &ControlAccountCut,
    ) -> Result<()> {
        let lot = self.config.contract.units().lot;
        let (low, high) = account.reachable;
        continuation.check_portfolio(self.ledger.position / lot, [low / lot, high / lot])
    }

    /// Applicability of the installed continuation before WAL verification.
    /// Recovery uses this to select the payload to reauthenticate.
    pub fn applicable_installed_control(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.check_model_available()?;
        let model = self.model.as_deref().ok_or("no installed model")?;
        let market = self.market.as_deref().filter(|market| market.degraded.is_none())
            .ok_or("Unknown: installed continuation lacks covered market memory")?;
        let control = self.current_publication(now_ns)?;
        if control.model_sha256.as_str() != market.model_sha256.as_str() || model.sha256()? != control.model_sha256.as_str() {
            return Err("installed continuation does not cover the current model".into());
        }
        Ok(control)
    }

    /// Check the publication order shared by control installation and model switches.
    pub fn check_control_publication_order(&self, snapshot: &ControlSnapshot, now_ns: u64) -> Result<()> {
        let publication_time = snapshot.published_at_ns;
        if !snapshot.covers(now_ns)
            || self.control_withdrawn_through_ns.is_some_and(|time| publication_time <= time)
            || self.control.as_ref().is_some_and(|installed| {
                publication_time < installed.published_at_ns
                    || !snapshot.evidence_through.covers(&installed.evidence_through)
            })
        {
            return Err("control snapshot is stale or uncommitted".into());
        }
        Ok(())
    }

    /// Tie the next published settlement to the current official forecast.
    /// The schedule encloses the cash over the whole certified mark domain.
    pub fn check_inventory_funding(&self, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.check_inventory_funding_at(control.continuation.as_ref(), now_ns)
    }

    fn check_inventory_funding_current(
        &self, control: &ControlSnapshot, now_ns: u64,
    ) -> Result<()> {
        let continuation = control.continuation.as_ref();
        if matches!(&continuation.approximation,
            crate::control::snapshot::ContinuationApproximation::ExactSettledFlat)
        {
            return if continuation.inventory_boundary.funding.is_empty() {
                Ok(())
            } else {
                Err("exact settled flat policy must have no Funding nodes".into())
            };
        }
        self.check_funding_domain(continuation, now_ns).map(|_| ())
    }

    pub fn current_inventory_funding(&self, now_ns: u64)
        -> Result<(&crate::facts::FundingForecast, &crate::input::AuthorityObservation, (u64, u64))>
    {
        let forecast = self.funding_forecast.as_ref()
            .ok_or("Unknown: Funding forecast unavailable at the decision cut")?;
        let (mark, source) = self.mark_source()
            .ok_or("Unknown: Funding requires the current Mark stream update")?;
        if forecast.receive_ns != mark.receive_ns || source.native_sequence != Some(forecast.event_ms) {
            return Err("Unknown: Funding forecast belongs to another Mark stream update".into());
        }
        let clock = self.current_exchange_clock(now_ns)
            .ok_or("Unknown: Funding requires a current official clock proof")?;
        if Self::mark_deadline(mark, source, clock, now_ns).is_none() {
            return Err("Unknown: Funding forecast outside source or receive freshness".into());
        }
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

    /// The Funding calendar of the valuation (final design §10, §4): every
    /// regular settlement before the valuation end with a point law and a
    /// support (`predictions`, in settlement order, the first the venue's
    /// next settlement), mapped to the local clock by the current official
    /// clock proof. An unpriced settlement before or at the valuation
    /// end leaves the horizon unidentified. The clock proof maps the
    /// calendar but does not end it: its validity bounds the published
    /// control's applicability (`valid_until_ns`), not the valuation.
    pub fn funding_horizon_from_facts(
        &self, model: &Model, through: &crate::control::model::Watermark,
        predictions: impl Iterator<Item = crate::facts::LocalFundingPrediction>,
    ) -> Result<crate::control::snapshot::HorizonFundingEvidence> {
        let now_ns = self.clock_ns;
        self.reconciled(now_ns)?;
        // A measured operating cycle and the first uncovered settlement
        // narrow this ceiling. A model review does not end operation.
        let mut operating_end_ns = u64::MAX;
        if now_ns == u64::MAX || !model.evidence_covered_by(through) {
            return Err("Funding valuation on a live horizon at a committed model evidence cut".into());
        }
        let history = self.funding_history.as_ref().filter(|history| history.complete)
            .ok_or("complete Funding settlement history")?;
        let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(now_ns)
            .map_err(|reason| reason.strip_prefix("Unknown: ").unwrap_or(&reason).to_owned())?;
        // Size a finite disposal interval for the funded continuation,
        // including inventory created by fills of candidate orders.
        // The measured sweep law sizes the work;
        // residual inventory still needs the terminal cash certificate.
        let (lattice, _) = self.funded_continuation_domain(now_ns)?;
        let lots = lattice.start().unsigned_abs().max(lattice.end().unsigned_abs()).max(1);
        let units = self.config.contract.units();
        model.execution.check_depth_units(units.tick, units.lot)?;
        let rounds = model.execution.disposal_depth.as_ref().into_iter()
            .flat_map(|depth| depth.sides.iter().flatten())
            .map(|side| side.capped_mean(lots))
            .filter(|amount| amount.is_finite() && *amount > 0.0)
            .map(|amount| (lots as f64 / amount).ceil())
            .fold(1.0_f64, f64::max);
        let policy = clock.accounting_time_policy.ok_or("Unknown: disposal lacks a request clock")?;
        let command_seconds = |op: usize| model.execution.confirmation_latency.as_ref()
            .and_then(|law| law.answered[op].last().map(|last|
                last.seconds + (1.0 - last.point).max(0.0) * law.answered_tail_seconds[op].unwrap_or(0.0)))
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(policy.timeout_ms as f64 / 1000.0);
        let disposal_ns = ((command_seconds(1) + rounds * command_seconds(0)) * 1e9).ceil() as u64;
        // One ordinary post/cancel cycle, common to every action at this cut.
        // Without measured response support retain the evidence ceiling.
        // Solve latency affects renewal scheduling only.
        if let Some(law) = model.execution.confirmation_latency.as_ref()
            && let (Some(post), Some(cancel)) = (law.answered[0].last(), law.answered[1].last())
        {
            // Only completed resting tracks contribute to both numerator
            // and denominator. Never divide all fill packets by closed exposure.
            let residence = resting_window(&model.execution.evidence);
            let cycle_ns = ((post.seconds + residence + cancel.seconds) * 1e9).ceil();
            if cycle_ns.is_finite() && cycle_ns > 0.0 {
                operating_end_ns = operating_end_ns.min(now_ns.saturating_add(cycle_ns as u64));
            }
        }
        let target = operating_end_ns.saturating_add(disposal_ns);
        let cadence = history.following_regular_settlement_ms(forecast.next_funding_ms)
            .map(|following| following - forecast.next_funding_ms);
        let mut calendar = Vec::<crate::control::snapshot::HorizonFundingSettlement>::new();
        let mut window = (earliest_ns, latest_ns);
        // Never construct a calendar which check_funding_domain cannot
        // verify. Without a cadence even the first priced node would
        // require an unproven successor. Keep disposal before that node.
        let (cutoff_ns, after_disposal) = 'calendar: {
            let Some(cadence) = cadence else {
                let end = earliest_ns.checked_sub(1).ok_or("Funding calendar underflow")?;
                operating_end_ns = operating_end_ns.min(end);
                break 'calendar (target.min(end), earliest_ns);
            };
            // Request each supported node at most once. The terminal
            // None identifies the first settlement outside cash evidence.
            for (index, prediction) in predictions.map(Some).chain(std::iter::once(None)).enumerate() {
                let steps = index as u64;
                if steps > 0 {
                    let target_ms = forecast.next_funding_ms.checked_add(steps.checked_mul(cadence).ok_or("Funding calendar overflow")?)
                        .ok_or("Funding calendar overflow")?;
                    window = clock.exchange_clock_bounds_ns(target_ms)
                        .filter(|&(earliest, _)| earliest > calendar.last().map_or(0, |previous| previous.latest_ns))
                        .ok_or("following Funding settlement clock is unbounded or overlapping")?;
                }
                if window.0 > operating_end_ns && window.1 > target {
                    break 'calendar (target.min(window.0.saturating_sub(1)), window.0);
                }
                if window.0 <= operating_end_ns && window.1 > operating_end_ns {
                    operating_end_ns = window.0.saturating_sub(1);
                    break 'calendar (operating_end_ns, window.0);
                }
                let target_ms = forecast.next_funding_ms.checked_add(steps.checked_mul(cadence).ok_or("Funding calendar overflow")?)
                    .ok_or("Funding calendar overflow")?;
                let Some(prediction) = prediction.filter(|prediction| prediction.target_ms == target_ms
                    && crate::control::model::is_sha256(&prediction.evidence_sha256))
                else {
                    // The first settlement without cash evidence: the
                    // valuation ends strictly before it can occur.
                    let cutoff = window.0.checked_sub(1).ok_or("Funding calendar underflow")?;
                    operating_end_ns = operating_end_ns.min(cutoff);
                    break 'calendar (cutoff, window.0);
                };
                prediction.rate.validate()?;
                prediction.cash.validate()?;
                if !prediction.rate.contains(prediction.point_rate) {
                    return Err("Funding point rate outside its prediction support".into());
                }
                // The next settlement's support also holds the venue's current
                // forecast, which each use checks against it.
                let rate = if steps == 0 { prediction.rate.hull(forecast.rate_interval()?) } else { prediction.rate };
                let settlement = crate::control::snapshot::HorizonFundingSettlement {
                    settlement_ms: target_ms,
                    earliest_ns: window.0, latest_ns: window.1, rate,
                    point_rate: prediction.point_rate,
                    cash: prediction.cash,
                    point_data_weight: prediction.point_data_weight,
                    rate_evidence_sha256: prediction.evidence_sha256,
                };
                calendar.push(settlement);
            }
            unreachable!("the Funding calendar ends at the first settlement without evidence")
        };
        // At the Funding boundary T sits a measured disposal before T_g so the
        // disposal propagates over [T, T_g] inside priced evidence, and never
        // inside a settlement whose order against T is unresolved. The
        // settlements are then split again at that T.
        if cutoff_ns.saturating_sub(operating_end_ns) < disposal_ns {
            operating_end_ns = cutoff_ns.saturating_sub(disposal_ns);
            // Windows are strictly disjoint. Moving before a straddling
            // window cannot enter an earlier window.
            let split = calendar.partition_point(|s| s.latest_ns <= operating_end_ns);
            if let Some(next) = calendar.get(split).filter(|s| s.earliest_ns <= operating_end_ns) {
                operating_end_ns = next.earliest_ns.saturating_sub(1);
            }
        }
        if operating_end_ns <= now_ns || cutoff_ns < operating_end_ns {
            return Err("Unknown: Funding evidence does not reach the valuation end".into());
        }
        // Split once at the final T. Both serialized schedules are latest first.
        let split = calendar.partition_point(|s| s.latest_ns <= operating_end_ns);
        let mut disposal = calendar.split_off(split);
        let first_excluded = disposal.first().map_or(after_disposal, |s| s.earliest_ns);
        let mut settlements = calendar;
        settlements.reverse();
        disposal.reverse();
        if first_excluded <= operating_end_ns {
            return Err("Unknown: Funding calendar has an excluded settlement through the authorized operating end".into());
        }
        // The forecast is fresh here and is checked again at every use
        // against the priced settlement window and rate.
        Ok(crate::control::snapshot::HorizonFundingEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: self.authorization_identity()?.to_owned(),
            schedule_sha256: if settlements.is_empty() {
                Self::no_settlement_schedule_sha(through, forecast, clock, (earliest_ns, latest_ns), operating_end_ns)?
            } else {
                crate::joint::controller::fingerprint(&("local-regular-funding-calendar-v4", through,
                    &self.funding_history, forecast, clock, &settlements, first_excluded, operating_end_ns))?
            },
            first_excluded_earliest_ns: first_excluded,
            valuation_cut_sha256: self.working_transition_cut()?,
            operating_end_ns,
            valid_until_ns: operating_end_ns,
            settlements,
            disposal_cutoff_ns: cutoff_ns,
            disposal,
            after_disposal_earliest_ns: after_disposal,
        })
    }


    fn check_inventory_funding_at(
        &self,
        continuation: &crate::control::snapshot::LocalContinuation,
        now_ns: u64,
    ) -> Result<()> {
        let boundary = &continuation.inventory_boundary;
        if matches!(&continuation.approximation, crate::control::snapshot::ContinuationApproximation::ExactSettledFlat) {
            if !boundary.funding.is_empty() {
                return Err("exact settled flat policy must have no Funding nodes".into());
            }
            return Ok(());
        }
        let (forecast, _, (earliest_ns, latest_ns)) =
            self.check_funding_domain(continuation, now_ns)?;
        // InventoryBoundary validates strictly decreasing settlement times.
        let next = boundary.funding.iter().rev().find(|cash| cash.settlement_ns > now_ns);
        if earliest_ns > continuation.operating_end_ns {
            if next.is_some() { return Err("Unknown: published Funding precedes the official next settlement".into()); }
            return Ok(());
        }
        // The published node is the official next settlement. Its cash is
        // the signed evidence's per-lot function (`SettlementCash::at`),
        // checked against that evidence when the snapshot is validated, and
        // the release prices it at each state's own Official Mark
        // (`physical_funding_successor`): no PRICE_FILTER bound stands in
        // for the future Mark, and no inventory coverage is required.
        next.filter(|cash| cash.settlement_ms == forecast.next_funding_ms
            && cash.earliest_ns > now_ns && cash.earliest_ns <= earliest_ns
            && cash.settlement_ns >= latest_ns)
            .ok_or("Unknown: inventory continuation lacks the next Funding boundary")?;
        Ok(())
    }

    fn check_funding_domain(
        &self,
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
        let (forecast, clock, window) = self.current_inventory_funding(now_ns)?;
        let scope = continuation.funding_evidence.as_ref()
            .ok_or("Unknown: inventory continuation lacks horizon Funding evidence")?;
        // A rolling release is read at its table time: the current next
        // window, moved back by how far this cut lies after it, must still
        // fall outside the calendar window the release priced (none).
        let shift = continuation.calendar_shift_ns(now_ns);
        if shift > 0 && !(scope.settlements.is_empty() && scope.disposal.is_empty()) {
            return Err("Unknown: a calendar-conditioned release is read only at absolute times".into());
        }
        let window = (window.0.saturating_sub(shift), window.1.saturating_sub(shift));
        if !crate::control::model::is_sha256(&scope.schedule_sha256) {
            return Err("Unknown: horizon Funding evidence lacks its schedule identity".into());
        }
        // The priced calendar is the applicability domain. A newer forecast
        // or clock proof applies while the next official window lies inside
        // the priced window and its rate inside the priced signed rate.
        // Settlements are priced latest first; the last one is the next.
        let regular_cadence = || history.following_regular_settlement_ms(forecast.next_funding_ms)
            .map(|following_ms| following_ms - forecast.next_funding_ms)
            .ok_or("Unknown: regular Funding calendar lacks a verified settlement interval");
        let (mut settlement_ms, mut settlement_window) = match scope.settlements.split_last() {
            None => (forecast.next_funding_ms, window),
            Some((next, later)) => {
                if next.settlement_ms != forecast.next_funding_ms
                    || window.0 < next.earliest_ns || window.1 > next.latest_ns
                {
                    return Err("Unknown: the next official Funding window left the priced settlement window".into());
                }
                let rate = forecast.rate_interval()?;
                if rate.lower < next.rate.lower || rate.upper > next.rate.upper {
                    return Err("Unknown: the current Funding forecast left the priced settlement rate".into());
                }
                let cadence = regular_cadence()?;
                // Each later priced settlement is the regular one its place
                // in the calendar names, on the current clock.
                for (steps, priced) in later.iter().rev().enumerate() {
                    let at = (steps as u64 + 1).checked_mul(cadence)
                        .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                        .ok_or("Unknown: Funding calendar overflow")?;
                    let (earliest, latest) = clock.exchange_clock_bounds_ns(at)
                        .ok_or("Unknown: a priced Funding settlement clock is unbounded")?;
                    if priced.settlement_ms != at || earliest < priced.earliest_ns || latest > priced.latest_ns {
                        return Err("Unknown: a later official Funding window left its priced settlement window".into());
                    }
                }
                let after = (scope.settlements.len() as u64).checked_mul(cadence)
                    .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                    .ok_or("Unknown: Funding calendar overflow")?;
                let excluded = clock.exchange_clock_bounds_ns(after)
                    .filter(|&(earliest, _)| earliest > scope.settlements[0].latest_ns)
                    .ok_or("Unknown: following Funding settlement clock is unbounded or overlapping")?;
                (after, excluded)
            }
        };
        if settlement_window.0 <= scope.operating_end_ns {
            return Err("Unknown: an unpriced Funding settlement may start before the operating end".into());
        }
        // The release's disposal settlements (T, T_g], earliest first, then
        // the first it bounds without applying at the terminal closeout.
        for priced in scope.disposal.iter().rev() {
            if priced.settlement_ms != settlement_ms
                || settlement_window.0 < priced.earliest_ns || settlement_window.1 > priced.latest_ns
            {
                return Err("Unknown: the official Funding calendar left the priced disposal settlement window".into());
            }
            if settlement_ms == forecast.next_funding_ms {
                let rate = forecast.rate_interval()?;
                if rate.lower < priced.rate.lower || rate.upper > priced.rate.upper {
                    return Err("Unknown: the current Funding forecast left the priced disposal settlement rate".into());
                }
            }
            settlement_ms = settlement_ms.checked_add(regular_cadence()?)
                .ok_or("Unknown: disposal Funding calendar overflow")?;
            settlement_window = clock.exchange_clock_bounds_ns(settlement_ms)
                .filter(|&(earliest, _)| earliest > priced.latest_ns)
                .ok_or("Unknown: following disposal Funding settlement clock is unbounded or overlapping")?;
        }
        // The clock may tighten or move forward without changing any
        // priced cash. Compare in table time, including the rolling shift.
        // Never move an excluded window into (T, T_g] or weaken a bound
        // already relied upon by a terminal certificate within that interval.
        if settlement_window.0 <= scope.disposal_cutoff_ns
            && settlement_window.0 < scope.after_disposal_earliest_ns
        {
            return Err("Unknown: an unpriced Funding settlement entered the disposal horizon".into());
        }
        Ok((forecast, clock, window))
    }

    pub(crate) fn decision_basis_sha256(&self, now_ns: u64) -> Result<String> {
        self.current_publication(now_ns)?.sha256()
    }
    /// Apply a committed decision record at `now_ns`.
    fn apply_decision(&mut self, record: &Arc<DecisionRecord>, now_ns: u64) -> Result<()> {
        self.clock(now_ns)?;
        let model = self.model.clone().ok_or("decision without an installed model")?;
        let execution_signature = self.execution_signature()?;
        // A decision evaluated off the event thread binds the earlier cut it
        // was evaluated at: no order or command changed since (same execution
        // signature), the cut is no older than the model's market freshness,
        // and the record's own economic and working cuts stand for that cut.
        // Every account, risk and legality check below uses the current state.
        let evaluated_ns = record.decision.now_ns;
        // The same cut: evaluated on this very state at this very time, so
        // every input it read is the one this state gives. Otherwise the
        // record binds its own earlier cut by the rule above, whether time
        // or only unrelated WAL records came between (one rule for both: a
        // record evaluated at the present time is not held to a stricter
        // identity than one evaluated earlier).
        let same_cut = evaluated_ns == now_ns && record.sequence == self.sequence;
        let deferred = !same_cut;
        // Its cut's market applicability is its review (`review_ns`, the
        // per-source validity of the facts it read), checked below.
        if record.sequence > self.sequence {
            return Err(format!("deferred decision is ahead of the state: sequence {} of {}",
                record.sequence, self.sequence));
        }
        if !crate::control::model::is_sha256(&record.economic_observation) {
            return Err("invalid decision economic observation digest".into());
        }
        // A deferred record binds its own observation. Do not hash the
        // current account and order beliefs merely to discard the result.
        let observation = same_cut.then(|| self.economic_observation()).transpose()?;
        let unbound = if evaluated_ns > now_ns {
            Some("evaluation time")
        } else if record.decision.model_sha256 != model.sha256()? {
            Some("model")
        } else if record.review_ns <= now_ns {
            Some("review elapsed")
        } else if record.review_ns != record.decision.review_ns {
            Some("review")
        } else if record.reevaluate_ns > record.review_ns || record.reevaluate_ns <= evaluated_ns {
            Some("reevaluation")
        } else if record.execution_signature != execution_signature {
            Some("execution signature")
        } else if observation.as_ref().is_some_and(|current| current != &record.economic_observation) {
            Some("economic observation")
        } else {
            None
        };
        if let Some(part) = unbound {
            return Err(format!("decision does not bind the current cut: {part}").into());
        }
        let (control, account, memory_h) = self.publication_with_account(now_ns)?;
        if record.decision.basis_sha256 != control.sha256()? || record.review_ns > control.valid_until_ns {
            return Err("decision does not bind the current cut: control".into());
        }
        // The writer checked `epochs.core_cut` against its WAL before the
        // commit; the Model and Value epochs are this state's release.
        record.epochs.validate()?;
        let model_install = self.model_install.as_ref().ok_or("decision without a bound model installation")?;
        if record.epochs.model_sha256 != record.decision.model_sha256
            || record.epochs.value_sha256 != record.decision.basis_sha256
            || !record.epochs.binds(model_install, &record.decision.model_sha256, control)?
            || control.authorization_sha256 != self.authorization_identity()?
        {
            return Err("decision does not bind the current cut: epochs".into());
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
                    || certificate.core_cut != record.epochs.core_cut
                {
                    return Err("decision certificate does not describe its plan".into());
                }
                {
                    // On the same cut the decision derived its review
                    // deadline and plan from exactly these inputs
                    // (`decide`): they are not recomputed. A later cut
                    // derives them again from the current state.
                    if deferred {
                        let market = self.market.as_deref().ok_or("no market state")?;
                        let (inputs, _) = self.control_inputs_for_model(&model, market, now_ns, &account, memory_h)?;
                        if record.review_ns > Self::economic_review_deadline(control, inputs.funding_review_limit_ns) {
                            return Err("economic decision exceeds its review deadline".into());
                        }
                        if record.decision.selected_plan(&inputs)? != record.plan {
                            return Err("economic plan does not match the committed desired state".into());
                        }
                    }
                    let risk_increasing = record.plan.commands.iter().any(|command| {
                        matches!(command.action, Action::Post { .. } | Action::Amend { .. })
                    });
                    if certificate.risk_increasing != risk_increasing {
                        return Err("economic certificate misclassifies command risk".into());
                    }
                    self.check_economic_sides(&record.plan)?;
                    let protective = record.plan.commands.len() == 1
                        && matches!(record.plan.commands[0].action, Action::Cancel { .. })
                        && record.decision.protective_cancel_matches(chosen);
                    let Some(bound) = record.working_transition_cut.as_ref() else {
                        return Err("economic command lacks a positive live advantage estimate".into());
                    };
                    let current = observation.as_ref().map(|economic|
                        self.working_transition_cut_from(&execution_signature, economic)
                    ).transpose()?;
                    if current.as_ref().is_some_and(|cut| cut != bound)
                        || !(record.decision.economic_admission_matches(chosen) || protective)
                    {
                        return Err("economic command lacks a positive live advantage estimate".into());
                    }
                }
                if certificate.risk_increasing && self.config.mandate.operating.is_none() {
                    return Err("missing operating authorization".into());
                }
                let deadline = record.review_ns;
                self.prepare(&record.plan, now_ns, deadline, CommandOrigin::Economic, Some(record.sequence))?;
                // An economic certificate above requires a working cut.
                self.refresh_execution(false)?;
                let commands = record.plan.commands.as_slice();
                // Two prepared peers exclude the same two command IDs and
                // neither has been accepted. Only the peer identifier differs.
                // Recompute from live state at Attempt and again at dispatch.
                let pair = match commands {
                    [first, second] if commands.iter().all(|c|
                        self.commands.get(&c.id).is_some_and(|i| i.status == CommandStatus::Prepared)
                    ) => Some(self.prepared_working_cut(first.id, Some(second.id))?),
                    _ => None,
                };
                for (index, command) in commands.iter().enumerate() {
                    let filled = match &command.action {
                        Action::Cancel { key } => Some(self.orders.get(&key.id)
                            .ok_or("economic cancel target missing")?.order.filled),
                        _ => None,
                    };
                    let cut = match &pair {
                        Some(shared) if index == 0 => shared.clone(),
                        Some(shared) => PreparedCut { peer: Some(commands[0].id), ..shared.clone() },
                        None => self.prepared_working_cut(command.id, None)?,
                    };
                    let intent = self.commands.get_mut(&command.id).ok_or("missing decided intent")?;
                    intent.economic_cancel_filled = filled;
                    intent.expires_ns = intent.expires_ns.min(deadline);
                    intent.decision_certificate = Some(certificate.clone());
                    intent.prepared_working_cut = Some(cut);
                }
                self.protective_cancel_ttl_ns = None;
                self.protection_reason = None;
            }
            None => {
                if !record.plan.commands.is_empty() {
                    return Err("a plan without a certificate cannot be prepared".into());
                }
                // Keep or Unknown: resting orders stay
                // while the independent risk check admits their reachable
                // exposure; otherwise protection withdraws them (§14.3).
                let failure = if self.active_order_ids().is_empty() {
                    None
                } else {
                    self.check_risk(now_ns).err()
                };
                self.protective_cancel_ttl_ns = failure.as_ref().map(|_| self.feedback_cancel_ttl_ns);
                self.protection_reason = failure;
            }
        }
        if let Some(scan) = &record.decision.live_scan {
            self.quote_seed = scan.evidence.economic_quotes.unwrap_or([None; 2]);
        }
        self.last_decision = Some(Arc::clone(record));
        Ok(())
    }
    pub fn quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        if !matches!(action, Action::Post { .. } | Action::Amend { .. }) {
            return Ok(());
        }
        self.check_model_available()?;
        self.authority_rate_gate(now_ns)?;
        let model = self.model.as_deref().ok_or("OutOfDomain: no model declares a support")?;
        self.quote_gate_for_model([action], &self.maker_market(now_ns), model, None)
    }

    fn quote_gate_for_model<'a>(
        &self,
        actions: impl IntoIterator<Item = &'a Action>,
        market: &MakerMarket,
        model: &Model,
        obligations: Option<Obligations<'_>>,
    ) -> Result<()> {
        // Validate each quantity before its leg. The common support is
        // checked at the first maker only, never on cancel-only paths.
        let mut checked_support = false;
        for action in actions {
            if !matches!(action, Action::Post { .. } | Action::Amend { .. }) { continue; }
            self.check_quote_quantity(action)?;
            if !checked_support {
                self.support_gate(model, market, obligations)?;
                checked_support = true;
            }
            self.check_quote_leg(action, market, model, obligations)?;
        }
        Ok(())
    }

    fn check_quote_leg(
        &self, action: &Action, market: &MakerMarket, model: &Model,
        obligations: Option<Obligations<'_>>,
    ) -> Result<()> {
        let Some((side, ticks)) = self.quote_side_price(action)? else { return Ok(()) };
        if !self.config.mandate.allows_side(side) {
            return Err("risk mandate does not authorize quoting this side".into());
        }
        let price = ticks.checked_mul(self.config.contract.units().tick).ok_or("quote price overflow")?;
        // An entry needs a pre-effect cut, continuous prints and space
        // for the initial depth, its odds and the first closing update.
        // Without these a successful ACK leads straight to protective Cancel.
        if !self.execution.can_start_entry(model.queue_filter_budget, self.service_through_ms[usize::from(side < 0)])
            || crate::control::execution::covered_depth_lots(
                &self.book, i8::try_from(side).map_err(|_| "invalid order side")?, price, self.config.contract.units().lot,
            ).is_none()
        {
            return Err("Unknown: FIFO entry cannot be recorded at this cut".into());
        }
        let post = match action { Action::Post { key,.. } => Some(key), _ => None };
        self.passive_quote_eligibility_from(side, price, market, obligations, post.filter(|_|
            model.queue_filter_budget.is_some_and(|budget| budget.states >= 4)))?;
        Self::price_band_gate(side, price, market)
    }
    /// Exchange capacities are upper bounds on the configured local budget.
    /// Refresh cannot grant a larger mandate or silently remove a dimension.
    pub(crate) fn authority_rate_gate(&self, now_ns: u64) -> Result<()> {
        let reduce = self.config.contract.capabilities.reduce_only_limit
            || self.config.contract.capabilities.reduce_only_market;
        let kinds = [
            "cancel",
            "query",
            "deadman",
            "cancel_all_orders",
            "public_read",
            "listen_key",
            "ws_connect",
            "ws_message",
        ].into_iter().chain(reduce.then_some("reduce"));
        let needed = |key: &String| {
            key.starts_with("x-mbx-used-weight-")
                || kinds.clone().any(|kind| {
                    self.requests
                        .command_costs
                        .get(kind)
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
    fn price_band_gate(side: i64, price_atoms: i64, market: &MakerMarket) -> Result<()> {
        let Some(bounds) = &market.band else { return Ok(()) };
        let &[minimum_ask, maximum_bid] = bounds.as_ref().map_err(Clone::clone)?;
        let price = i128::from(price_atoms);
        if side == 0 || price <= 0 {
            return Err("invalid price band check".into());
        }
        if (side > 0 && price > maximum_bid) || (side < 0 && price < minimum_ask) {
            return Err("quote outside the venue price band around the official mark".into());
        }
        Ok(())
    }

    /// The venue band (Binance `PERCENT_PRICE`) around the current Official
    /// Mark (`State::current_official_mark`). No fixed Mark age and no
    /// margin: a quote inside the band at the latest Mark that the venue's
    /// own Mark has moved past by the time it arrives is refused (-4016,
    /// -4024, a definite "not placed"), a real outcome of the conditional
    /// command law whose cost V carries, not a loss to guard here.
    fn maker_market(&self, now_ns: u64) -> MakerMarket {
        let mark = self.live_mark(now_ns);
        let freshness = if self.current_depth_until_ns(now_ns).is_none() {
            Err("OutOfDomain: canonical depth outside transport freshness or coverage".into())
        } else if mark.is_none() {
            Err("OutOfDomain: canonical Mark outside source or receive freshness".into())
        } else {
            Ok(())
        };
        let touch = self.economic_bbo_at(now_ns).and_then(|top| {
            let t = top.ok_or("Unknown: missing current Maker BBO")?;
            Ok(([t.bid, t.ask], self.depth_evidence_at(now_ns, top)))
        });
        let band = self.config.contract.price_band.as_ref().map(|band| {
            let (mark, _) = mark.ok_or("Unknown: no current official mark for the price band: new quotes withheld")?;
            band.quote_bounds(mark)
        });
        MakerMarket { freshness, touch, band }
    }

    /// The Official Mark as a current authoritative fact: the latest
    /// receipt of the Mark stream on its current run, which has no
    /// identified gap. No fixed age: the venue publishes it on its own
    /// period, a silent connection is the transport and account health's
    /// to judge (`safety_policy`), and its validity at a decision is
    /// `current_mark_until_ns`. A Mark taken from account
    /// evidence before any stream receipt is not current.
    pub fn current_official_mark(&self) -> Option<&crate::facts::OfficialMark> {
        self.mark_source().map(|(mark, _)| mark)
    }

    fn mark_source(&self) -> Option<(&crate::facts::OfficialMark, &crate::input::PublicCursor)> {
        let mark = self.official_mark.as_ref()?;
        let cursor = self.public_sources.get(crate::input::PublicStream::Mark.source())?;
        (!cursor.identified_gap() && cursor.last_receive_ns == mark.receive_ns).then_some((mark, cursor))
    }

    fn passive_quote_eligibility_from(
        &self,
        side: i64,
        price: i64,
        market: &MakerMarket,
        obligations: Option<Obligations<'_>>,
        post: Option<&OrderKey>,
    ) -> Result<()> {
        self.config
            .contract
            .fee_schedule
            .as_ref()
            .filter(|schedule| schedule.usable_at(now_ns / 1_000_000))
            .ok_or("Unknown: no eligible official fee schedule: new quotes withheld")?;
        let current_obligations;
        let obligations = match obligations {
            Some(obligations) => obligations,
            None => {
                current_obligations = self.execution_obligations()?;
                Obligations::of(&current_obligations)
            }
        };
        if obligations.iter().any(|(_, order)| order.side != side
            && order.prices.iter().any(|own| if side > 0 { price >= own } else { price <= own }))
        { return Err("quote crosses a reachable opposite own order".into()); }
        // support_gate already proved book validity and freshness.
        let &([bid, ask], scope) = market.touch.as_ref().map_err(Clone::clone)?;
        let index = usize::from(side < 0);
        if (side > 0 && price >= ask) || (side < 0 && price <= bid) {
            return Err("post-only quote at or through opposite touch".into());
        }
        if !(bid < price && price < ask)
            && !self.book.coverage.as_ref().is_some_and(|c| (c.bid_floor..=c.ask_ceiling).contains(&price))
        {
            return Err("Unknown: Maker price outside observed depth coverage".into());
        }
        // Before preparation the native observation can seed the new
        // generation. At Attempt and handoff prove that the very same
        // exchange-time and size were actually recorded for this order.
        let fresh_touch = price == [bid,ask][index]
            && post.zip(scope.post_anchor(index)).is_some_and(|(key,anchor)| {
                !self.orders.contains_key(&key.id) || self.execution.orders.get(key)
                    .and_then(|o| o.queue_entry.as_ref())
                    .is_some_and(|entry| entry.post_anchor == Some(anchor))
            });
        if !fresh_touch && !scope.permits(index, price, [bid, ask]) {
            return Err(format!("Unknown: Maker price lacks queue evidence ({})", scope.reason()).into());
        }
        Ok(())
    }

    fn current_book_ticker(&self, now_ns: u64) -> Result<Option<&crate::facts::Ticker>> {
        let source = crate::input::PublicStream::BookTicker.source();
        let ttl_ns = self
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("public health TTL overflow")?;
        Ok(self.last_ticker.as_ref().filter(|ticker| {
            now_ns.checked_sub(ticker.receive_ns).is_some_and(|age| age < ttl_ns)
                && self.public_sources.get(source).is_some_and(|cursor| {
                    !cursor.identified_gap() && cursor.last_receive_ns == ticker.receive_ns
                })
        }))
    }
    /// The committed native, two-sided BBO from the current source run.
    pub fn economic_bbo_at(&self, at_ns: u64) -> Result<Option<&crate::facts::Ticker>> {
        Ok(self.current_book_ticker(at_ns)?.filter(|ticker| {
            ticker.bid > 0 && ticker.ask > ticker.bid
                && ticker.bid_quantity > 0 && ticker.ask_quantity > 0
                && !self.public_sources.get(crate::input::PublicStream::DepthDelta.source()).is_some_and(|depth| {
                    // Do not resurrect an older or contradictory quote on
                    // late delivery. Broken L2 cannot veto independent BBO.
                    self.has_current_depth_coverage()
                        && self.public_sources.get(crate::input::PublicStream::BookTicker.source()).is_some_and(|top| {
                            depth.epoch > top.epoch || (depth.epoch == top.epoch
                                && top.native_sequence.is_some_and(|id| id <= self.book.sequence)
                                && self.matching_sides(ticker) != [true; 2])
                        })
                })
        }))
    }

    /// Activate after `activate_ready` has checked current quote gates.
    /// Any joint plan of the Core's legal domain: at most one ordinary
    /// command per side (Post, Cancel or Amend, in any combination with the
    /// other side's, or Keep there). A reduction is protective, never an
    /// economic quote. Checked at commit and in the live decision's legal
    /// domain (`check_live_plan`).
    fn check_economic_sides(&self, plan: &Plan) -> Result<()> {
        let mut sides = [false; 2];
        for command in &plan.commands {
            let side = match &command.action {
                Action::Post { side, .. } => i64::from(*side),
                Action::Cancel { key } | Action::Amend { key, .. } => self.orders.get(&key.id)
                    .ok_or("economic command targets an unknown order")?.order.side,
                Action::Reduce { .. } => {
                    return Err("economic quote plan has a protective reduction".into());
                }
            };
            let slot = match side {
                1 => 0,
                -1 => 1,
                _ => return Err("economic command has an invalid side".into()),
            };
            if std::mem::replace(&mut sides[slot], true) {
                return Err("economic quote plan has more than one command on a side".into());
            }
        }
        Ok(())
    }

    /// The live decision's legal domain for `plan` (final design §6.1):
    /// prepared at `now` until `expires_ns`, every command activates at
    /// once (`Prepared`), and the plan passes what the Core checks before
    /// it sends (`check_maker_send`): each Post/Amend's quote gate
    /// (under the cut's model) and the risk gate
    /// (margin, fee reserve, the authorized stress loss) on the state the
    /// whole prepared plan leaves. Read without copying the state: the
    /// account's obligations at the cut (`base`, built once per decision)
    /// with each prepared order's obligation over them (`overlay`, a buffer
    /// reused by every candidate) and the cut's risk base (`risk`,
    /// `State::risk_cut`). Allocates nothing for a legal plan. Its work is
    /// charged to the search (`work`): one unit per obligation read, per
    /// Post/Amend checked; exhaustion ends the search, never a refusal.
    ///
    /// Preparing a plan inserts all its commands before activating any, so
    /// the activation of each already reads every plan command's
    /// obligation (`execution_obligations` counts the pending ones at the
    /// same prices and sizes as their activated orders): the risk gate of
    /// the last maker activation, on the whole plan, is the strictest and
    /// is the one checked here. A command waiting on another's
    /// acknowledgement is not prepared at once and is refused. Commands
    /// already waiting in the Core are left as they are. This rests on one
    /// premise of the Core's activation gates: with the facts unchanged,
    /// each of them (account and feed freshness, the quote gate's
    /// freshness and fee-schedule windows, the request windows) can only
    /// lapse as time passes, never come to hold; so no waiting command
    /// activates at this cut that did not at the Core's last event. A gate
    /// that time could open would break the equivalence with preparing.
    #[allow(clippy::too_many_arguments)]
    fn check_live_plan(
        &self, plan: &Plan, now: u64, expires_ns: u64, model: &Model,
        base: &BTreeMap<u64, OwnDisplay>, risk: &Result<RiskCut>, market: &MakerMarket,
        (overlay, certain): (&mut Vec<(u64, OwnDisplay)>, &mut Vec<(u64, Option<OwnDisplay>)>),
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Option<crate::control::select::FundingAudit>> {
        if plan.commands.is_empty() {
            return Err("live plan has no executable command".into());
        }
        work.charge(plan.commands.len())?;
        self.check_economic_sides(plan)?;
        let makers = self.validate_plan_prefix(plan, now, expires_ns)?;
        overlay.clear();
        certain.clear();
        let mut active = self.active_orders().len();
        // Missing venue evidence must not look like a zero order limit.
        // A pure cancellation remains independent of maker evidence.
        let risk = if makers > 0 {
            if self.config.mandate.operating.is_none() {
                return Err("ordinary risk requires operating authorization".into());
            }
            Some(risk.as_ref().map_err(Clone::clone)?)
        } else {
            None
        };
        for command in &plan.commands {
            let order = self.activation(command, expires_ns, now, active)?;
            let (id, amend) = match &command.action {
                Action::Post { key, .. } => {
                    active += 1;
                    (key.id, None)
                }
                Action::Amend { key, price, .. } => {
                    let previous = self.orders.get(&key.id).ok_or("unknown amend order")?.price;
                    let price = price.checked_mul(self.config.contract.units().tick).ok_or("amend price overflow")?;
                    (key.id, Some((price, previous)))
                }
                // A cancel leaves its order's obligation as it is until
                // the venue answers; certainly displayed it no longer is
                // once sent (the send boundary sees the cancel in flight).
                Action::Cancel { key } => {
                    certain.push((key.id, None));
                    continue;
                }
                Action::Reduce { .. } => return Err("economic quote plan has a protective reduction".into()),
            };
            let display = Self::display_of(&order, amend)?.ok_or("an activated order holds no obligation")?;
            overlay.push((id, display));
            certain.push((id, Self::certain_display(&order, amend)?));
        }
        let Some(risk) = risk else { return Ok(None) };
        let obligations = Obligations { base, overlay, certain };
        work.charge(obligations.len().max(1).saturating_mul(makers))?;
        self.quote_gate_for_model(plan.commands.iter().map(|c| &c.action), market, model, Some(obligations))?;
        self.check_risk_at(risk, now, obligations, active).map(Some)
    }

    /// The order activating `command` (an intent expiring at `expires_ns`)
    /// leaves, checked at `now` against this state with `active` own
    /// orders (the state's and the posts a plan activates before it),
    /// without changing the state: the venue's capabilities, identities and
    /// generations, the order's command transition and the contract limits.
    /// A maker order's risk gate follows on the obligations it leaves. The
    /// one activation check of `activate_prechecked` and of the live
    /// decision's legal domain (`check_live_plan`).
    fn activation(&self, command: &Command, expires_ns: u64, now: u64, active: usize) -> Result<ManagedOrder> {
        if now >= expires_ns {
            return Err("unsent command expired".into());
        }
        let caps = &self.config.contract.capabilities;
        match &command.action {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                if !caps.post_only
                    || active >= self.venue_order_limit(now)
                    || self.orders.contains_key(&key.id)
                {
                    return Err("unsupported post or reused order identity".into());
                }
                let (price, quantity) = self.units(*price, *lots)?;
                self.config.contract.limits.check(price, quantity, false)?;
                Ok(ManagedOrder {
                    order: Order::new(i64::from(*side), quantity)?,
                    generation: key.generation,
                    price,
                    reduce_only: false,
                })
            }
            Action::Cancel { key } => {
                if !caps.cancel {
                    return Err("cancel capability absent".into());
                }
                let mut order = self.orders.get(&key.id).ok_or("unknown cancel order")?.clone();
                if order.generation != key.generation {
                    return Err("stale cancel generation".into());
                }
                order.order.begin(Pending::Cancel)?;
                Ok(order)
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
                order.order.begin(Pending::Amend {
                    new_total: quantity,
                })?;
                // Reserve both old and prospective price until definitive outcome.
                order.price = order.price.max(price);
                Ok(order)
            }
            Action::Reduce { side, lots, limit } => {
                if self.orders.contains_key(&command.id) {
                    return Err("reduce identity reused".into());
                }
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                self.check_reduce(command.id, *side, quantity)?;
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
                Ok(ManagedOrder {
                    order: Order::new(i64::from(*side), quantity)?,
                    generation: 0,
                    price,
                    reduce_only: true,
                })
            }
        }
    }

    fn activate_prechecked(&mut self, intent: &Intent, now: u64) -> Result<()> {
        let order = self.activation(&intent.command, intent.expires_ns, now, self.active_orders().len())?;
        match &intent.command.action {
            Action::Post { key, .. } => self.activate_maker_order(key.id, order, None, now)?,
            Action::Amend { key, .. } => {
                let previous_price = self.orders.get(&key.id).ok_or("unknown amend order")?.price;
                self.activate_maker_order(key.id, order, Some((intent.command.id, previous_price)), now)?;
            }
            Action::Cancel { key } => {
                *self.orders.get_mut(&key.id).ok_or("unknown cancel order")? = order;
                // The lower bound of the own book drops a cancelled order.
                self.refresh_own_displayed(key.id);
            }
            Action::Reduce { .. } => {
                self.orders.insert(intent.command.id, order);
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
    /// deadman gate armed and margin covered. Nothing is reserved again.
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
        self.check_maker_send(intent, now_ns)?;
        let mut safety = self.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if !safety.healthy(self.config.contract.identity.rules_version) || !safety.armed() {
            return Err("independent health/deadman gate is not armed".into());
        }
        Ok(())
    }
    fn check_cancel_target(&self, command: &Command) -> Result<()> {
        let Action::Cancel { key } = &command.action else {
            return Err("cancel validation requires a pure cancel".into());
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
        if intent.status == CommandStatus::Prepared {
            // A changed margin or exit book must retire the unsent intent
            // before Attempt. Attempt and socket admission still recheck it.
            self.check_maker_send(intent, now_ns)
        } else {
            self.check_maker_commitment(intent, now_ns).map(|_| ())
        }
    }
    fn check_current_command_evidence(&self, intent: &Intent) -> Result<()> {
        let needs_evidence = intent.economic_cancel_filled.is_some()
            || (matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                && intent.decision_certificate.is_some());
        let maker = matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. });
        if (maker && !self.model_cuts_verified) || (needs_evidence && !self.control_cuts_verified) {
            return Err("command requires verified installation evidence".into());
        }
        // A merged decision requires a certified bound through send.
        if needs_evidence && let (Some(model), Some(table)) = (&self.model,
            self.control.as_ref().and_then(|c| c.continuation.released.as_ref()))
        {
            table.validate_model_binding(model)?;
        }
        Ok(())
    }
    fn check_maker_commitment(&self, intent: &Intent, now_ns: u64) -> Result<&Model> {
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
        // evaluation time, no later than the intent, and the intent is
        // created before the certificate's review ends (`apply_decision`).
        if !certificate.risk_increasing
            || certificate.model_sha256 != model.sha256()?
            || certificate.checked_ns > intent.created_ns
            || intent.created_ns >= certificate.expires_ns
            || certificate.expires_ns < intent.expires_ns
        {
            return Err(
                "risk intent belongs to another model or exceeds its certified review"
                    .into(),
            );
        }
        if self.config.mandate.operating.is_none() {
            return Err("missing operating authorization".into());
        }
        // Revalidate the publication of the command's economic evidence.
        let control = self.current_publication(now_ns)?;
        if control.sha256()? != certificate.basis_sha256 {
            return Err("operating intent was decided under another control snapshot".into());
        }
        Ok(model)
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
                self.execution_fingerprint(&sweep.execution_key())
                    .map(|fingerprint| format!("active-v2:{fingerprint}"))
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(Into::into)
    }

    /// Scheduling only. A fresh reconciliation sweep alone does not change
    /// the outstanding generations or the pending-command support.
    pub fn release_order_root(&self) -> Result<Option<String>> {
        if self.active_orders().len() == 0 && self.pending_commands().next().is_none() {
            return Ok(None);
        }
        self.execution_fingerprint(&()).map(Some)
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
        let headroom = self.pending_command_headroom();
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
            (&self.last_ticker, &self.last_public_trade, self.service_through_ms),
            (&self.official_mark, &self.reference_price, &self.funding_forecast),
            (&self.health, self.position_confirmed, self.ledger.position, self.ledger.cash_product_atoms),
            pending_command_headroom,
        )).map_err(|error| error.to_string());
        let _ = self.economic_observation_cache.set((pending_command_headroom, result.clone()));
        result.map_err(Into::into)
    }


    fn prepared_working_cut(&self, command_id: u64, peer: Option<u64>) -> Result<PreparedCut> {
        // Normalize only the acceptance of the exact unfilled sibling Post.
        // Its price, size, identity and funded liability stay in the cut.
        let mut accepted = None;
        if let Some(id) = peer {
            let other = self.commands.get(&id).ok_or("prepared sibling absent")?;
            if other.status == CommandStatus::Confirmed {
                let Action::Post {key,..} = &other.command.action else {
                    return Err("prepared sibling changed generation or cancelled".into());
                };
                let same = self.commands.get(&command_id).is_some_and(|this|
                    this.is_ordinary() && this.decision_certificate == other.decision_certificate
                    && this.created_ns == other.created_ns);
                if !same || other.sent_ns.is_none()
                    || !other.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::Accepted
                        && !r.terminal && r.filled == 0)
                    || !self.orders.get(&key.id).is_some_and(|o| o.generation == key.generation
                        && o.order.pending == Pending::None && !o.order.terminal && o.order.filled == 0)
                { return Err("prepared sibling changed exposure".into()); }
                accepted = Some(key.id);
            } else if !matches!(other.status,CommandStatus::Prepared|CommandStatus::Attempted) {
                return Err("prepared sibling no longer available".into());
            }
        }
        let orders = SerializeIterator(self.active_orders().map(|(id, order)| {
            let pending = if accepted == Some(*id) { Pending::Place } else { order.order.pending };
            (*id, order.generation, order.price, order.order.total, order.order.filled, pending)
        }));
        let other_commands = SerializeIterator(self.pending_commands()
            .filter(|(id, _)| *id != command_id && Some(*id) != peer)
            .map(|(id, intent)| (id,intent.status)));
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
        use crate::joint::controller::fingerprint;
        Ok(PreparedCut {
            peer,
            book: fingerprint(&(self.book.epoch, &self.book.invalid))?,
            market: fingerprint(&(market_inputs, self.model_since_ns))?,
            position: (self.position_confirmed, self.ledger.position),
            orders: fingerprint(&orders)?,
            commands: fingerprint(&other_commands)?,
            sweep: self.venue_sweep.execution_key(),
            execution: fingerprint(&SerializeIterator(self.execution.orders.values().map(|order| {
                (order.order_id, order.generation, order.side, order.price_ticks, order.remaining_lots,
                    order.filled_lots, order.resting && accepted != Some(order.order_id),
                    order.command_pending || accepted == Some(order.order_id), order.reduce_only)
            })))?,
        })
    }

    fn check_prepared_working_cut(&self, intent: &Intent) -> Result<()> {
        if let Some(cut) = &intent.prepared_working_cut {
            cut.verify(&self.prepared_working_cut(intent.command.id,cut.peer)?)?;
        } else if intent.decision_certificate.is_some() {
            return Err("ordinary economic command lacks its prepared valuation cut".into());
        }
        Ok(())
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

    pub fn decision_review_at(&self, now_ns: u64) -> Result<u64> {
        let Some(last) = &self.last_decision else {
            return Ok(now_ns);
        };
        // A fill and a market update may share the decision timestamp.
        // Coalesce identical observations only after comparing their state.
        if last.execution_signature != self.execution_signature()?
            || last.economic_observation != self.economic_observation()?
            || !self.decision_basis_sha256(now_ns)
                .is_ok_and(|basis| basis == last.decision.basis_sha256)
        {
            return Ok(now_ns);
        }
        if last.decision.now_ns == now_ns {
            return now_ns.checked_add(1).ok_or_else(|| "decision review clock exhausted".into());
        }
        if now_ns >= last.reevaluate_ns {
            return Ok(now_ns);
        }
        Ok(last.reevaluate_ns)
    }

    /// Exclusive write deadline shared with recovery. Send-time checks
    /// separately revalidate the current model, control and authorization.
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
        self.model.as_ref().ok_or("no installed model for new risk")?;
        Ok(intent.expires_ns.min(certificate.expires_ns))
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
            if lot <= 0 || atoms < 0 || atoms % lot != 0 {
                return Err("Unknown: unallocated quantity outside the lot lattice".into());
            }
            Ok(atoms / lot)
        };
        let mut support = [0_i64; 2];
        let mut widen = |side: i64, low: i64, high: i64| -> Result<()> {
            if !matches!(side, -1 | 1) || low < 0 || low > high {
                return Err("Unknown: invalid unallocated execution support".into());
            }
            let (a, b) = (side * low, side * high);
            support[0] = support[0].checked_add(a.min(b)).ok_or("inventory lower bound overflow")?;
            support[1] = support[1].checked_add(a.max(b)).ok_or("inventory upper bound overflow")?;
            Ok(())
        };
        let terminal = self.unsettled_terminal_ids();
        for (id, report) in self.unsettled_terminal_reports() {
            let managed = self.orders.get(&id).filter(|managed| managed.generation == report.order.generation)
                .ok_or("Unknown: an unsettled terminal report names no order generation of the Core")?;
            let unbooked = lots(report.filled.checked_sub(managed.order.filled)
                .filter(|atoms| *atoms >= 0 && report.filled <= report.total)
                .ok_or("Unknown: terminal quantity inconsistent with booked and outstanding fills")?)?;
            widen(managed.order.side, unbooked, unbooked)?;
        }
        // A terminal cumulative fill fixes the quantity even when the
        // order and the command still await local settlement. Account for
        // that identity once, then live orders, then command-only bounds.
        for (&id, managed) in self.active_orders().filter(|(_, managed)| managed.reduce_only) {
            if !terminal.contains(&id) {
                widen(managed.order.side, 0, lots(managed.order.remaining_bound())?)?;
            }
        }
        for (id, intent) in self.pending_commands() {
            if let Action::Reduce { side, lots: requested, .. } = intent.command.action
                && !terminal.contains(&id)
            {
                let booked = if let Some(managed) = self.orders.get(&id) {
                    if !managed.reduce_only || managed.order.side != i64::from(side) {
                        return Err("Unknown: pending reduction disagrees with its order".into());
                    }
                    if self.active_order_ids().contains(&id) { continue; }
                    lots(managed.order.filled)?
                } else { 0 };
                let left = requested.checked_sub(booked).ok_or("reduction quantity overflow")?;
                widen(i64::from(side), 0, left)?;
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

    /// Both venue acknowledgements must precede the full account read.
    /// A read already in flight can still contain pre-cancellation orders.
    pub fn settled_after_sweeps(&self, started_ns: u64) -> bool {
        let sweep = &self.venue_sweep;
        let Some((ordinary, algo)) = sweep.ordinary_ns.zip(sweep.algo_ns) else {
            return false;
        };
        let last = ordinary.max(algo);
        ordinary.min(algo) >= started_ns
            && self.halted.contains(SHUTDOWN_HALT)
            && self.session_settled() && self.ledger.missing_fees() == 0
            && sweep.open_algo_orders == Some(0)
            && sweep.algo_checked_ns.is_some_and(|checked| checked >= last)
            && self.recovery.as_ref().is_some_and(|report|
                report.issues.is_empty() && report.started_ns >= last)
    }

    /// Teardown disconnected the private stream. Use the final committed
    /// stop receipt, not the invalidated connection flag, as the exit proof.
    pub fn certified_stop(&self) -> bool {
        self.service_stop.as_ref().is_some_and(|s| s.clean && s.sequence == self.sequence)
            && self.settled_after_sweeps(0)
    }

    /// A crash between Restart and ServiceIdentity must not consume the
    /// only receipt authorizing an executable change. Accept exactly that
    /// one transition, with no intervening record or active trading state.
    pub fn awaiting_identity_after_stop(&self) -> bool {
        self.service_identity.is_none() && self.service_stop.is_none()
            && self.previous_service_stop.as_ref().is_some_and(|stop|
                stop.clean && stop.sequence.checked_add(1) == Some(self.sequence))
            && self.halted.contains(SHUTDOWN_HALT)
            && self.halted.contains("reconciliation_required")
            && !self.halted.contains(WATCHDOG_TAKEOVER_HALT)
            && self.handback_sequence.is_none()
            && !self.position_confirmed && self.recovery.is_none()
            && self.session_settled() && self.ledger.missing_fees() == 0
            && self.model.is_none() && self.control.is_none()
    }

    /// No resting order, unsettled terminal report or pending command.
    pub fn execution_settled(&self) -> bool {
        self.active_order_ids().is_empty()
            && !self.has_unsettled_terminal_reports()
            && self.pending_command_index().ids.is_empty()
    }

    /// Capital-neutral trading wealth of the ledger at `at_ns`: the exact
    /// trading cash, and the position valued at the current Official Mark
    /// (`State::current_official_mark`) received no later than `at_ns`. A
    /// flat ledger needs no Mark. None without a confirmed position, with a
    /// fee still unknown, or without a qualified Mark for an open position.
    pub fn marked_trading_wealth(&self, at_ns: u64) -> Option<MarkedWealth> {
        if !self.position_confirmed || self.ledger.missing_fees() != 0 {
            return None;
        }
        let (trading_cash_18, _) = self.ledger
            .exact_trading_cash_ratio(self.config.contract.money_decimals).ok()?;
        let position = self.ledger.position;
        let mark = if position == 0 {
            None
        } else {
            let mark = self.current_official_mark().filter(|mark| mark.receive_ns <= at_ns)?;
            Some(OperatingMark { price_atoms: mark.price_atoms, receive_ns: mark.receive_ns, residual: mark.residual })
        };
        let marked_position_18 = match &mark {
            None => 0,
            Some(mark) => mark.position_value_18(&self.config.contract, position).ok()?,
        };
        Some(MarkedWealth { position, mark, trading_cash_18, marked_position_18 })
    }
    /// Trading wealth at the economic BBO with the same exact cash in both
    /// coordinates. The Mark and basis are independently optional, so a
    /// missing Mark need not discard an otherwise covered X observation.
    pub fn economic_wealth_at(&self, at_ns: u64) -> Result<Option<EconomicWealth>> {
        use crate::control::{
            interval::Interval,
            reward::{AccountingMark, EconomicPrice, inventory_basis},
        };
        if at_ns < self.clock_ns || !self.position_confirmed || self.ledger.missing_fees() != 0
            || !matches!(self.unallocated_inventory_lots(), Ok([0, 0]))
        {
            return Ok(None);
        }
        let contract = &self.config.contract;
        let position = self.ledger.position;
        let (cash, _) = self.ledger.exact_trading_cash_ratio(contract.money_decimals)?;
        if position == 0 {
            let zero = Interval::point(0.0);
            return EconomicWealth::from_inventory(cash, None, None, zero, Some(zero), Some(zero)).map(Some);
        }
        let Some(bbo) = self.economic_bbo_at(at_ns)? else { return Ok(None) };
        let x = EconomicPrice::from_bbo_atoms(bbo.bid, bbo.ask)?;
        let mark_observation = self.current_official_mark().filter(|mark| mark.receive_ns <= at_ns);
        let mark = mark_observation.map(AccountingMark::from_observation).transpose()?;
        EconomicWealth::from_inventory(
            cash, Some(bbo.receive_ns), mark_observation.map(|mark| mark.receive_ns),
            x.inventory_value(contract, position)?,
            mark.map(|mark| mark.inventory_value(contract, position)).transpose()?,
            mark.map(|mark| inventory_basis(contract, position, Some(x), Some(mark))).transpose()?,
        ).map(Some)
    }

    fn capture_operating_boundary(
        &mut self,
        snapshot: &crate::recovery::Snapshot,
        report: &crate::recovery::Report,
        resuming: bool,
    ) {
        // Continuous operation: a period opens at the first complete
        // reconciliation of a run and closes at the first complete flat cut
        // after the stop was latched (the stop cancels and reduces to zero).
        // A run restarted after a closed period opens the next one. Reports
        // between any two ledger cuts read the ledger, not these bounds.
        let stopping = !resuming && self.halted.contains(SHUTDOWN_HALT);
        let reopening = self.operating_ledger.closing.is_some() && !stopping;
        let opening = self.operating_opening.is_none() || reopening;
        if (!opening && (!stopping || self.operating_ledger.closing.is_some() || snapshot.position != 0))
            || self.adapter_binding.is_none()
            || !snapshot.complete_orders
            || !snapshot.complete_fills
            || !snapshot.complete_cash
            || !report.issues.is_empty()
            || snapshot.position != self.ledger.position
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
        // A cut with a position is valued at the Official Mark (final
        // design §2: M 仅账务、保证金、Funding); a flat cut is the case
        // without a position value.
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
            if reopening {
                let Some(prior) = self.operating_opening.take() else { return };
                self.operating_ledger.reopen(prior);
            }
            self.operating_ledger.start_observed_drawdown(cut_wealth);
            self.operating_opening = boundary;
        } else {
            // The closing cut is flat: every exit fill, fee and Funding of
            // the stop falls inside the period.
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
        for boundary in [
            &mut self.operating_opening,
            &mut self.operating_ledger.closing,
        ].into_iter().flatten() {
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
    /// Bind the record that installed the current model (`model_install`).
    fn bind_model_install(&mut self, event: &Event, sequence: u64, frame_hash: [u8; 32]) {
        if matches!(event, Event::InstallModel { .. } | Event::SwitchModel { .. }) {
            self.model_install = Some(crate::control::model::Watermark {
                sequence, chain_sha256: crate::journal::hex(&frame_hash),
            });
        }
    }
    fn bind_operating_boundary(&mut self, sequence: u64, frame_hash: [u8; 32]) {
        for boundary in [
            &mut self.operating_opening,
            &mut self.operating_ledger.closing,
        ].into_iter().flatten().filter(|boundary| boundary.wal_anchor.is_none())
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
        if !self.execution_settled() {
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

    /// A disputed reduction requires a later complete reconciliation.
    pub fn reduce_reconciliation_required_after(&self) -> Option<u64> {
        let &(_, refused_ns, _) = self.last_reduce_refusal.as_ref()?;
        self.recovery.as_ref().is_none_or(|report| {
            !report.issues.is_empty() || report.started_ns <= refused_ns
        }).then_some(refused_ns)
    }

    /// The one reduce-only order the verified capabilities allow right now,
    /// with its quantity in atoms, or the reason none can be sent.
    fn exit_reduce(&self, now: u64) -> std::result::Result<(Action, i64), &'static str> {
        if !self.position_confirmed {
            return Err("position_unconfirmed");
        }
        if self.halted.contains(REDUCE_REFUSED_HALT) {
            return Err(REDUCE_REFUSED_HALT);
        }
        if self.reduce_reconciliation_required_after().is_some() {
            return Err("reduce_refusal_requires_complete_reconciliation");
        }
        if self
            .pending_commands()
            .any(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
        {
            return Err("reduce_in_flight");
        }
        let position = self.ledger.position;
        let side = -position.signum();
        if self.has_unsettled_terminal_reports() {
            return Err("terminal_execution_unreconciled");
        }
        let obligations = self.execution_obligations().map_err(|_| "execution_obligations_unknown")?;
        let obligations = obligations.values()
            .map(|order| Ok((i64::from(order.side), i64::try_from(order.size).map_err(|_| "execution_quantity_overflow")?)))
            .collect::<std::result::Result<Vec<_>, &'static str>>()?;
        let available = disposal_available(position, obligations)?;
        crate::control::terminal::reduce_for_available(
            &self.config.contract, side as i8, available, || self.reduce_touch(now, side),
        )
    }
    fn reduce_touch(&self, now: u64, side: i64) -> crate::control::terminal::ReduceTouch {
        use crate::control::terminal::ReduceTouch;
        if self.book.invalid.is_some()
            || self
                .system_health
                .as_ref()
                .is_some_and(|h| !h.book.is_usable(now))
        {
            return ReduceTouch::UnusableBook;
        }
        let touch = if side < 0 {
            self.book.bids.last_key_value()
        } else {
            self.book.asks.first_key_value()
        };
        touch.map_or(ReduceTouch::EmptySide, |(&price, _)| ReduceTouch::PriceAtoms(price))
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
        for (order_id, managed) in self.active_orders() {
            if managed.order.pending != Pending::None {
                continue;
            }
            commands.push(Command {
                id,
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
    // Share the same durable trigger with valuation. Publication expiry,
    // Funding and inventory age never grant authority to take liquidity.
    fn exit_tier(&self) -> ExitTier {
        self.halted.iter().filter(|r| r.as_str() != "reconciliation_required")
            .map(|reason| if self.reduce_halts.contains(reason) { ExitTier::Reduce } else { ExitTier::of(reason) })
            .max().unwrap_or_default()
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
        let reasons: Vec<String> = self
            .halted
            .iter()
            .filter(|r| r.as_str() != "reconciliation_required")
            .cloned()
            .collect();
        if reasons.is_empty() {
            return Ok(None);
        }
        let tier = self.exit_tier();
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
    fn restore_runtime_indexes(&self) {
        self.pending_command_index();
        self.active_order_ids();
        self.unsettled_terminal_ids();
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
                let next = self.own_displayed_contribution(id)
                    .and_then(|next| Ok((next, self.own_certain_contribution(id)?)));
                let updated = next.and_then(|(next, certain)| index.replace(id, next, certain)).map(|_| index);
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

    /// Unknown delivery never enters a non-delivery cell. The control
    /// inputs consume only the handoff counts, never reason strings.
    pub fn peer_delivery_metrics(&self)->serde_json::Value {
        serde_json::json!({
            "state_version": STATE_VERSION,
            "operations": ["post","cancel","amend"],
            "outcomes": ["not_sent","sent"],
            "by_first_second_outcome": self.delivery.paired.each_ref().map(|r|r.each_ref().map(|v|{
                let sent = v.iter().flatten().count();
                [v.len()-sent,sent]
            })),
            "protection_ns": self.delivery.protection_ns,
            "protection_observations": self.delivery.protection.len(),
            "single_observations": self.delivery.single.each_ref().map(|v|v.len()),
            "not_sent_reasons": self.pair_withdrawals,
        })
    }

    fn remove_pending_command(&mut self, id: u64) {
        // A missing response is not a failed transport observation.
        if let Some(i) = self.commands.get(&id)
            && i.has_retired_send_state() && i.is_ordinary()
            && i.prepared_working_cut.as_ref().is_some_and(|c| c.peer.is_none())
            && i.attempted_ns.is_some()
            && (i.sent_ns.is_some() || i.receipt.as_ref().is_some_and(|r|r.evidence.starts_with("not-sent:")))
        {
            Delivery::record(&mut Arc::make_mut(&mut self.delivery).single[delivery_op(i)],
                i.sent_ns.map(|t|t.saturating_sub(i.created_ns)));
        }
        // Resolve only the exact prepared peer. A local non-write is
        // evidence about dispatch, never a negative venue response.
        // Retirement consumes the peer link exactly once.
        if let Some(next) = self.commands.get(&id)
            && next.has_retired_send_state()
            && let Some(peer) = next.prepared_working_cut.as_ref().and_then(|c| c.peer)
            && next.is_ordinary()
            && let Some(first) = self.commands.get(&peer)
            && let Some(first_sent)=first.sent_ns
            && next.sent_ns.is_none_or(|sent| (sent,id)>(first_sent,peer))
            && first.decision_sequence == next.decision_sequence
            && first.decision_certificate == next.decision_certificate
            && (next.sent_ns.is_some() || next.status == CommandStatus::Abandoned
                || next.receipt.as_ref().is_some_and(|r| r.evidence.starts_with("not-sent:")))
        {
            if next.sent_ns.is_none() {
                let reason=next.resolved_evidence.as_deref().unwrap_or_default();
                let cause=if first.status == CommandStatus::Rejected { "peer_rejected" }
                    else if matches!(first.command.action, Action::Post { .. })
                        && first.receipt.as_ref().is_some_and(|r|r.filled>0) { "peer_fill_observed" }
                    else if reason.contains("book epoch") { "book_changed" }
                    else if reason.contains("rate limit") || reason.contains("quota") { "request_quota" }
                    else if reason.contains("model") || reason.contains("publication") { "model_or_publication" }
                    else if reason.contains("margin") || reason.contains("equity") || reason.contains("funded") { "funding" }
                    else if reason.contains("inventory") || reason.contains("position") { "inventory" }
                    else if reason.contains("working generation") || reason.contains("sibling") { "working_change" }
                    else if reason.contains("WAL") { "wal" }
                    else if reason.contains("expired") || reason.contains("deadline") || reason.contains("window") { "deadline" }
                    else if reason.contains("ws-fapi") { "transport" }
                    else if next.attempted_ns.is_none() { "unclassified_before_attempt" }
                    else { "unclassified_after_attempt" };
                let count=self.pair_withdrawals.entry(cause.to_owned()).or_default();
                *count=count.saturating_add(1);
            }
            Delivery::record(&mut Arc::make_mut(&mut self.delivery).paired[delivery_op(first)][delivery_op(next)],
                next.sent_ns.map(|t| t.saturating_sub(first.created_ns)));
        }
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
    /// state derived from the committed facts, once (final design §6.1
    /// `core.update_once`, §7: 事件解码/事实只处理一次).
    fn apply_committed(&mut self, event: &Event) -> Result<()> {
        self.execution.retired = false;
        self.surface.retired = false;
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
        let advanced = public_frame.filter(|(frame, _, before)|
            self.source_sequences.get(&frame.source).map(|(sequence, _)| *sequence) != *before);
        self.derive_committed(advanced.is_some())?;
        // Replaces the per-frame HealthSystem record: a pure function of this
        // event and the committed state after its derivation (it reads the
        // covariates' coverage), so replay derives it.
        if let Some((frame, applied_ns, _)) = advanced
            && let Some(health) = crate::health::after_public_frame(self, &frame.source, frame.receive_ns, applied_ns)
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
                    crate::input::Fact::Fill { .. } | crate::input::Fact::ForcedFill { .. } => (cash, trades + 1),
                    _ => (cash, trades),
                }),
            _ => (0, 0),
        };
        if cash_rows != 0 { self.ledger.prepare_cash_frame(cash_rows)?; }
        if trade_rows != 0 { self.ledger.prepare_trade_frame(trade_rows)?; }
        // Capture the first actual answer, whether the private terminal
        // or the REST response wins the race. A later revision cannot
        // supply another observation. History and local withdrawals have
        // no command receive clock.
        let protection = match event {
            Event::ReceiptObserved { .. } => true,
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) =>
                frame.source == "private/ORDER_TRADE_UPDATE",
            _ => false,
        }.then(|| self.pending_commands().find_map(|(id, intent)| {
            if intent.origin != CommandOrigin::Protective
                || !matches!(intent.command.action, Action::Cancel { .. })
                || intent.status != CommandStatus::Attempted { return None; }
            let received = crate::learning::command_result_receive_ns(event, id)?;
            let sent = intent.sent_ns?;
            (received >= sent && sent >= intent.created_ns && received > intent.created_ns)
                .then(|| (id, received - intent.created_ns))
        })).flatten();
        self.apply_scoped(event, false)?;
        if let Some((id, delay)) = protection
            && let Some(intent) = self.commands.get(&id)
            && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
            && let Some(receipt) = &intent.receipt
        {
            let cancelled = receipt.outcome == ReceiptOutcome::Accepted && receipt.terminal
                && receipt.filled < receipt.total;
            Arc::make_mut(&mut self.delivery).observe_protection(cancelled.then_some(delay));
        }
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
    /// latched maintenance and exit coverage (final design
    /// §4.3, §6.5), the execution belief over the authoritative order and
    /// command facts (§6) and the market covariates (§5). Each follows its
    /// own inputs and is recomputed only when they changed.
    fn derive_committed(&mut self, public_advanced: bool) -> Result<()> {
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
                self.position_margin(&m, notional, &ExitDepth::default())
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
        // Event validation can read the cut before applying its mutations.
        self.invalidate_decision_inputs();
        // The execution belief follows the authoritative order and command
        // facts within the same transaction (final design §5).
        if self.model.is_some() {
            self.refresh_execution(public_advanced)?;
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
                    let valid = o.native_sequence.is_some() && cursor.prints_continuous();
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
                Fact::ForcedFill { trade } => {
                    let reason = trade.forced_close_reason.as_ref().ok_or("forced execution lacks its cause")?;
                    if !matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE" | "private/history")
                        || trade.native_trade_id.is_none()
                        || trade.execution_ms.is_none_or(|time| time == 0)
                        || trade.managed_order_id.is_some() || trade.managed_order_generation.is_some()
                        || self.ledger.lookup_trade(trade.id)?.is_some_and(|prior| prior.managed_order_id.is_some())
                    {
                        return Err("invalid authoritative forced execution".into());
                    }
                    let delta = book_execution(&mut self.ledger, &mut self.config, trade.clone())?;
                    self.halted.insert(reason.clone());
                    self.halted.insert("account_refresh_required".into());
                    self.position_confirmed = false;
                    self.health = None;
                    self.safety.health = None;
                    self.last_decision = None;
                    if delta != 0 && self.model.is_some() {
                        self.apply_scoped(&Event::ModelFault {
                            reason: "exchange-initiated fill outside the reference execution law".into(),
                        }, joint_frame)?;
                    }
                    continue;
                }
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
                } => {
                    if frame.source == "private/history"
                        && self.ledger.lookup_cash(id)? == Some((*delta, *residual, *capital))
                    {
                        // The historical row still supplies the native income
                        // time to the observer. The ledger already has its cash.
                        continue;
                    }
                    Event::Cash {
                        id: id.clone(),
                        delta: *delta,
                        residual: *residual,
                        capital: *capital,
                    }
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
                    "identified public trade history gap; the market memory is re-formed on recovery"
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
    pub(crate) fn validate_estimator_boundary(&self) -> Result<()> {
        let settled = self.certified_stop();
        if self.execution.retired != settled || self.surface.retired != settled
            || (settled && (self.model.is_some() || self.control.is_some()
                || self.market.is_some() || self.last_decision.is_some()
                || self.replacement_market.is_some() || self.carried_memory.is_some()
                || self.model_install.is_some() || self.model_cuts_verified || self.control_cuts_verified
                || self.market_cut_receipt.is_some() || self.previous_market_cut_receipt.is_some()))
        {
            return Err("checkpoint estimator payload disagrees with the settlement boundary".into());
        }
        Ok(())
    }

    /// Only after execution settles. Retain command certificates, ledger,
    /// exposure, identity high-water marks and protective obligations.
    fn retire_quote_state(&mut self) {
        self.quote_seed = [None; 2];
        if let Some(origin) = &mut self.learning_origin {
            origin.awaiting_retirement = false;
        }
        self.execution = Default::default();
        self.execution_inputs = None;
        self.market_inputs = None;
        self.calibration_index_budget = None;
        self.market_cut_receipt = None;
        self.previous_market_cut_receipt = None;
        self.control_withdrawn_through_ns = None;
        self.model = None;
        self.model_install = None;
        self.model_cuts_verified = false;
        self.model_since_ns = None;
        self.model_fault = None;
        self.model_unavailable = None;
        self.replacement_market = None;
        self.market = None;
        self.carried_memory = None;
        self.control = None;
        self.control_cuts_verified = false;
        self.last_decision = None;
        self.delivery = Default::default();
        self.pair_withdrawals.clear();
        self.surface = Default::default();
        self.public_trade_bridge.restart(self.sequence.saturating_add(1));
    }

    fn apply_scoped(&mut self, event: &Event, joint_frame: bool) -> Result<()> {
        self.invalidate_decision_inputs();
        if !matches!(event, Event::Restart | Event::AuthorizeHandback { .. }) {
            self.service_stop = None;
        }
        match event {
            Event::Initialize { .. } => return Err("duplicate core initialization".into()),
            Event::StreamRoundTrip { ns, .. } => {
                if *ns == 0 { return Err("zero stream round trip".into()); }
            }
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
                crate::service::begin(&mut self.services, &mut self.requests, attempt, generation)?;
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
                let expected = if *algo {
                    crate::service::Kind::CancelAllAlgoOrders
                } else {
                    crate::service::Kind::CancelAllOrders
                };
                if !self.services.get(id).is_some_and(|service|
                    service.attempt.kind == expected && service.attempt.now_ns <= *now_ns)
                {
                    return Err("venue cancellation does not match its attempt or clock".into());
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
            Event::WsAccountAnswered { id, evidence_hash, sent_ns, receive_ns, timeout_ns } => {
                let attempt = &self.services.get(id).ok_or("unknown WS account read")?.attempt;
                if attempt.kind != crate::service::Kind::WsAccountRead
                    || *sent_ns < attempt.now_ns || receive_ns <= sent_ns
                    || receive_ns.checked_sub(attempt.now_ns).is_none_or(|elapsed| elapsed >= *timeout_ns)
                {
                    return Err("invalid WS account response clock".into());
                }
                crate::service::finish(&mut self.services, &mut self.requests, *id, Some(evidence_hash.as_str()))?;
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
                self.model_install = None;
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
                self.requests.reconfigure(*version, limits, command_costs)?;
                self.health = None;
                self.safety.health = None;
            }
            Event::Reconciliation(snapshot) | Event::ResumeReconciliation(snapshot) => {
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
                if report.issues.is_empty() && self.position_confirmed
                    && !self.halted.contains(REDUCE_REFUSED_HALT)
                    && self.last_reduce_refusal.as_ref().is_some_and(|&(old, at, _)| {
                        old != self.ledger.position && report.started_ns > at
                    })
                {
                    // A newly confirmed position is a different basis for sizing.
                    self.last_reduce_refusal = None;
                }
                if report.issues.is_empty() && self.position_confirmed && self.handback_sequence.take().is_some() {
                    for reason in [WATCHDOG_TAKEOVER_HALT, SHUTDOWN_HALT, "driver_failure"] {
                        self.halted.remove(reason);
                        self.reduce_halts.remove(reason);
                    }
                    if self.halted.is_empty() { self.safety.emergency_reason = None; }
                }
                self.capture_operating_boundary(snapshot, &report, matches!(event, Event::ResumeReconciliation(_)));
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
                // Clearing this halt on complete reconciliation starts a new
                // reduction proof, independent of the prior refused action.
                if reason == REDUCE_REFUSED_HALT {
                    self.last_reduce_refusal = None;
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
                // The fault is the model's: `check_model_available` refuses
                // every economic decision until the epoch is retired and a
                // model is formed again. It is no account or protection
                // fact, so it latches no halt: protection, reductions and
                // the deadman stay on their own evidence.
                self.model_fault = Some(reason.clone());
                self.last_decision = None;
                self.safety.health = None;
            }
            Event::MarketRecovered { now_ns } => {
                self.clock(*now_ns)?;
                if self.awaiting_previous_model_retirement() {
                    return Err("a previous run's model cannot recover during warmup".into());
                }
                let model = self.model.clone().ok_or("market recovery without a model")?;
                if self.model_unavailable.is_none() {
                    return Err("market recovery without an outage".into());
                }
                // A genuine recovery establishes a fresh observation origin.
                self.public_trade_bridge.restart(self.sequence.saturating_add(1));
                let market = MarketState::new(&model, model.sha256()?, *now_ns)?;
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
                self.protection_reason = Some(format!("model outage: {reason}"));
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
                frame.validate()?;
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
                    || (value.endpoint != "/fapi/v1/exchangeInfo"
                        && (!value.rate_limits.is_empty() || value.max_open_orders.is_some()))
                    || (value.endpoint == "/fapi/v1/exchangeInfo"
                        && value.max_open_orders.is_none_or(|limit| limit == 0))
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
                self.observe_trading_loss(OperatingMark {
                    price_atoms: mark.price_atoms, receive_ns: mark.receive_ns, residual: mark.residual,
                })?;
                // Not account evidence: the account health stays and is
                // judged at this mark (`marked`), and so is the safety
                // interlock's view of it, as an account health at this mark
                // would be. Without the account health it rests on, the
                // interlock's view goes.
                if self.safety.health.is_some() {
                    if let Some(h) = self.health.clone() {
                        self.safety.health = Some(self.safety_health(&h)?);
                        if self.safety.check_margin().is_err() {
                            self.halted.insert(MARGIN_COVERAGE_HALT.into());
                        }
                    } else {
                        self.safety.health = None;
                    }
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
                // Every accepted print goes into the same bounded suffix.
                // Alternative kernels require their own decay and marks.
                self.public_trade_bridge.record(self.sequence, trade);
                let units = *self.config.contract.units();
                let price_ticks = (trade.price % units.tick == 0).then(|| trade.price / units.tick);
                let ordinary = trade.normal_quantity
                    .filter(|q| q % units.lot == 0)
                    .map(|q| q / units.lot);
                if let (Some(lots), Some(px)) = (ordinary, price_ticks)
                    && matches!(trade.side, -1 | 1)
                {
                    let ordered = self.market_inputs.as_ref()
                        .filter(|m| m.book.receive_ns == self.surface.current_ns())
                        .and(self.execution.depth_ms).zip(self.execution.continuous_prints.map(|(_,t)| t))
                        .is_some_and(|(depth,print)| depth < print);
                    self.surface.print(trade.receive_ns, usize::from(trade.side > 0),
                        px, lots, ordered);
                } else {
                    self.surface.interrupt("print");
                }
                if ordinary != Some(0) && let Some(ms) = self.execution.print_ms {
                    for (side, through) in self.service_through_ms.iter_mut().enumerate() {
                        if !matches!(trade.side, -1 | 1) || side == usize::from(trade.side > 0) {
                            *through = (*through).max(Some(ms));
                        }
                    }
                }
                self.last_public_trade = Some(trade.clone());
                // Its ordinary (non-RPI) lots serve the same-price queue
                // ahead of an own resting order, in the depth window its
                // exchange time puts it in (final design §6). The total
                // quantity is never taken for them.
                {
                    if let Some(px) = price_ticks && ordinary != Some(0) {
                        // The allocation law in force at the print and the
                        // resting side's best then (`ExecutionBelief::observe_trade`).
                        let installed = self.model.as_ref().filter(|_| self.model_unavailable.is_none());
                        let service = installed.map(|model| &model.execution.service);
                        // A newer native touch can precede this print even
                        // when the corresponding depth has not arrived.
                        // Never infer within-millisecond matching order.
                        let precedes_print = self.public_sources.get(crate::input::PublicStream::BookTicker.source())
                            .filter(|top| top.native_sequence.is_some_and(|id| id > self.book.sequence))
                            .and_then(|top| top.last.as_ref()?.transaction_ms)
                            .filter(|&ms| self.execution.print_ms.is_some_and(|print| ms < print)
                                && self.execution.depth_ms.is_some_and(|depth| depth <= ms))
                            .is_some();
                        let prior_top = if precedes_print {
                            self.economic_bbo_at(trade.receive_ns)?
                        } else { None };
                        let resting_best = if let Some(top) = prior_top {
                            Some(if trade.side > 0 { top.ask } else { top.bid })
                        } else if trade.side > 0 {
                            self.book.asks.first_key_value().map(|(price, _)| *price)
                        } else {
                            self.book.bids.last_key_value().map(|(price, _)| *price)
                        }.filter(|price| price % units.tick == 0).map(|price| price / units.tick);
                        self.execution.observe_trade(
                            trade.side, px,
                            ordinary, trade.trade_ids,
                            service, resting_best,
                            installed.and_then(|model| model.queue_filter_budget),
                        )?;
                    }
                }
                // The aggregate trade is an observed public event of the
                // installed market law.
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
                self.surface.interrupt("book");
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
                // A release can spend time in flight after its authenticated
                // learner cut. A new trade gap invalidates that handoff.
                if self.has_model_input_gap() {
                    return Err("market installation requires continuous aggregate trade history".into());
                }
                // A planned basis replacement is a single authenticated WAL
                // transition. No retirement is visible if reconstruction,
                // catch-up, settlement or chain verification fails.
                let replacing = self.model.is_some();
                if let Some(previous) = self.model.as_deref() {
                    self.check_model_retirement(*now_ns)?;
                    if !*cuts_verified || !self.model_cuts_verified()
                        || !self.session_settled() || self.ledger.missing_fees() != 0
                        || self.maker_write_in_flight() || self.model_unavailable.is_some()
                        || self.market.as_ref().is_none_or(|m| m.degraded.is_some())
                        || self.carried_memory.is_some()
                        || model.market.shares_memory_basis(&previous.market)
                        || !model.covers_model_evidence(previous)
                        || (previous.market.qualification.is_some() && model.market.qualification.is_none())
                    {
                        return Err("market basis replacement requires a healthy settled epoch and current evidence".into());
                    }
                    let stays = &model.market.conditional_exposure;
                    if !stays.complete || stays.points.is_empty() || stays.covered_seconds <= 0. {
                        return Err("market basis replacement lacks covered conditional exposure".into());
                    }
                    let bound = model.market.prehistory_cut.as_ref()
                        .ok_or("market basis replacement lacks reconstruction evidence")?;
                    if bound.assumption_parameters_sha256 != model.market.parameters_sha256
                        || !bound.through.covers(model.market.evidence_cut())
                        || bound.formed_from_ns > *now_ns
                        || model.market.memory_initialization.as_ref().is_some_and(|m| m.through != bound.through)
                        || !memory_cut.is_some_and(|cut| self.public_trade_bridge.covers(cut))
                    {
                        return Err("market basis replacement requires a covered initialization cut".into());
                    }
                }
                if self.model_fault.is_some() {
                    return Err("model installation while a model fault is latched".into());
                }
                if let Some(expected) = &self.replacement_market
                    && !expected.covers(&model.market)?
                {
                    return Err("model installation does not match the recorded replacement market".into());
                }
                // A strictly newer fit may supersede the retired target only
                // with a fresh reconstruction and a replayable trade bridge.
                if let Some(expected) = &self.replacement_market
                    && expected.changes_basis(&model.market)?
                    && !(model.market.prehistory_cut.as_ref().is_some_and(|bound|
                        bound.formed_from_ns <= *now_ns && bound.through.covers(&model.market.trained_through))
                        && memory_cut.is_some_and(|cut| self.public_trade_bridge.covers(cut)))
                {
                    return Err("market memory reconstruction does not match the installation cut".into());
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
                    market.omitted_prehistory_from_ns = carried.omitted_prehistory_from_ns;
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
                    formed_ns = model.market.prehistory_cut.as_ref()
                        .filter(|bound| bound.formed_from_ns <= initial.formed_ns)
                        .map_or(initial.formed_ns, |bound| bound.formed_from_ns);
                    // The reconstruction is exact from its first retained
                    // trade; history before the cut starts at its mean.
                    market.omitted_prehistory_from_ns = model.market.prehistory_cut.as_ref()
                        .map(|cut| cut.formed_from_ns.min(initial.formed_ns));
                } else if let Some(bound) = model.market.prehistory_cut.as_ref()
                    && bound.formed_from_ns <= *now_ns
                    && let Some((_, later)) = memory_cut.and_then(|cut| self.public_trade_bridge.since(cut))
                {
                    // No recoverable history before the cut: the observed
                    // memory starts from rest there, the trades applied since
                    // excite it, and the omitted prehistory starts at its
                    // stationary conditional mean (`MarketState::
                    // omitted_prehistory_from_ns`).
                    market.memory = crate::joint::hawkes::Memory::empty(
                        &model.market.parameters,
                        model.model_time(bound.formed_from_ns)?,
                    )?;
                    for trade in later {
                        market.observe_trade(&model.market, trade, lot)?;
                    }
                    market.advance(&model.market, *now_ns)?;
                    formed_ns = bound.formed_from_ns;
                    market.omitted_prehistory_from_ns = Some(bound.formed_from_ns);
                }
                if replacing {
                    model.market.prehistory_cut_at(Some(formed_ns), *now_ns)?;
                    // MarketState::new starts degraded until the first book.
                    // Form features and the stationary prefix on the new
                    // basis before replacing the currently usable memory.
                    if self.book.invalid.is_some() || self.has_depth_gap() {
                        return Err("replacement requires continuous book and trade coverage".into());
                    }
                    let own = self.own_displayed_index()?;
                    market.observe_book(&model.market, &self.book, &own.totals, &own.certain)?;
                    if market.degraded.is_some() || market.features.is_none() {
                        return Err("replacement memory lacks identified features after catch-up".into());
                    }
                    // A path opened under the old observation basis cannot
                    // mature on the new one. Await a genuinely new book.
                    self.surface.interrupt("model");
                    self.market_inputs = None;
                }
                self.model_epoch = self
                    .model_epoch
                    .checked_add(1)
                    .ok_or("model epoch overflow")?;
                if let Some(origin) = &mut self.learning_origin {
                    origin.awaiting_retirement = false;
                }
                self.model = Some(model);
                self.model_cuts_verified = *cuts_verified;
                self.market = Some(Arc::new(market));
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
                let model = self.model.as_deref().ok_or("control snapshot without an installed model")?;
                self.check_control_memory(model, snapshot, *now_ns)?;
                self.check_inventory_funding(snapshot, *now_ns)?;
                self.check_control_publication_order(snapshot, *now_ns)?;
                if let Some(installed) = &self.control {
                    let publication_time = snapshot.published_at_ns;
                    let installed_time = installed.published_at_ns;
                    let advances_cut = snapshot.evidence_through.sequence
                        > installed.evidence_through.sequence;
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
                self.control_withdrawn_through_ns = Some(installed.published_at_ns);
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
                    self.check_control_memory(model, snapshot, *now_ns)?;
                    self.check_inventory_funding(snapshot, *now_ns)?;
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
                self.public_trade_bridge.restart(self.sequence.saturating_add(1));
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
                if self.awaiting_previous_model_retirement() {
                    if replacement_market.is_some() {
                        return Err("previous run cannot designate a replacement market".into());
                    }
                    // The live host has already assigned this run's budget.
                    let budget = self.calibration_index_budget;
                    self.retire_quote_state();
                    self.calibration_index_budget = budget;
                }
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
                            omitted_prehistory_from_ns: market.omitted_prehistory_from_ns,
                        })
                    }
                    _ => None,
                };
                self.model = None;
                self.model_install = None;
                self.model_cuts_verified = false;
                self.market = None;
                self.control = None;
                self.control_cuts_verified = false;
                self.model_since_ns = None;
                self.last_decision = None;
                self.model_fault = None;
                // A planned parameter change is not a missing trade. Keep
                // its suffix only if the outgoing memory was continuous.
                if replacement_market.is_none() || self.carried_memory.is_none() {
                    self.public_trade_bridge.restart(self.sequence.saturating_add(1));
                }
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
                        self.protection_reason = Some("feedback lifetime changed".into());
                        self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
                    }
                    self.last_decision = None;
                    self.feedback_cancel_ttl_ns = *cancel_ttl_ns;
                }
            }
            Event::ProtectiveCancelRequested {
                reason, cancel_ttl_ns, now_ns,
            } => {
                if *cancel_ttl_ns != self.feedback_cancel_ttl_ns {
                    return Err("protective cancel lifetime differs from feedback policy".into());
                }
                now_ns
                    .checked_add(*cancel_ttl_ns)
                    .ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                self.last_decision = None;
                self.protection_reason = reason.clone();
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
            Event::AuthorizeHandback { promoted_sequence } => {
                if !self.certified_stop() || *promoted_sequence == 0 || !self.halted.contains(WATCHDOG_TAKEOVER_HALT)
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
                    || h.reserved_orders.is_some_and(|proof| {
                        proof.amount > h.equity - h.free_margin
                            || self.confirmed_order_margin(proof.amount) != Some(proof)
                    })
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
                if let Some(cut) = h.isolated_account
                    && h.position_equity != Some(cut.position_equity()?[0])
                {
                    return Err("isolated equity disagrees with its account cut".into());
                }
                self.safety.tick(h.observed_ns / 1_000_000)?;
                self.observe_trading_loss(OperatingMark {
                    price_atoms: h.mark_price, receive_ns: h.observed_ns, residual: None,
                })?;
                // No official mark can be newer than this health (the clock
                // is monotonic), so this is the health at its own mark.
                self.health = Some(h.clone());
                self.safety.health = Some(self.safety_health(h)?);
                // Account facts are evidence. A breached margin
                // requirement latches a reduce-tier halt; rejecting the facts
                // would stop the service with the position still open.
                if self.safety.check_margin().is_err() {
                    self.halted.insert(MARGIN_COVERAGE_HALT.into());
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
                origin,plan,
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
                if !matches!(origin,CommandOrigin::CrossedBook|CommandOrigin::Protective) {
                    return Err("invalid standalone protection origin".into());
                }
                self.prepare(plan,*now_ns,*expires_ns,*origin,self.last_decision.as_ref().map(|d|d.sequence))?;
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
                let expected_exit = self.exit_plan(*now_ns, first)?;
                let (expected, derived) = expected_exit.ok_or("no emergency is latched")?;
                if expected != *exit || derived != *plan {
                    return Err("safe-exit plan differs from the kernel derivation".into());
                }
                self.prepare(plan,*now_ns,*expires_ns,CommandOrigin::SafeExit,self.last_decision.as_ref().map(|d|d.sequence))?;
                self.last_decision = None;
            }
            Event::RequestCounters { time, counters } => {
                self.requests.budget.reconcile(*time, counters)?
            }
            Event::RequestObserved { time, used, request } => {
                self.requests.budget.observe(*time, used, request.as_deref())?
            }
            Event::VolumeProgress(progress) => {
                if progress.as_ref().is_some_and(|p| !p.matches_close(self)) {
                    return Err("volume progress does not match the reconciled closing cut".into());
                }
                Arc::make_mut(&mut self.config).volume_progress = progress.clone();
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
            Event::WithdrawUnsent { command_id, now_ns, check_command_evidence, delivery_timeout_ns } => {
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
                let reason = if let Some(timeout) = delivery_timeout_ns {
                    if !intent.no_delivery_window(*now_ns, *timeout) {
                        return Err("invalid delivery deadline withdrawal".into());
                    }
                    format!("delivery window exhausted before Attempt: expires_ns={} now_ns={now_ns} timeout_ns={timeout}", intent.expires_ns)
                } else {
                    eligibility.err().unwrap_or_else(|| "withdrawn by protective scheduling".into())
                };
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
                    Action::Post { .. } | Action::Amend { .. } => self.check_maker_send(&intent, *now_ns)?,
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
                let (kind, purpose) = intent.cost_kind();
                let serial = self.requests.begin_command_attempt(
                    *command_id,
                    kind,
                    *accounting_time,
                    purpose,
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
                if receipt.effective_ms == Some(0) || receipt.placed_ms == Some(0) {
                    return Err("receipt contains a zero venue clock".into());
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
                        || prior.terminal && receipt.filled != prior.filled
                        // The private NEW event (with its effective time) and
                        // the REST acknowledgement (without one) arrive in
                        // either order; two stated times must agree.
                        || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                        || prior.placed_ms.zip(receipt.placed_ms).is_some_and(|(a, b)| a != b)
                        || expected_generation.is_some_and(|generation| generation <= key.generation)
                        || expected_generation.unwrap_or(key.generation) > order.generation
                        // A later amendment has already advanced this order.
                        // Historical private evidence can only supply its clock.
                        || (expected_generation.unwrap_or(key.generation) < order.generation
                            && (receipt.filled != prior.filled || receipt.effective_ms.is_none()
                                || receipt.placed_ms != prior.placed_ms))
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
                let order = self.orders.get(&id).ok_or("receipt order absent")?;
                let booked_filled = order.order.filled;
                // A deferred receipt is already evidence for generation
                // timing. Validate the durable action before retaining it.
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
                } else if receipt.outcome == ReceiptOutcome::AmendCancelled {
                    if !matches!(intent.command.action, Action::Amend { .. })
                        || !receipt.terminal || receipt.total != order.order.total
                    {
                        return Err("invalid amendment cancellation evidence".into());
                    }
                } else if receipt.filled > booked_filled
                    && (!matches!(intent.command.action, Action::Amend { .. } | Action::Cancel { .. })
                        || receipt.terminal && matches!(intent.command.action, Action::Cancel { .. })
                        || receipt.total != order.order.total)
                {
                    return Err("rejection cannot establish these pending executions".into());
                }
                if receipt.terminal && receipt.filled < booked_filled {
                    return Err("terminal cumulative quantity below booked fills".into());
                }
                if let Some(prior) = &intent.receipt
                    && (prior.command_id != receipt.command_id
                        || prior.outcome != receipt.outcome
                        || prior.total != receipt.total
                        || prior.terminal && (!receipt.terminal || prior.filled != receipt.filled)
                        || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                        || prior.placed_ms.zip(receipt.placed_ms).is_some_and(|(a, b)| a != b)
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
                if receipt.outcome == ReceiptOutcome::Accepted {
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
                    self.last_reduce_refusal = None;
                }
                item.resolved_evidence = Some(receipt.evidence.clone());
                item.receipt = Some(receipt.clone());
                self.remove_pending_command(receipt.command_id);
                self.requests.budget.resolve(
                    &format!("core/{}", receipt.command_id),
                    intent
                        .request_serial
                        .ok_or("missing receipt request serial")?,
                )?;
                if matches!(intent.command.action, Action::Reduce { .. })
                    && receipt.outcome == ReceiptOutcome::Rejected
                    && matches!(receipt.rejection_rule.as_deref(),
                        Some("binance:-2022" | "binance:-2024" | "binance:-4118"))
                {
                    // This refusal makes the current reduction basis uncertain.
                    // Reconcile the position and obligations before the next
                    // attempt. Repeated refusals latch cancel-only protection.
                    self.position_confirmed = false;
                    self.health = None;
                    let repeated_after_reconciliation =
                        self.last_reduce_refusal.as_ref().is_some_and(|(position, at, action)| {
                            *position == self.ledger.position && action == &intent.command.action
                                && self.recovery.as_ref().is_some_and(|report| {
                                    report.issues.is_empty() && report.started_ns > *at
                                        && intent.attempted_ns.is_some_and(|sent| report.completed_ns <= sent)
                                })
                        });
                    self.last_reduce_refusal = Some((self.ledger.position, self.clock_ns, intent.command.action.clone()));
                    if repeated_after_reconciliation {
                        self.halted.insert(REDUCE_REFUSED_HALT.into());
                        self.safety.health = None;
                        self.safety.emergency_reason = Some(REDUCE_REFUSED_HALT.into());
                    }
                }
                // The account health stays: risk checks compare its free
                // margin with every known obligation. Only matching
                // reconciled generations can offset prepaid principal.
                // Fills in the receipt were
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
                // Amendments preserve the native order and its cumulative
                // filled quantity. Generation evidence controls FIFO attribution
                // only. Waiting for it here deadlocks an ACK that itself
                // supplies the effect time needed to identify the generation.
                let prior = self.ledger.lookup_trade(trade.id)?;
                if prior.is_none() && order.order.terminal && order.order.pending == Pending::None {
                    return Err("new execution contradicts settled terminal quantity".into());
                }
                let known_generation = prior.as_ref().and_then(|old| old.managed_order_generation);
                let attribution = booked.managed_order_generation;
                let fee_completed = prior.as_ref().is_some_and(|old| old.fee.is_none() && booked.fee.is_some());
                drop(prior);
                let booked_delta = book_execution(&mut self.ledger, &mut self.config, booked)?;
                let position_delta = order.order.fill(trade.id, trade.quantity)?;
                if booked_delta != position_delta {
                    return Err("ledger and order fill identity disagree".into());
                }
                if let Some(generation) = attribution && known_generation.is_none() {
                    self.execution.reached(OrderKey { id: *order_id, generation }, trade)?;
                    self.execution_inputs = None;
                }
                if booked_delta == 0 {
                    // Repeated history and private reports must not retire
                    // fresh account evidence unless the fee changed cash.
                    if fee_completed {
                        self.health = None;
                        self.safety.health = None;
                    }
                    return Ok(());
                }
                if attribution != Some(order.generation) {
                    self.position_confirmed = false;
                    self.halted.insert("account_refresh_required".into());
                }
                order.order.close_if_filled();
                self.refresh_order_indexes(*order_id);
                self.health = None;
                self.safety.health = None;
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
                    self.apply_scoped(&Event::Receipt(receipt), joint_frame)?;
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
            Event::BeginWarmup => {
                if self.service_identity.is_none() || self.position_confirmed
                    || self.recovery.is_some() || !self.halted.contains("reconciliation_required")
                    || (self.model.is_some() && self.model_fault.is_none() && self.model_unavailable.is_none())
                {
                    return Err("warmup requires a fenced service without active pricing rights".into());
                }
                let settled = self.execution_settled();
                self.learning_origin = Some(LearningOrigin {
                    ids: self.identity_watermarks,
                    awaiting_retirement: !settled && self.model.is_some(),
                });
                // Inventory, unpaid fees and their accounting history remain
                // in the ledger. An unresolved generation keeps its inactive
                // execution evidence until normal settlement and retirement.
                if settled {
                    self.retire_quote_state();
                    self.public_sources = self.public_sources.iter().map(|(key, source)| {
                        let mut source = source.clone();
                        source.rebase_origin();
                        (key.clone(), source)
                    }).collect();
                } else {
                    // Settlement still needs execution facts, never a previous
                    // run's quote surface, replacement fit or trade bridge.
                    self.model_cuts_verified = false;
                    self.control_cuts_verified = false;
                    self.market_cut_receipt = None;
                    self.previous_market_cut_receipt = None;
                    self.surface = Default::default();
                    self.market_inputs = None;
                    self.carried_memory = None;
                    self.replacement_market = None;
                    self.public_trade_bridge.restart(self.sequence.saturating_add(1));
                }
            }
            Event::ServiceStopped { clean } => {
                if *clean && !self.settled_after_sweeps(0) {
                    return Err("clean stop requires complete post-sweep reconciliation".into());
                }
                if *clean {
                    self.retire_quote_state();
                    self.execution.retired = true;
                    self.surface.retired = true;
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
    GroupHead,
    Standard,
    AsyncAttempt,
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
        crate::finite::check(&*value)?;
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
    checkpoint: Option<(PathBuf, crate::checkpoint::FileStamp)>,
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
    observer: Option<CommitObserver>,
    checkpoint_requested: bool,
}
/// The single writer's learning entry (final design §1): every accepted
/// record with its chain position and the state it produced, once and in
/// chain order. Called on the event thread after the record joins the
/// chain, which gives up the event: the observer hands it on and does no
/// learning work on this thread.
type CommitObserver = Box<dyn FnMut(u64, [u8; 32], Event, &Arc<State>) + Send>;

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
    pub maximum_bytes: u64,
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
pub struct CheckpointArchives {
    trades: crate::ledger::cold::Index<u64, crate::ledger::Trade>,
    cash: crate::ledger::cold::Index<String, (i128, i128, bool)>,
    reports: crate::ledger::cold::Index<u64, TerminalReport>,
}

impl CheckpointArchives {
    /// Only three immutable file handles and roots, independent of ledger size.
    pub fn capture(state: &State) -> Self {
        Self {
            trades: state.ledger.archived_trades.clone(),
            cash: state.ledger.archived_cash.clone(),
            reports: state.settled_reports.clone(),
        }
    }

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
impl CheckpointFile {
    /// Only the optional in-process compaction follows the writer. Neither
    /// the durable checkpoint cut nor the WAL anchor moves with it.
    pub fn catch_up_archives(&mut self, latest: CheckpointArchives) -> Result<()> {
        let trades = self.archives.trades.catch_up(&latest.trades);
        let cash = self.archives.cash.catch_up(&latest.cash);
        let reports = self.archives.reports.catch_up(&latest.reports);
        trades.and(cash).and(reports)
    }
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

/// A decision's Core cut against an index of recent (WAL record, state
/// sequence, chain hash) cuts: the record must name the state the decision
/// read. `required`: the cut must be in the index (the writer's own recent
/// cuts); otherwise (replay from a later checkpoint) a cut older than the
/// index cannot be checked here and is bound by the record's chain.
fn check_decision_cut(
    cuts: &VecDeque<(u64, u64, [u8; 32])>, record: &DecisionRecord, required: bool,
) -> Result<()> {
    let cut = &record.epochs.core_cut;
    let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid decision Core cut hash")?;
    match recent_wal_cut(cuts, cut.sequence) {
        Some(&(_, state_sequence, actual)) if actual == hash && state_sequence == record.sequence => Ok(()),
        Some(_) => Err("decision Core cut differs from the WAL record of its state".into()),
        None if !required && cuts.front().is_none_or(|(first, _, _)| cut.sequence < *first) => Ok(()),
        None => Err("decision Core cut is not a recent Core WAL record".into()),
    }
}

fn installation_memory_watermark(event: &Event) -> Option<(&crate::control::model::Watermark, Option<u64>)> {
    let Event::InstallModel { model, memory_cut, .. } = event else { return None };
    model.market.memory_initialization.as_ref().map(|initial| &initial.through)
        .or_else(|| model.market.prehistory_cut.as_ref().map(|bound| &bound.through))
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
            recent_cuts: VecDeque::new(),
        }
    }
    fn from(mut checkpoint: crate::checkpoint::Checkpoint) -> Result<Self> {
        let hash = checkpoint.chain_hash()?;
        let sequence = checkpoint.header.sequence;
        checkpoint.state.requests.budget.validate_restored()?;
        checkpoint.state.book.validate_restored(checkpoint.state.config.contract.units())?;
        // Runtime lookup indexes are deliberately absent from serialization.
        // Rebuild and verify them once before any restored value is queried.
        checkpoint.state.restore_runtime_indexes();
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
    /// Apply a record after the checkpoint.
    fn visit(&mut self, record: &crate::journal::Record) -> Result<()> {
        if self.covers(record.sequence) {
            return Ok(());
        }
        self.validate_next(record)?;
        let event = unwire(self.state.as_deref(), record.payload.clone())?;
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
                return Err(format!(
                    "record {} does not continue the checkpoint chain hash",
                    record.sequence
                ));
            }
            self.linked = true;
        }
        if record.sequence != self.expected {
            return Err(format!(
                "core journal record {} missing (reclaimed without a covering checkpoint)",
                self.expected
            ));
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
            shared = cache.decode(self.state.as_deref(), &mut record, reader.frame_payload_bytes())?;
            shared.as_ref()
        } else {
            owned = unwire(self.state.as_deref(), std::mem::take(&mut record.payload))?;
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
            if let Event::AuthorizeHandback { promoted_sequence } = event
                && promoted_sequence.checked_add(1) != Some(record.sequence)
            {
                return Err("handback does not immediately follow the promoted cut".into());
            }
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
            if let Event::Decision { record, .. } = event {
                check_decision_cut(&self.recent_cuts, record, false)?;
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
                    if matches!(event, Event::Reconciliation(_) | Event::ResumeReconciliation(_)) {
                        state.bind_operating_boundary(record.sequence, record.frame_hash);
                    }
                    state.bind_model_install(event, record.sequence, record.frame_hash);
                    if projecting && let Some(before) = observed_before.or(owned_before.as_ref()) {
                        state.record_operating_bookings(record.sequence, before, event);
                    }
                }
                _ => return Err("core journal missing initialization".to_string()),
            }
            Ok(())
        })();
        result?;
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
            return Err("checkpoint is not at the journal chain head".into());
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
            let result = crate::checkpoint::load(&checkpoint_path)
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
            retained: self.verified.iter().rev().filter(|checkpoint| !self.state.certified_stop() && checkpoint.sequence != sequence)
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
        // A settled head replaces earlier runtime checkpoints only after
        // its own readback, file sync and WAL anchor verification. The WAL
        // and all accounting archives are retained across this boundary.
        let sealed = self.state.certified_stop()
            && self.journal.head().0.checked_sub(1) == Some(sequence);
        let retained = self.checkpoints.map(|p| if sealed { 1 } else { p.retained });
        self.update_companion_bytes()?;
        let verified = VerifiedCheckpoint {
            sequence,
            path: path.clone(),
            checked: Some(checked),
        };
        self.verify_checkpoint_anchor(&verified, true)?;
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
            self.verify_checkpoint_anchor(checkpoint, checked)?;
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
        if let Some(gap) = self.state.operating_ledger.earliest_gap() {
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
        let reclaim_through = (!sealed && self.verified.len() >= retained).then_some(limit);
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

    fn verify_checkpoint_anchor(
        &self,
        verified: &VerifiedCheckpoint,
        contents_checked: bool,
    ) -> Result<()> {
        let (position, hash) = if let Some(anchor) = verified.checked.filter(|_| contents_checked) {
            let metadata = std::fs::metadata(&verified.path).map_err(|error| error.to_string())?;
            if crate::checkpoint::FileStamp::from_metadata(metadata) != anchor.stamp {
                return Err("verified checkpoint file changed before WAL retirement".into());
            }
            (anchor.position, anchor.hash)
        } else {
            let checkpoint = crate::checkpoint::load(&verified.path)?;
            if checkpoint.header.sequence != verified.sequence {
                return Err("retained checkpoint sequence changed".into());
            }
            let position = checkpoint.header.wal_position.ok_or("retained checkpoint lacks a WAL bookmark")?;
            (position, checkpoint.chain_hash()?)
        };
        Journal::reader_after_position(
            &self.path, self.journal.maximum_record_bytes(), position, (verified.sequence, hash),
        )?;
        Ok(())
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
    /// The live owner flushes observations on every turn. Offline owners
    /// remain synchronous. External writes always need durable admission.
    pub fn enable_group_commit(&mut self) {
        self.group = true;
    }
    /// Make every accepted record durable.
    pub fn commit_pending(&mut self) -> Result<()> {
        self.journal.commit()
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
    /// they are appended, which covers them too. A cancel waits for
    /// its own durable Attempt and the final generation check.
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
                    | Event::ResumeReconciliation(_)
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
        if matches!(&event, Event::AuthorizeHandback { .. }) {
            return Err("handback authorization requires a verified resume watermark".into());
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
        self.commit_payload(event, CommitMode::Standard, &[])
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

    /// `values`: the journal JSON of the values the event embeds, in slot
    /// order (`Encoded`), when they came with it; otherwise the event is
    /// encoded whole here.
    fn commit_payload(
        &mut self,
        mut event: Event,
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
        if let Event::Decision { record, .. } = &event {
            // The Core epoch: the decided state is the one this writer
            // formed after that WAL record (accepted, durable or not).
            check_decision_cut(&self.appended, record, true)?;
        }
        if let Some((through, memory_cut)) = installation_memory_watermark(&event) {
            let hash = crate::journal::parse_hex(&through.chain_sha256).ok_or("invalid installation chain hash")?;
            if memory_cut.is_none() || self.state_sequence_at(through.sequence, &hash) != memory_cut {
                return Err("memory installation cut differs from its durable Core WAL state".into());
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
            && !self.deferrable(&event)
        {
            hold();
        }
        lap(0);
        let mut next = self.state.as_ref().clone();
        lap(1);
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
            CommitMode::GroupHead => Durability::Staged,
            CommitMode::AsyncAttempt => Durability::Submitted,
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
        if matches!(&event, Event::Reconciliation(_) | Event::ResumeReconciliation(_)) {
            next.bind_operating_boundary(sequence, self.journal.head().1);
        }
        next.bind_model_install(&event, sequence, self.journal.head().1);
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
            observer(sequence, hash, event, &self.state);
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
    pub fn withdraw_unsent(
        &mut self, command_id: u64, now_ns: u64, delivery_timeout_ns: Option<u64>,
    ) -> Result<u64> {
        self.apply(Event::WithdrawUnsent {
            delivery_timeout_ns,
            command_id,
            now_ns,
            check_command_evidence: true,
        })
    }

    /// Recording the attempt is the durable handoff boundary. Failure after this
    /// point is UNKNOWN; no automatic retry or replay of external effects.
    pub fn take_command(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
    ) -> Result<()> {
        self.apply(Event::Attempt {
            command_id,
            now_ns,
            accounting_time,
        })?;
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(())
    }
    /// Only the async transport may use this admission path. It must await
    /// the returned WAL sequence before its writable socket permit.
    pub fn stage_command_attempt(
        &mut self,
        command_id: u64,
        now_ns: u64,
        accounting_time: crate::request_budget::TimeRange,
        group_head: bool,
    ) -> Result<u64> {
        self.check_wal_risk_headroom()?;
        let sequence = self.commit_payload(Event::Attempt {
            command_id,
            now_ns,
            accounting_time,
        }, if group_head { CommitMode::GroupHead } else { CommitMode::AsyncAttempt }, &[])?;
        self.taken_commands = self.taken_commands.saturating_add(1);
        Ok(sequence)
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
        // The review time `review_at_ns` asks for the evidence to be re-read;
        // it does not end a model's use (final design §6.2), so a replacement
        // past it is not refused for that (Tokyo 2026-12-13: a new-basis
        // publication was deferred as "unexpired" at every turn).
        if !replacement.covers_model_evidence(installed)
            || replacement.market.shares_memory_basis(&installed.market)
        {
            return Err("replacement requires a model with a new memory basis and current evidence".into());
        }
        self.authenticate_publication_cuts(model_publication_cuts(replacement))?;
        self.apply(Event::RetireModel {
            reason: "replaced by a newer publication".into(),
            replacement_market: Some(ReplacementMarket::new(&replacement.market)?),
            now_ns,
        })
    }
    /// Install the control snapshot its publisher encoded.
    pub fn install_control(&mut self, snapshot: &Encoded<ControlSnapshot>, now_ns: u64) -> Result<WalCommit> {
        self.committing(|engine| engine.apply_embedding(
            Event::InstallControl { snapshot: Arc::clone(snapshot.value()), cuts_verified: false, now_ns },
            &[snapshot.json()],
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
            Some(snapshot) => engine.apply_embedding(event, &[model.json(), snapshot.json()]),
            None => engine.apply_embedding(event, &[model.json()]),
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
        check_decision_cut(&self.appended, decision, true)?;
        self.state.check_new_identities(&decision.plan)?;
        let mut cut = (*self.state).clone();
        cut.apply_decision(decision, now_ns)
    }
    /// Commit the decision record its evaluator encoded.
    pub fn commit_decision(&mut self, record: &Encoded<DecisionRecord>, now_ns: u64) -> Result<()> {
        self.apply_embedding(Event::Decision { record: Arc::clone(record.value()), now_ns }, &[record.json()]).map(|_| ())
    }
    /// Commit the raw response of service request `id`, encoded by the
    /// worker that read it.
    pub fn service_response(&mut self, id: u64, raw: &Encoded<str>) -> Result<()> {
        self.apply_embedding(Event::ServiceResponse { id, raw: Arc::clone(raw.value()) }, &[raw.json()]).map(|_| ())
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
        self.commit_payload(event, CommitMode::Standard, values)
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
                commands.push(Command {
                    id: self.state.next_command_id()?.checked_add(commands.len() as u64)
                        .ok_or("crossed cancel identity overflow")?,
                    action: Action::Cancel { key: OrderKey { id, generation: managed.generation } },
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

    fn load_anchor((_, path): (u64, PathBuf)) -> Result<(PathBuf, crate::checkpoint::Checkpoint)> {
        let checkpoint = crate::checkpoint::load(&path)?;
        Ok((path, checkpoint))
    }

    fn latest_anchor(path: &Path) -> Result<Option<(PathBuf, crate::checkpoint::Checkpoint)>> {
        crate::checkpoint::list(path)?.into_iter().next().map(Self::load_anchor).transpose()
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
        let newest = crate::checkpoint::list(path)?.into_iter().next();
        if let Some(prior) = prior {
            let unchanged = match (&prior.checkpoint, &newest) {
                (None, None) => true,
                (Some((old, stamp)), Some((_, file))) if old == file => {
                    let metadata = file.metadata().map_err(|e| format!("{}: {e}", file.display()))?;
                    crate::checkpoint::FileStamp::from_metadata(metadata) == *stamp
                }
                _ => false,
            };
            if unchanged {
                let reader = Journal::reader_after_position_with_policy(
                    path, max_record, policy, prior.position, prior.cut,
                )?;
                return Self::count_recovery_bound(reader, prior.checkpoint, prior.records, maximum_records);
            }
        }
        let anchor = newest.map(Self::load_anchor).transpose()?;
        let reader = Self::recovery_reader(path, max_record, policy, anchor.as_ref().map(|(_, cp)| cp))?;
        Self::count_recovery_bound(reader, anchor.map(|(file, cp)| (file, cp.stamp)), 0, maximum_records)
    }

    fn count_recovery_bound(
        mut reader: crate::journal::RecordReader,
        checkpoint: Option<(PathBuf, crate::checkpoint::FileStamp)>,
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
        Self::inspect_resume_state(path, max_record, policy, None)
    }

    pub fn inspect_resume_state(
        path: &Path, max_record: usize, policy: TailPolicy,
        marker: Option<&crate::control::model::Watermark>,
    ) -> Result<State> {
        let checkpoint = Self::latest_anchor(path)?.map(|(_, cp)| cp);
        let mut reader = Self::recovery_reader(path, max_record, policy, checkpoint.as_ref())?;
        let mut replay = match checkpoint {
            Some(cp) => Replay::from(cp)?,
            None => Replay::scratch(),
        };
        for record in reader.by_ref() {
            replay.visit(&record?)?;
        }
        let head = reader.head();
        let (state, _) = replay.finish(head)?;
        if let Some(cut) = marker {
            cut.validate()?;
            let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid handback hash")?;
            let authorized = state.handback_sequence == Some(cut.sequence)
                && recent_wal_cut(&replay.recent_cuts, cut.sequence).is_some_and(|(_, _, h)| *h == hash);
            let promoted = state.certified_stop() && head.0.checked_sub(1) == Some(cut.sequence) && head.1 == hash;
            if !(authorized || promoted) || !state.halted.contains(WATCHDOG_TAKEOVER_HALT)
                || !state.session_settled() || state.ledger.missing_fees() != 0 || state.model.is_some()
            {
                return Err("resume marker does not certify a settled watchdog handback".into());
            }
        }
        Ok(state)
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
        let reader = Journal::reader(path, max_record)?;
        let first_retained = reader.head().0;
        if gap.is_some() || first_retained > 1 {
            drop(reader);
            // Early segments were reclaimed: a consumer without its own state
            // (a new or rebuilt learning state) starts at the oldest retained
            // Core checkpoint at or before the cut, a verified state the Core
            // could resume from, and observes every retained record after it:
            // the maximum retained history.
            let decoded = decoded_events.ok_or("checkpoint replay needs decoded events")?;
            let candidate = crate::checkpoint::list(path)?.into_iter().rev()
                .find(|(anchor, _)| *anchor >= first_retained.saturating_sub(1) && *anchor <= sequence)
                .ok_or_else(|| format!("causal history unavailable: {}",
                    gap.map_or_else(|| format!("first retained record {first_retained}"), |gap| gap.describe(path))))?;
            let (_, checkpoint) = Self::load_anchor(candidate)?;
            let anchor = checkpoint.header.sequence;
            let hash = checkpoint.chain_hash()?;
            let mut at = Some(checkpoint.header.wal_position.ok_or("checkpoint lacks its WAL bookmark")?);
            let state = checkpoint.state;
            state.restore_runtime_indexes();
            let (state, actual) = Self::inspect_history_after_bookmarks(
                path, max_record, state, (anchor, hash), sequence, &mut at, decoded, &observes, visit,
            )?;
            if chain_hash.is_some_and(|expected| expected != actual) {
                return Err("causal history cut belongs to a different Core WAL chain".into());
            }
            *position = at;
            return Ok(state);
        }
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
        let checkpoint = crate::checkpoint::load(&candidate)?;
        let hash = checkpoint.chain_hash()?;
        let bookmark = checkpoint.header.wal_position.ok_or("checkpoint lacks its WAL bookmark")?;
        let state = Arc::new(checkpoint.state);
        state.restore_runtime_indexes();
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
    /// A published checkpoint must verify. Replay from genesis only if none exists.
    pub fn resume_report(path: &Path, max_record: usize, policy: TailPolicy) -> Result<Resumed> {
        Self::resume_with_handback(path, max_record, policy, None)
    }

    fn accept_resume_handback(&mut self, claimed: Option<&crate::control::model::Watermark>) -> Result<()> {
        let Some(cut) = claimed else { return Ok(()); };
        cut.validate()?;
        let hash = crate::journal::parse_hex(&cut.chain_sha256).ok_or("invalid handback hash")?;
        if self.state().handback_sequence == Some(cut.sequence) {
            // Restart interrupted after authorization, before marker consumption.
            if self.state_sequence_at(cut.sequence, &hash).is_none()
                && self.retained_checkpoint_hash(cut.sequence) != Some(hash)
            {
                return Err("handback no longer matches the authenticated WAL cut".into());
            }
            return Ok(());
        }
        let (next, actual) = self.chain_head();
        if next.checked_sub(1) != Some(cut.sequence) || actual != hash || !self.state().certified_stop() {
            return Err("handback requires the exact settled emergency WAL head".into());
        }
        // Do not insert a risk-headroom event between the verified cut and
        // its authorization. This safety record must directly follow it.
        self.commit(Event::AuthorizeHandback { promoted_sequence: cut.sequence })?;
        self.commit_pending()
    }

    pub fn resume_with_handback(
        path: &Path, max_record: usize, policy: TailPolicy,
        claimed: Option<&crate::control::model::Watermark>,
    ) -> Result<Resumed> {
        let (mut replay, verified) = match Self::latest_anchor(path)? {
            Some((path, cp)) => {
                let sequence = cp.header.sequence;
                let hash = cp.chain_hash()?;
                let checked = cp.header.wal_position.map(|position| CheckpointAnchor {
                    stamp: cp.stamp, position, hash,
                });
                (Replay::from(cp)?, Some(VerifiedCheckpoint { sequence, path, checked }))
            }
            None => {
                if let Some(gap) = crate::journal::gap(path)? {
                    return Err(format!("core journal gap without checkpoint: {}", gap.describe(path)));
                }
                (Replay::scratch(), None)
            }
        };
        let visit = |record: &crate::journal::Record| replay.visit(record);
        let (journal, repaired) = match &verified {
            Some(VerifiedCheckpoint { sequence, checked: Some(anchor), .. }) =>
                Journal::resume_after_position(path, max_record, policy, anchor.position, (*sequence, anchor.hash), visit)?,
            _ => Journal::resume_with_policy(path, max_record, policy, visit)?,
        };
        let (state, mut origin) = replay.finish(journal.head())?;
        let mut engine = Self::assemble(state, journal, path, origin.checkpoint);
        engine.appended = replay.recent_cuts;
        engine.verified.extend(verified);
        engine.accept_resume_handback(claimed)?;
        engine.hygiene(&mut origin)?;
        if !engine.state().awaiting_identity_after_stop() {
            engine.apply(Event::Restart)?;
        }
        Ok(Resumed { engine, repaired, origin })
    }
    fn hygiene(&mut self, origin: &mut ResumeOrigin) -> Result<()> {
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
            let commands = self.state.resting_cancels(next_command_id)?;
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
        if self.state.health.as_ref().is_none_or(|health| health.expired(now_ns)) {
            return Ok(Work::RefreshHealth);
        }
        let health = self.state.health.as_ref().ok_or("account health unavailable")?;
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
        publication_guard: impl FnOnce(&State) -> Result<crate::fencing::Guard>,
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
        let chosen = Self::latest_anchor(source)?.map(|(_, cp)| cp);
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
        let (mut replay, mut journal, mut reader) = match chosen {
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
        // Until the head verifies, the only side effect is an unpublished copy.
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
            if copy {
                journal.append_verified_frame(&record, reader.verified_frame_body())?;
            }
        }
        let (next, hash) = reader.head();
        let torn = reader.torn().cloned();
        let anchored_fork = replay.base.is_some();
        let (state, _) = replay
            .finish((next, hash))
            .map_err(|e| format!("takeover source: {e}"))?;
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
        // Check ownership again after checkpoint compression and fsync,
        // including a fork with no suffix records to drive progress.
        progress()?;
        let guard = publication_guard(engine.state())?;
        engine.journal.publish_takeover(destination)?;
        guard.finish();
        engine.path = destination.to_path_buf();
        Ok((engine, torn))
    }
}

/// Own orders and covered depth stay fixed during a decision. Build each
/// reducing side only on first use. A missing book side affects only
/// quantities that actually need it. No prefix survives its source cut.
#[derive(Default)]
struct ExitDepth {
    // Grow only on demand within this cut. Never clone depth into event snapshots.
    sides: [std::cell::RefCell<Option<(i64, crate::facts::SweepPrefix)>>; 2],
}

impl ExitDepth {
    fn liability(
        &self, state: &State, position: i64, reference: i64, fee_price: i64, now_ns: u64,
    ) -> Result<ExitLiability> {
        if position == 0 { return Ok(ExitLiability::default()); }
        let quantity = position.checked_abs().ok_or("exit quantity overflow")?;
        let (slippage, ceiling) = self.exit_cost(state, position, reference)?;
        let fee = state.config.contract.execution_fee_reserve(fee_price.max(ceiling), quantity, true, now_ns)?;
        Ok(ExitLiability { slippage, fee })
    }

    fn exit_cost(&self, state: &State, position: i64, reference: i64) -> Result<(i128, i64)> {
        if position == 0 { return Ok((0, reference)); }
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
        let (adverse, ceiling) = prefix.adverse_product(side, reference, quantity)?;
        Ok((adverse.checked_mul(state.config.contract.notional_multiplier()?).ok_or("exit slippage overflow")?, ceiling))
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
    /// What filling every obligation would cost against the Mark: the
    /// price below (bids) or above (asks) it plus the fee reserve, and the
    /// price part alone.
    fill_loss: i128,
    fill_price_loss: i128,
}

impl FundedExposureBase {
    fn add_obligation(&mut self, state: &State, display: &OwnDisplay, quantity: i64, fees: &[i128]) -> Result<()> {
        let contract = &state.config.contract;
        let mark = self.marks[usize::from(display.side < 0)];
        let mut order_loss = 0;
        let mut order_price_loss = 0;
        for (order_price, &fee) in display.prices.iter().zip(fees) {
            let adverse = if display.side > 0 { order_price.saturating_sub(mark) } else { mark.saturating_sub(order_price) };
            let price_loss = if adverse > 0 { contract.notional(adverse, quantity)? } else { 0 };
            order_price_loss = order_price_loss.max(price_loss);
            order_loss = order_loss.max(price_loss.checked_add(fee).ok_or("fill loss overflow")?);
        }
        self.fill_loss = self.fill_loss.checked_add(order_loss).ok_or("fill loss overflow")?;
        self.fill_price_loss = self.fill_price_loss.checked_add(order_price_loss).ok_or("fill loss overflow")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &self, state: &State, now: u64, cut: &RiskCut, (low, high): (i64, i64), gross: i64,
        mut funding: AccountMargin, price: i64,
    ) -> Result<crate::control::select::FundingAudit> {
        let contract = &state.config.contract;
        let health = &cut.health;
        let [lower_mark, upper_mark] = self.marks;
        let (wealth, held) = (self.wealth, self.held);
        let margin_price = upper_mark.max(price);
        let maximum_inventory = low.checked_abs().ok_or("stress inventory overflow")?
            .max(high.checked_abs().ok_or("stress inventory overflow")?);
        // The safety exit slippage of each reachable extreme on the
        // observed book against the Mark (`State::exit_liability`; the
        // obligations' fill cost is in `fill_loss`, the reduce-only fee of
        // the largest reachable inventory in `disposal_fee`).
        let short = cut.depth.exit_cost(state, low.min(0), lower_mark)?;
        let long = cut.depth.exit_cost(state, high.max(0), upper_mark)?;
        let exit = short.0.max(long.0);
        let held_exit = if self.position == low.min(0) { short.0 }
            else if self.position == high.max(0) { long.0 }
            else { cut.depth.exit_cost(state, self.position, self.marks[usize::from(self.position >= 0)])?.0 };
        // Do not price the long endpoint at the short cover's ask.
        let disposal_fee = contract.execution_fee_reserve(upper_mark.max(short.1), -low.min(0), true, now)?
            .max(contract.execution_fee_reserve(upper_mark.max(long.1), high.max(0), true, now)?);
        let disposal = exit.checked_add(disposal_fee).ok_or("stress disposal overflow")?;
        let loss = self.fill_loss.checked_add(disposal).ok_or("contingent loss overflow")?;
        let stressed_wealth = wealth.checked_sub(loss).ok_or("contingent wealth overflow")?;
        let held_notional = contract.notional(upper_mark, held)?;
        let (equity, required, covered_exit) = if let Some(own) = health.position_equity {
            // Isolated: filling the obligations moves their initial margin
            // from free margin (checked below by `check_obligations`) into
            // the position's own wallet, which must then cover maintenance
            // and the exit of the whole reachable inventory. Flat, the
            // position's own equity is zero until that first margin arrives.
            let added = maximum_inventory.saturating_sub(held);
            let posted = if lower_mark == 0 { 0 } else {
                contract.margin_requirement(contract.notional(price.min(lower_mark), added)?)?
            };
            let reachable_notional = contract.notional(upper_mark, maximum_inventory)?;
            (
                own.checked_add(posted).ok_or("isolated equity overflow")?,
                crate::risk::maintenance(reachable_notional, &contract.maintenance)?
                    .checked_add(exit).ok_or("margin reserve overflow")?,
                exit,
            )
        } else {
            let required = contract.margin_requirement(held_notional)?
                .checked_add(held_exit).ok_or("margin reserve overflow")?;
            (health.equity, required, held_exit)
        };
        // The obligations check charges the exit slippage; the price loss of
        // filled orders and the reduce-only fee are reserved here.
        let additional_funding = self.fill_price_loss.checked_add(disposal_fee).ok_or("contingent funding overflow")?;
        funding.reserve_fee(additional_funding)?;
        // Every reachable inventory lies between the held position and zero:
        // no fill adds exposure, and neither the reachable inventory nor the
        // stressed loss exceeds the held position's own. Such obligations
        // are admitted when the held position alone is past the stress
        // bound (a mark move after a fill can put it there), since they can
        // only move the account back inside it. Tokyo 00:33 UTC: short 116
        // lots at the 5 USDC stress bound, every buy refused, the position
        // held until the price came back.
        let reducing = only_unwinds(self.position, low, high);
        if stressed_wealth < 0
            || (!reducing && equity.checked_sub(loss - covered_exit).is_none_or(|left| left < required))
        {
            return Err("contingent loss exceeds authorized resources".into());
        }
        let reserved = margin_reserve_atoms(gross, self.position, low, high)
            .ok_or("counterquote reserve overflow")?;
        let [margin, added] = funding.check_obligations(contract, margin_price, reserved, [exit, held_exit])?;
        state.safety.check_margin()?;
        Ok(crate::control::select::FundingAudit {
            reachable_atoms: [low, high], gross_atoms: gross, reserved_atoms: reserved,
            margin_price_atoms: margin_price, margin_atoms: margin,
            added_margin_atoms: added, prepaid_order_margin_atoms: funding.prepaid, additional_funding_atoms: additional_funding,
        })
    }
}




/// Closed-track mean restricted by the first independently marked
/// non-trade touch move. No own observations: retain the command cycle.
fn resting_window(evidence: &crate::control::model::ExecutionEvidence) -> f64 {
    let Some(mean) = evidence.closed_residence() else { return 0.0 };
    if evidence.touch_shift_unresolved != 0 || evidence.touch_exposure_seconds <= 0.0 { return mean; }
    let moves = evidence.touch_shift_marks.iter().map(|(_, n)| *n as f64).sum::<f64>();
    censored_event_seconds(mean, moves / evidence.touch_exposure_seconds).unwrap_or(mean)
}

/// Expected min(first arrival, cap) under a frozen intensity, in seconds.
/// This schedules the first solve only. The generator still evolves the law.
fn censored_event_seconds(cap: f64, rate: f64) -> Option<f64> {
    if !(cap.is_finite() && cap > 0.0 && rate.is_finite() && rate >= 0.0) { return None; }
    let mass = rate * cap;
    Some(if mass == 0.0 { cap } else { (-(-mass).exp_m1() / rate).min(cap) })
}

#[test]
fn trade_bridge_preserves_the_exact_cut_and_accounts_for_eviction() {
    let mut bridge = PublicTradeBridge {
        from_sequence: 0, prior_receive_ns: None, trades: imbl::Vector::new(),
    };
    let n = PublicTradeBridge::CAPACITY as u64;
    for t in 1..=n+1 {
        bridge.record(t, &crate::facts::PublicTrade {
            trade_id: t, side: 1, price: 1, quantity: 1, normal_quantity: Some(1),
            receive_ns: t, trade_ids: None,
        });
    }
    assert_eq!(bridge.trades.len(), PublicTradeBridge::CAPACITY);
    assert!(bridge.since(1).is_none());
    assert_eq!(bridge.since(2).unwrap().0, Some(1));
    let (prior, later) = bridge.since(n).unwrap();
    assert_eq!(prior, Some(n-1));
    assert_eq!(later.map(|t| t.trade_id).collect::<Vec<_>>(), [n,n+1]);
    bridge.restart(n+2);
    assert_eq!(bridge.since(n+2).unwrap().0, None);
    assert_eq!(bridge.prior_receive_ns, None);
    assert!(bridge.since(n).is_none());
    assert_eq!(bridge.since(n+2).unwrap().1.count(), 0);
}
