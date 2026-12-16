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

    /// Free margin after the protected equity and reserved losses.
    pub(crate) fn free(&self) -> i128 {
        self.free_margin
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
    crate::control::model::CommandOperation::from_action(&intent.command.action)
        .expect("ordinary commands exclude protective reductions").index()
}

impl Intent {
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
        /// Legacy WAL only. New withdrawals never reserve a reply timeout.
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
    #[serde(skip)]
    maker_funding: MakerFunding,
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
mod external_depth;
mod decision_inputs;
mod applicability;
mod funding;
mod decision_commit;
mod quote_eligibility;
mod activation;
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
        // Caching is enabled only on Engine-owned immutable snapshots.
        let mut state = state;
        state.maker_funding.0 = Some(OnceLock::new());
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
            // The reducer checks the current publication for every Maker
            // and economic cancel before reserving the request.
            self.state.check_installation_flags(intent)?;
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
        // Attempt reserves request capacity and Sent records the handoff.
        // Both keep the entire pending exposure, including the sibling.
        // All other transactions start without a funding proof.
        if matches!(&event, Event::Attempt { .. } | Event::Sent { .. }) {
            next.maker_funding.0 = self.state.maker_funding.0.clone();
        }
        lap(1);
        next.apply_committed(&event)?;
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
        &mut self, command_id: u64, now_ns: u64,
    ) -> Result<u64> {
        self.apply(Event::WithdrawUnsent {
            delivery_timeout_ns: None,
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
}

impl FundedExposureBase {
    fn add_obligation(&mut self, state: &State, display: &OwnDisplay, quantity: i64) -> Result<()> {
        let contract = &state.config.contract;
        let mark = self.marks[usize::from(display.side < 0)];
        let mut order_loss = 0;
        for order_price in display.prices.iter() {
            let adverse = if display.side > 0 { order_price.saturating_sub(mark) } else { mark.saturating_sub(order_price) };
            let price_loss = if adverse > 0 { contract.notional(adverse, quantity)? } else { 0 };
            order_loss = order_loss.max(price_loss);
        }
        self.fill_loss = self.fill_loss.checked_add(order_loss).ok_or("fill loss overflow")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &self, state: &State, cut: &RiskCut, (low, high): (i64, i64), gross: i64,
        mut funding: AccountMargin, price: i64,
    ) -> Result<crate::control::select::FundingAudit> {
        let contract = &state.config.contract;
        let health = &cut.health;
        let [lower_mark, upper_mark] = self.marks;
        let (wealth, held) = (self.wealth, self.held);
        let margin_price = upper_mark.max(price);
        let maximum_inventory = low.checked_abs().ok_or("stress inventory overflow")?
            .max(high.checked_abs().ok_or("stress inventory overflow")?);
        let short = cut.depth.exit_cost(state, low.min(0), lower_mark)?;
        let long = cut.depth.exit_cost(state, high.max(0), upper_mark)?;
        let exit = short.max(long);
        let held_exit = if self.position == low.min(0) { short }
            else if self.position == high.max(0) { long }
            else { cut.depth.exit_cost(state, self.position, self.marks[usize::from(self.position >= 0)])? };
        let loss = self.fill_loss.checked_add(exit).ok_or("contingent loss overflow")?;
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
        // filled orders are reserved here.
        funding.reserve_loss(self.fill_loss)?;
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
            added_margin_atoms: added, prepaid_order_margin_atoms: funding.prepaid, additional_funding_atoms: self.fill_loss,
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
