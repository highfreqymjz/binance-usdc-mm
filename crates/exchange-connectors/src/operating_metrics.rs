//! Operating measurements of the running Trader (#408, the acceptance
//! section "持续高频经营验收"): whether each side was quoted, why not when it
//! was not, how long the decision and command chain and a refill took, what
//! the host gave the process and what the ledger booked.
//!
//! These are records, never conditions: nothing here is read by a decision,
//! an admission or a send.
//!
//! Every accumulation on the event thread is a fixed number of additions.
//! Each turn the service loop calls `observe`, which adds the time since the
//! previous turn to the state that held over it and then reads the state
//! that holds from now: at most two active orders, the pending commands and
//! a few committed fields. A state lasts from the turn that first saw it to
//! the turn that first saw the next one, so a transition is placed within
//! one loop turn. The window record is assembled once per window; encoding
//! and file writes are the run log writer's.
//!
//! **Quote coverage.** The denominator is the authorized operating time: the
//! mandate carries an operating authorization, its approved start is
//! reached, its end is not, and the operating period is not closed. Faults, halts and missing models are
//! inside it. Per side that time is split into five exclusive states:
//!
//! * `resting`: an order of the side is confirmed in the book (a receipt or
//!   a private event resolved its placement), no command on it is in
//!   flight and the private and account facts are usable. This is the
//!   known in-book time and the only time counted as coverage. It starts at
//!   the local receipt of the confirmation, never at the send: a receipt is
//!   not the instant the order took effect.
//! * `unverified`: an order last confirmed in the book while the private
//!   or account facts are not usable: whether it still rests is unknown.
//! * `changing`: a confirmed order with a cancel or amendment in flight or
//!   unresolved. It may already have left the book or moved: unknown effect.
//! * `placing`: a post in flight or unresolved. It may already rest: unknown
//!   effect.
//! * `empty`: no order of the side. Each interval has one primary cause, the
//!   first in `GAPS` whose condition holds; every cause that holds is also
//!   added to its own concurrent total.
//!
//! Reduce-only orders are protection, not quotes, and are left out.
//!
//! **What a decision says about an empty side** holds by order of
//! application, not by clocks: a record the engine applied binds the orders
//! and commands of that moment (`Engine::apply_decision`), so it stands
//! until an observation sees the orders, the commands, the position or the
//! gates change, or its review passes.

use crate::operating_report::release::{Clock as ReleaseClock, InventoryRelease};
use crate::{
    execution::SendTrace,
    runlog::{Category, Event, Latency, Reason, ResourceSample, RunLog, SegmentQuantiles, Stage},
    session::DecisionNote,
};
use mm_core::{
    control::select::{Choice, OmissionCode},
    engine::{CommandStatus, State},
    joint::control::Action,
    orders::Pending,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};

/// Side index: 0 the ask (side −1), 1 the bid (side +1).
const ASK: usize = 0;
const BID: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Quote {
    #[default]
    Empty,
    Placing,
    Changing,
    Unverified,
    Resting,
}

macro_rules! gap_fields {
    ($($(#[$attr:meta])* $variant:ident => $cause:literal,)+) => {
        /// The first applicable cause is primary. The others are concurrent.
        #[derive(Clone, Copy)]
        #[repr(usize)]
        enum Gap {
            $($(#[$attr])* $variant,)+
        }
        const GAP_NAMES: [&str; GAP_COUNT] = [$($cause),+];
        const GAP_COUNT: usize = [$($cause),+].len();
        const REVERSE_GAP_FIELDS: [&str; GAP_COUNT] = [$(concat!("reverse_gap_", $cause, "_ns")),+];
        const GAP_FIELDS: [[(&str, &str); GAP_COUNT]; 2] = [
            [$((concat!("ask_gap_", $cause, "_ns"), concat!("ask_with_", $cause, "_ns"))),+],
            [$((concat!("bid_gap_", $cause, "_ns"), concat!("bid_with_", $cause, "_ns"))),+],
        ];
    };
}
gap_fields! {
    /// The mandate does not authorize quoting this side.
    SideNotAuthorized => "side_not_authorized",
    /// No complete flat reconciliation has opened the operating period.
    PeriodNotOpen => "period_not_open",
    /// The book is invalid or its feed is not usable.
    FeedGap => "feed",
    /// Private or account facts are missing, unusable or unconfirmed, or an
    /// authority source (exchange rules, server clock) is faulted.
    AccountGap => "account",
    /// A halt is latched.
    Halted => "halted",
    /// The venue rate-limit cooldown blocks every request.
    RequestCooldown => "request_cooldown",
    /// The deadman is not armed or its renewal is due: the engine schedules
    /// the renewal before any decision.
    Deadman => "deadman",
    /// No usable model: none installed, faulted, unavailable or expired.
    ModelUnavailable => "model_unavailable",
    /// No control snapshot is installed.
    ControlMissing => "control_missing",
    /// The installed control snapshot does not cover now or its review expired.
    ControlExpired => "control_expired",
    /// A command is prepared or in flight.
    CommandInFlight => "command_in_flight",
    /// A review is due and its record is not applied yet: the search is
    /// queued or running, or its result waits for the event thread.
    DecisionPending => "decision_pending",
    /// No applied decision stands for the current orders and no review is
    /// due: the engine has scheduled nothing to decide. Not a compute gap.
    NoReviewDue => "no_review_due",
    /// Funding or input evidence can exclude a subset of prices.
    FundingRefused => "funding_refused",
    DepthMissing => "depth_missing",
    FeeMissing => "fee_missing",
    PathMissing => "path_missing",
    NoService => "no_service",
    SearchUncovered => "search_uncovered",
    ConditionalDeadline => "conditional_deadline",
    QueueBudget => "queue_budget",
    SolverBudget => "solver_budget",
    /// The last decision ended in another Unknown, was refused, or reported no scan.
    DecisionUnknown => "decision_unknown",
    PendingEntry => "pending_entry",
    /// The last decision generated a post of this side and left it out (not
    /// legal, not admitted, or its inputs failed), or chose a candidate
    /// that prepared no command.
    CandidateRefused => "candidate_refused",
    /// Every post price of this side in reach had no legal quantity (the
    /// inventory room is below the venue minimum) and none was valued.
    NoLegalQuantity => "no_legal_quantity",
    /// The last decision generated no post price of this side.
    NoCandidate => "no_candidate",
    /// The last decision valued a post of this side whose B sign its
    /// numerical error leaves open (Â + ε > 0 ≥ Â − ε, or an empirical
    /// error), and kept the baseline (`LiveStatus::numerical_unresolved_posts`,
    /// final design §6 数值未分辨). Before `EvaluatedNoAction`: a side
    /// whose valued posts include an unresolved one was not shown to have
    /// no positive B.
    NumericallyUnresolved => "numerically_unresolved",
    /// The last decision valued this side's post prices, or excluded them
    /// by the proven upper bound, and kept the baseline: no positive B.
    EvaluatedNoAction => "evaluated_no_action",
    /// A retained omission of a post of this side has no applicable law or
    /// value (`OmissionCode::UnvaluedModel` on a `Candidate` whose joint
    /// legs post this side). Last in precedence: a side that also had
    /// valued posts without a positive B is primarily `EvaluatedNoAction`,
    /// and this stays concurrent. The decision retains at most four
    /// omissions, so this is a lower bound.
    ConditionMissing => "condition_missing",
}
/// The no-quote reasons of the final design §6 that a structured cause
/// gives today, plus the empty time no structured cause names: 无正 B、真实
/// 非法、条件缺失、V 不适用、数值未分辨、计算预算、未决责任、保护. Each side's
/// primary gap time is summed into the class of its cause (`gap_class`);
/// with the unattributed time they partition `{side}_empty_ns`. 数值未分辨
/// is per side from `LiveStatus::numerical_unresolved_posts`;
/// `model_unidentified` describes the whole decision and is counted per
/// decision only (its per-side part is the retained `UnvaluedModel`
/// omissions, `ConditionMissing`). A cause read only from free text (an
/// Unknown decision, a refused or missing candidate) is unattributed rather
/// than guessed.
const GAP_CLASS_COUNT: usize = 9;
const GAP_CLASS_FIELDS: [[&str; GAP_CLASS_COUNT]; 2] = [
    [
        "ask_gap_class_no_positive_b_ns", "ask_gap_class_illegal_ns", "ask_gap_class_condition_missing_ns",
        "ask_gap_class_value_not_applicable_ns", "ask_gap_class_numerically_unresolved_ns", "ask_gap_class_compute_budget_ns",
        "ask_gap_class_pending_obligation_ns", "ask_gap_class_protection_ns", "ask_gap_class_unattributed_ns",
    ],
    [
        "bid_gap_class_no_positive_b_ns", "bid_gap_class_illegal_ns", "bid_gap_class_condition_missing_ns",
        "bid_gap_class_value_not_applicable_ns", "bid_gap_class_numerically_unresolved_ns", "bid_gap_class_compute_budget_ns",
        "bid_gap_class_pending_obligation_ns", "bid_gap_class_protection_ns", "bid_gap_class_unattributed_ns",
    ],
];
/// Index into `GAP_CLASS_FIELDS` of the empty time with no structured cause.
const GAP_UNATTRIBUTED: usize = 8;
/// The §6 class of a gap cause, by index into `GAP_CLASS_FIELDS`.
fn gap_class(gap: usize) -> usize {
    const NO_POSITIVE_B: usize = 0;
    const ILLEGAL: usize = 1;
    const CONDITION_MISSING: usize = 2;
    const VALUE_NOT_APPLICABLE: usize = 3;
    const NUMERICALLY_UNRESOLVED: usize = 4;
    const COMPUTE_BUDGET: usize = 5;
    const PENDING_OBLIGATION: usize = 6;
    const PROTECTION: usize = 7;
    const CLASSES: [usize; GAP_COUNT] = {
        let mut classes = [GAP_UNATTRIBUTED; GAP_COUNT];
        // The mandate, the operating period, the venue's request window and
        // the exchange filters (no legal quantity in reach) make no post of
        // the side legal.
        classes[Gap::SideNotAuthorized as usize] = ILLEGAL;
        classes[Gap::PeriodNotOpen as usize] = ILLEGAL;
        classes[Gap::RequestCooldown as usize] = ILLEGAL;
        classes[Gap::NoLegalQuantity as usize] = ILLEGAL;
        // A fact or the model the valuation needs is missing, read from the
        // state.
        classes[Gap::FeedGap as usize] = CONDITION_MISSING;
        classes[Gap::AccountGap as usize] = CONDITION_MISSING;
        classes[Gap::ModelUnavailable as usize] = CONDITION_MISSING;
        classes[Gap::ConditionMissing as usize] = CONDITION_MISSING;
        classes[Gap::ControlMissing as usize] = VALUE_NOT_APPLICABLE;
        classes[Gap::ControlExpired as usize] = VALUE_NOT_APPLICABLE;
        classes[Gap::DecisionPending as usize] = COMPUTE_BUDGET;
        classes[Gap::ConditionalDeadline as usize] = COMPUTE_BUDGET;
        classes[Gap::QueueBudget as usize] = COMPUTE_BUDGET;
        classes[Gap::SolverBudget as usize] = COMPUTE_BUDGET;
        classes[Gap::FundingRefused as usize] = ILLEGAL;
        classes[Gap::DepthMissing as usize] = CONDITION_MISSING;
        classes[Gap::FeeMissing as usize] = CONDITION_MISSING;
        classes[Gap::PathMissing as usize] = CONDITION_MISSING;
        classes[Gap::NoService as usize] = CONDITION_MISSING;
        classes[Gap::SearchUncovered as usize] = CONDITION_MISSING;
        classes[Gap::CommandInFlight as usize] = PENDING_OBLIGATION;
        classes[Gap::PendingEntry as usize] = PENDING_OBLIGATION;
        classes[Gap::Halted as usize] = PROTECTION;
        classes[Gap::Deadman as usize] = PROTECTION;
        classes[Gap::NumericallyUnresolved as usize] = NUMERICALLY_UNRESOLVED;
        classes[Gap::EvaluatedNoAction as usize] = NO_POSITIVE_B;
        // Unattributed: `NoReviewDue` (the engine scheduled nothing to
        // decide); `DecisionUnknown`, `CandidateRefused` and `NoCandidate`,
        // whose reasons are free text or lost with the omissions beyond the
        // retained ones.
        classes
    };
    CLASSES.get(gap).copied().unwrap_or(GAP_UNATTRIBUTED)
}
const QUOTE_FIELDS: [[&str; 5]; 2] = [
    ["ask_empty_ns", "ask_placing_ns", "ask_changing_ns", "ask_unverified_ns", "ask_resting_ns"],
    ["bid_empty_ns", "bid_placing_ns", "bid_changing_ns", "bid_unverified_ns", "bid_resting_ns"],
];
const REFILL_FIELDS: [[&str; 3]; 2] = [
    ["ask_refills_after_fill", "ask_refills_after_cancel", "ask_refill_open_ns"],
    ["bid_refills_after_fill", "bid_refills_after_cancel", "bid_refill_open_ns"],
];
/// Per side: post prices generated, valued, out of reach, without a legal
/// quantity and left uncovered (`PostSideCoverage`).
const POST_FIELDS: [[&str; 4]; 2] = [
    ["ask_post_prices", "ask_post_valued", "ask_post_no_legal_quantity", "ask_post_uncovered"],
    ["bid_post_prices", "bid_post_valued", "bid_post_no_legal_quantity", "bid_post_uncovered"],
];

const _: () = assert!(GAP_COUNT <= u32::BITS as usize);
const CONDITIONAL_DEADLINE: &str = "Unknown: conditional execution deadline";
const QUEUE_BUDGET: &str = "Unknown: decision queue consumed the compute budget";
const SOLVER_BUDGET: &str = "Unknown: inventory solver resource admission stopped:";

fn unknown_gap(reason: &str) -> Gap {
    match reason {
        CONDITIONAL_DEADLINE => Gap::ConditionalDeadline,
        QUEUE_BUDGET => Gap::QueueBudget,
        r if r.starts_with(SOLVER_BUDGET) => Gap::SolverBudget,
        r if r.contains("unresolved command") || r.contains("pending generation")
            || r.contains("pending command") || r.contains("unresolved delivery") => Gap::CommandInFlight,
        r if r.contains("depth") => Gap::DepthMissing,
        r if r.contains("fee") => Gap::FeeMissing,
        r if r.starts_with("Unknown: path ") => Gap::PathMissing,
        _ => Gap::DecisionUnknown,
    }
}

fn bit(gap: Gap) -> u32 {
    1 << gap as usize
}

// A pending generation on the opposite side does not erase this
// side's actual scan. Preserve the wait as a concurrent cause and never
// infer a failed price search solely from the sibling's uncovered prices.
fn scan_gap_mask(scan: &mm_core::control::select::LiveScanCoverage, side: usize, pending: bool) -> u32 {
    let post = &scan.posts[side];
    let mut mask = if pending { bit(Gap::PendingEntry) } else { 0 };
    let s = 1 - side;
    let e = &scan.evidence;
    if e.no_service_by_side[s] > 0 { mask |= bit(Gap::NoService); }
    if e.funding_refused[s] > 0 { mask |= bit(Gap::FundingRefused); }
    if e.fee_omitted[s] > 0 { mask |= bit(Gap::FeeMissing); }
    if e.depth_omitted[s] > 0 { mask |= bit(Gap::DepthMissing); }
    if (!pending && e.locked_side[s]) || (pending && (e.conditional_book || e.pending_deferred != 0)) {
        mask |= bit(Gap::CommandInFlight);
    }
    if pending && e.locked_side[s] { return mask; }
    // The scan can stop before it reaches a side's prices.
    if post.uncovered > 0 || (!pending && post.prices == 0 && scan.prices_uncovered > 0) {
        mask |= bit(Gap::SearchUncovered);
    }
    mask
}

/// What held between two observations.
#[derive(Clone, Copy, Default)]
struct Held {
    economic_dual: Option<bool>,
    desired_dual: Option<bool>,
    desired_until_ns: u64,
    authorized: bool,
    quotes: [Quote; 2],
    /// Causes that hold for each empty side.
    causes: [u32; 2],
    position_abs: u64,
    long: bool,
    /// The last turn's drain ended at its bound, not at an empty queue.
    backlog: bool,
    /// The book is invalid or its feed unusable; the private or account
    /// facts are unusable (the `feed` and `account` gap conditions).
    feed_gap: bool,
    account_gap: bool,
    /// A halt is latched while a position is held; a reduce-only order is
    /// active; an attempt's outcome is unknown.
    halted_with_position: bool,
    reduce_order: bool,
    unknown_command: bool,
    /// The gates are open and the last applied decision chose a positive
    /// B, until the next decision note.
    positive_b: bool,
    /// The gates are open and the last applied decision either chose a
    /// positive B or valued the legal domain (it carries a live status) and
    /// kept the incumbent orders: the resting orders are those an
    /// estimated comparison left in place.
    valued: bool,
}

#[derive(Clone, Default)]
struct SideTotals {
    /// By `Quote`: empty, placing, changing, unverified, resting.
    quote_ns: [u64; 5],
    /// By `POST_FIELDS`.
    posts: [u64; 4],
    primary_ns: [u64; GAP_COUNT],
    concurrent_ns: [u64; GAP_COUNT],
    /// Empty time inside the authorized period with no cause set.
    uncaused_ns: u64,
    filled_refill_ns: u64,
    filled_refill_completed: u64,
    refills_after_fill: u64,
    refills_after_cancel: u64,
}

/// Counts of the ledger's bookings (`OperatingLedger::bookings`), in the
/// ledger's own units: notional in money atoms, cash in 10^-18 settlement
/// units. A late liquidity flag reclassifies the original fill in each
/// still-open aggregate that owns it. Only the fee delta and the count
/// of updates belong to the later booking.
#[derive(Clone, Default)]
struct Economics {
    fills: u64,
    maker_fills: u64,
    taker_fills: u64,
    unflagged_fills: u64,
    rebooked_fills: u64,
    maker_notional_atoms: i128,
    taker_notional_atoms: i128,
    unflagged_notional_atoms: i128,
    buy_notional_atoms: i128,
    sell_notional_atoms: i128,
    gross_cash_18: i128,
    fees_18: i128,
    funding_receipts: u64,
    funding_18: i128,
    other_cash_18: i128,
    capital_18: i128,
}

impl Economics {
    fn classify(&mut self, maker: Option<bool>, atoms: i128, reclassify: bool) {
        if reclassify {
            self.unflagged_fills -= 1;
            self.unflagged_notional_atoms -= atoms;
        }
        let (count, amount) = match maker {
            Some(true) => (&mut self.maker_fills, &mut self.maker_notional_atoms),
            Some(false) => (&mut self.taker_fills, &mut self.taker_notional_atoms),
            None => (&mut self.unflagged_fills, &mut self.unflagged_notional_atoms),
        };
        *count += 1;
        *amount = amount.saturating_add(atoms);
    }
}

/// Each positive decision cut contributes once regardless of the number
/// of correlated price/size proposals. Disjoint exposure is observable,
/// statistical independence is not.
#[derive(Clone, Default)]
struct PositiveCuts {
    previous: Option<[String;4]>,
    latest_start: Option<u64>,
    last_end: u64,
    count: u64,
    repeated_inputs: u64,
    disjoint: u64,
    unclassified: u64,
}
impl PositiveCuts {
    fn observe(&mut self, key: [&str;4], start: u64, clocks: Option<[u64;3]>) {
        self.count += 1;
        if let Some(previous) = &mut self.previous {
            if previous.each_ref().map(String::as_str) == key {
                self.repeated_inputs += 1;
            } else {
                for (v, text) in previous.iter_mut().zip(key) { text.clone_into(v); }
            }
        } else {
            self.previous = Some(key.map(str::to_owned));
        }
        let end = clocks.and_then(|[_,h,r]| start.checked_add(h)?.checked_add(r));
        let Some(end) = end.filter(|&end| end > start && self.latest_start.is_none_or(|t| t <= start)) else {
            self.unclassified += 1;
            return;
        };
        self.latest_start = Some(start);
        // Earliest finish on ordered starts. An overlapping, shorter
        // exposure replaces the last choice, freeing the next start.
        if start >= self.last_end {
            self.disjoint += 1;
            self.last_end = end;
        } else {
            self.last_end = self.last_end.min(end);
        }
    }
}

#[test]
fn repeated_inputs_are_distinct_from_overlapping_exposure() {
    let mut cuts = PositiveCuts::default();
    let a = ["orders","facts","model","value"];
    let b = ["orders","facts","revised","value"];
    cuts.observe(a, 1, Some([1,10,10]));
    cuts.observe(a, 2, Some([1,2,2]));
    cuts.observe(b, 6, Some([1,3,3]));
    cuts.observe(a, 7, None);
    cuts.observe(b, 5, Some([1,2,2]));
    assert_eq!((cuts.count,cuts.repeated_inputs,cuts.disjoint,cuts.unclassified), (5,1,2,2));
}

#[derive(Clone, Default)]
struct Totals {
    frames: [u64; 7],
    proposals_ready: u64,
    decisions_applied: u64,
    committed_commands: u64,
    attempts_finished: [u64; 5],
    handoffs: [u64; 5],
    responses: [u64; 5],
    depth_reason_ns: BTreeMap<&'static str, u64>,
    depth_ns: [u64; 5],
    scans: [u64; 32],
    economic_counts: [u64; 4],
    positive_cuts: PositiveCuts,
    market_cpu: [u64; 3],
    clock_changes: [u64; 3],
    previous_clocks: Option<[u64; 3]>,
    depth_scans: [u64; 5],
    peak_weight_ppm: u64,
    latest_scan: Option<mm_core::control::select::ScanEvidence>,
    elapsed_ns: u64,
    authorized_ns: u64,
    /// Authorized time with the book feed and the private/account facts
    /// usable (§6 可观测时段分母), and the authorized and observable time in
    /// which the last applied decision had chosen a positive B command (from
    /// that note to the next; a Keep of resting orders is not counted here).
    observable_authorized_ns: u64,
    positive_b_ns: u64,
    positive_b_observable_ns: u64,
    /// Authorized (and observable) time with an order of either side
    /// resting under a valued decision (`Held::valued`): a positive B
    /// command or an estimated Keep of the incumbent. With the above, the
    /// §6 有正 B 的可估覆盖 in time: the quotes the model chose and keeps.
    valued_quote_ns: u64,
    valued_quote_observable_ns: u64,
    sides: [SideTotals; 2],
    /// Both sides resting; both sides with an order in any state; neither.
    single_resting_ns: u64,
    no_resting_ns: u64,
    // Disjoint wall-time cells (bid, ask, positive applied decision).
    dual_by_position: BTreeMap<(bool, &'static str, &'static str, Option<bool>), u64>,
    economic_known_ns: u64,
    economic_dual_ns: u64,
    economic_dual_without_desired_ns: u64,
    desired_dual_without_resting_ns: u64,
    desired_dual_ns: u64,
    desired_known_ns: u64,
    joint_quotes: BTreeMap<(&'static str,&'static str,bool),u64>,
    positive_no_resting_ns: u64,
    interval_views: u64,
    renewal_paths: u64,
    renewal_query_ns: u64,
    duplicate_origins: u64,
    interval_query_ns: u64,
    flat_authorized_ns: u64,
    inventory_authorized_ns: u64,
    flat_both_resting_ns: u64,
    inventory_both_resting_ns: u64,
    reverse_resting_ns: u64,
    reverse_missing_ns: u64,
    reverse_gap_ns: [u64; GAP_COUNT],
    reverse_unknown_ns: u64,
    reverse_placing_ns: u64,
    reverse_changing_ns: u64,
    reverse_unverified_ns: u64,
    fills_reverse_observed: u64,
    fills_with_reverse_resting: u64,
    reverse_refill_ns: u64,
    reverse_refill_count: u64,
    reverse_closed_before_refill: u64,
    pair_funding_refused: u64,
    both_resting_ns: u64,
    both_present_ns: u64,
    none_present_ns: u64,
    /// |position| integrated over all observed time (lots × ns).
    position_abs_lot_ns: u128,
    decisions: u64,
    decisions_candidate: u64,
    decisions_baseline: u64,
    decisions_unknown: u64,
    unknown_ticker_ahead: u64,
    unknown_depth_other: u64,
    unknown_settlement: u64,
    unknown_clock_proof: u64,
    decisions_pending_entry: u64,
    unknown_immature: u64,
    unknown_fifo_level: u64,
    unknown_starting_depth: u64,
    unknown_fee_construction: u64,
    unknown_delivery: u64,
    unknown_horizon: u64,
    unknown_spread: u64,
    unknown_surface_cut: u64,
    unknown_pre_transition_touch: u64,
    unknown_path: u64,
    unknown_command_clock: u64,
    unknown_command_outcome: u64,
    unknown_conditional_deadline: u64,
    unknown_queue_budget: u64,
    unknown_solver_budget: u64,
    unknown_entry_queue: u64,
    unknown_stale_cut: u64,
    unknown_other: u64,

    decisions_refused: u64,
    decisions_superseded: u64,
    decisions_without_ingress: u64,
    decisions_missing_apply_clock: u64,
    decisions_inverted_ingress_clock: u64,
    decisions_blocked: u64,
    decisions_uncovered: u64,
    decision_peak_reserved_bytes: u64,
    local_reads: u64,
    local_rows: u64,
    observed_print_atoms: i128,
    ordinary_print_atoms: i128,
    available_print_atoms: i128,
    resting_print_atoms: i128,
    print_gaps: u64,
    unclassified_print_atoms: i128,
    paired_entry_atom_ns: i128,
    paired_entry_atoms: i128,
    holding_clock_errors: u64,
    /// The decisions' live status (`LiveStatus`, final design §2/§6): a
    /// positive B was chosen; the chosen one with the whole legal domain
    /// valued and its ranking proven; ranking unproven; search incomplete;
    /// a model dependency unidentified; a sign the error cannot fix; the
    /// whole domain valued with no possible positive B; and decisions
    /// recorded without a live status. Counts of decisions, whose rate
    /// follows the market's activity: the §6 coverage is the time-weighted
    /// `positive_b_ns` over `authorized_ns` / `observable_authorized_ns`.
    decisions_positive_b: u64,
    decisions_positive_b_proven: u64,
    decisions_ranking_unproven: u64,
    decisions_search_incomplete: u64,
    decisions_model_unidentified: u64,
    decisions_numerically_unresolved: u64,
    decisions_no_positive_edge: u64,
    decisions_without_live_status: u64,
    scan_prices_valued: u64,
    scan_prices_uncovered: u64,
    scan_quantities_valued: u64,
    scan_no_service: u64,
    scan_pair_quantities_domain: u64,
    scan_pair_quantities_valued: u64,
    scan_pair_nonpositive_leg: u64,
    scan_pair_positive_mixed: u64,
    scan_pair_crossed: u64,
    scan_terminal_fee_missing: u64,
    scan_reverse_queue_missing: u64,
    scan_quote_fee_missing: u64,
    scan_terminal_unavailable: u64,
    scan_score_unavailable: u64,
    scan_weighted: u64,
    scan_legal_refused: u64,
    all_priced: mm_core::control::select::PricedTotals,
    scan_positive_gain: u64,
    scan_mandate_refused: u64,
    scan_unsafe_pair: u64,
    scan_nonpositive_gain: u64,
    scan_numerical_gain: u64,
    /// Direct enumeration cost (final design §6.1): plans of the covered
    /// legal domain, plans reached, plans refused by the gates, and the
    /// enumeration's own time; `scan_elapsed_ns / scan_plans_visited` is
    /// the measured cost of one stage + project + lookup.
    scan_plans_domain: u64,
    scan_plans_visited: u64,
    scan_plans_refused: u64,
    /// Of `scan_plans_refused`, those the request windows (the current
    /// quota) refused: a plan-level count of live decisions, not by side.
    scan_plans_quota_refused: u64,
    cut_to_diff_samples: u64,
    cut_to_diff_missing: u64,
    scan_positive_ended: u64,
    scan_elapsed_ns: u64,
    omissions: u64,
    sends: u64,
    sends_without_response: u64,
    certified_sends_without_ingress: u64,
    writes_not_sent: u64,
    /// Sent Posts and Amendments whose effect the exchange proved (the
    /// private order event's `effective_ms`, placed on the local clock by
    /// the server clock proof: `send_to_effect_{lower,upper}`), and those
    /// that ended without such a proof (rejected, unknown, no effect time,
    /// or no clock proof covering it). ACK is not effect (final design
    /// final design "Binance 连接").
    effects_proven: u64,
    effects_unproven: u64,
    economics: Economics,
    /// Time in a backlog (`note_ingress`), its episodes, and the public
    /// records shed.
    backlog_ns: u64,
    backlog_episodes: u64,
    shed_records: u64,
    /// All observed time, whether or not a side was empty, with the book
    /// feed not usable and with the private or account facts not usable,
    /// and how often each began.
    feed_gap_ns: u64,
    feed_gap_episodes: u64,
    account_gap_ns: u64,
    account_gap_episodes: u64,
    /// Inventory lots opened and closed by the ledger's fills, first in
    /// first out, and the lot time of the closed ones.
    opened_lots: u64,
    closed_lots: u64,
    closed_lot_ns: u128,
    /// The closed pairs: their buy and sell notional and the spread
    /// (sell − buy), money atoms. Lots held when the run began are opened
    /// at the Official Mark of then: closing them is the change of their
    /// mark value (`inherited_close_atoms`), not a passive spread.
    paired_buy_notional_atoms: i128,
    paired_sell_notional_atoms: i128,
    paired_spread_atoms: i128,
    inherited_closed_lots: u64,
    inherited_close_atoms: i128,
    /// Lots closed whose opening has no price (held when the run began
    /// without an Official Mark), and booked fills the ledger could not
    /// return: the attribution of a window with either is not checked.
    unpriced_closed_lots: u64,
    unresolved_fills: u64,
    booking_read_errors: u64,
    /// Windows after which the lots were anchored again to the ledger's
    /// position at the Official Mark, because they no longer matched it or
    /// held a lot without a price: the attribution across one is not
    /// checked.
    attribution_reanchors: u64,
    halted_with_position_ns: u64,
    reduce_order_ns: u64,
    unknown_command_ns: u64,
    /// "相关状态变化 → 实际重估" (#408 有效决策). A relevant change is a
    /// change of what a decision binds: the execution signature (orders and
    /// commands) or the economic observation (market and account facts),
    /// seen at the end of a turn while the gates are open and no command is
    /// in flight, or before the application of a record evaluated at the
    /// state it was applied to. Changes before the last one is valued merge
    /// into one episode. An episode ends once: revalued (`revaluations`)
    /// when a record the engine applied valued its latest state (latency to
    /// that application; 0 for a change opened and ended in the same turn),
    /// also when that record's own commands then close the gates; or
    /// dropped when the gates close with no record of the turn having
    /// valued it. So revaluations + dropped + open ≤ change_episodes.
    relevant_changes: u64,
    change_episodes: u64,
    changes_merged: u64,
    revaluations: u64,
    change_episodes_dropped: u64,
}
impl Totals {
    fn accrue(&mut self, held: &Held, dt: u64) {
        self.elapsed_ns = self.elapsed_ns.saturating_add(dt);
        self.position_abs_lot_ns = self
            .position_abs_lot_ns
            .saturating_add(u128::from(held.position_abs) * u128::from(dt));
        for (holds, total) in [
            (held.backlog, &mut self.backlog_ns),
            (held.feed_gap, &mut self.feed_gap_ns),
            (held.account_gap, &mut self.account_gap_ns),
            (held.halted_with_position, &mut self.halted_with_position_ns),
            (held.reduce_order, &mut self.reduce_order_ns),
            (held.unknown_command, &mut self.unknown_command_ns),
        ] {
            if holds {
                *total = total.saturating_add(dt);
            }
        }
        if !held.authorized {
            return;
        }
        self.authorized_ns = self.authorized_ns.saturating_add(dt);
        if !held.feed_gap && !held.account_gap {
            self.observable_authorized_ns = self.observable_authorized_ns.saturating_add(dt);
            if held.positive_b {
                self.positive_b_observable_ns = self.positive_b_observable_ns.saturating_add(dt);
            }
        }
        if held.positive_b {
            self.positive_b_ns = self.positive_b_ns.saturating_add(dt);
        }
        if held.valued && held.quotes.contains(&Quote::Resting) {
            self.valued_quote_ns = self.valued_quote_ns.saturating_add(dt);
            if !held.feed_gap && !held.account_gap {
                self.valued_quote_observable_ns = self.valued_quote_observable_ns.saturating_add(dt);
            }
        }
        for side in [ASK, BID] {
            let totals = &mut self.sides[side];
            let quote = held.quotes[side];
            totals.quote_ns[quote as usize] = totals.quote_ns[quote as usize].saturating_add(dt);
            if quote != Quote::Empty {
                continue;
            }
            let causes = held.causes[side];
            let primary = causes.trailing_zeros() as usize;
            if primary < GAP_COUNT {
                totals.primary_ns[primary] = totals.primary_ns[primary].saturating_add(dt);
            } else {
                totals.uncaused_ns = totals.uncaused_ns.saturating_add(dt);
            }
            for cause in 0..GAP_COUNT {
                if causes & (1 << cause) != 0 {
                    totals.concurrent_ns[cause] = totals.concurrent_ns[cause].saturating_add(dt);
                }
            }
        }
        let state = |side:usize| match held.quotes[side] {
            Quote::Resting=>"resting",
            Quote::Unverified=>"unverified",
            Quote::Placing=>"placing",
            Quote::Changing=>"changing",
            Quote::Empty=>GAP_NAMES.get(held.causes[side].trailing_zeros() as usize)
                .copied().unwrap_or("unattributed"),
        };
        if dt>0 {
            let key = (held.position_abs != 0, state(BID), state(ASK), held.desired_dual);
            let duration = self.dual_by_position.entry(key).or_default();
            *duration = duration.saturating_add(dt);
            if held.economic_dual.is_some() {
                self.economic_known_ns = self.economic_known_ns.saturating_add(dt);
            }
            if held.economic_dual == Some(true) {
                self.economic_dual_ns = self.economic_dual_ns.saturating_add(dt);
                if held.desired_dual != Some(true) {
                    self.economic_dual_without_desired_ns = self.economic_dual_without_desired_ns.saturating_add(dt);
                }
            }
            if held.desired_dual == Some(true) && held.quotes != [Quote::Resting;2] {
                self.desired_dual_without_resting_ns = self.desired_dual_without_resting_ns.saturating_add(dt);
            }
            if let Some(dual) = held.desired_dual {
                self.desired_known_ns = self.desired_known_ns.saturating_add(dt);
                if dual { self.desired_dual_ns = self.desired_dual_ns.saturating_add(dt); }
            }
            let cell=self.joint_quotes.entry((state(BID),state(ASK),held.positive_b)).or_default();
            *cell=cell.saturating_add(dt);
        }
        let present = held.quotes.map(|quote| quote != Quote::Empty);
        if held.quotes == [Quote::Resting; 2] {
            self.both_resting_ns = self.both_resting_ns.saturating_add(dt);
        } else if held.quotes.contains(&Quote::Resting) {
            self.single_resting_ns = self.single_resting_ns.saturating_add(dt);
        } else {
            self.no_resting_ns = self.no_resting_ns.saturating_add(dt);
            if held.positive_b {
                self.positive_no_resting_ns=self.positive_no_resting_ns.saturating_add(dt);
            }
        }
        if held.position_abs == 0 {
            self.flat_authorized_ns = self.flat_authorized_ns.saturating_add(dt);
            if held.quotes == [Quote::Resting; 2] {
                self.flat_both_resting_ns = self.flat_both_resting_ns.saturating_add(dt);
            }
        } else {
            self.inventory_authorized_ns = self.inventory_authorized_ns.saturating_add(dt);
            if held.quotes == [Quote::Resting; 2] {
                self.inventory_both_resting_ns = self.inventory_both_resting_ns.saturating_add(dt);
            }
            let reverse = if held.long { ASK } else { BID };
            if held.quotes[reverse] == Quote::Resting {
                self.reverse_resting_ns = self.reverse_resting_ns.saturating_add(dt);
            } else {
                self.reverse_missing_ns = self.reverse_missing_ns.saturating_add(dt);
                let counter = match held.quotes[reverse] {
                    Quote::Placing => &mut self.reverse_placing_ns,
                    Quote::Changing => &mut self.reverse_changing_ns,
                    Quote::Unverified => &mut self.reverse_unverified_ns,
                    Quote::Empty => self.reverse_gap_ns.get_mut(held.causes[reverse].trailing_zeros() as usize)
                        .unwrap_or(&mut self.reverse_unknown_ns),
                    Quote::Resting => unreachable!(),
                };
                *counter = counter.saturating_add(dt);
            }
        }
        if present == [true; 2] {
            self.both_present_ns = self.both_present_ns.saturating_add(dt);
        }
        if present == [false; 2] {
            self.none_present_ns = self.none_present_ns.saturating_add(dt);
        }
    }
    /// The non-zero totals by field name. A field left out is zero.
    // Unit ratios are omitted for empty denominators. Flow and wealth
    // use the same wall-time ledger interval including stop reductions.
    fn continuous(&self, open: &Wealth, close: &Wealth, out: &mut Vec<(&'static str,i128)>) {
        let both = self.both_resting_ns;
        let any = both.saturating_add(self.single_resting_ns);
        for (key,n,d) in [
            ("economic_known_authorized_ppm",self.economic_known_ns,self.authorized_ns),
            ("economic_dual_authorized_ppm",self.economic_dual_ns,self.authorized_ns),
            ("desired_known_authorized_ppm",self.desired_known_ns,self.authorized_ns),
            ("desired_dual_authorized_ppm",self.desired_dual_ns,self.authorized_ns),
            ("desired_dual_ppm",self.desired_dual_ns,self.desired_known_ns),
            ("both_resting_ppm",both,self.authorized_ns),
            ("single_resting_ppm",self.single_resting_ns,self.authorized_ns),
            ("no_resting_ppm",self.no_resting_ns,self.authorized_ns),
            ("any_resting_ppm",any,self.authorized_ns),
            ("flat_both_resting_ppm",self.flat_both_resting_ns,self.flat_authorized_ns),
            ("inventory_both_resting_ppm",self.inventory_both_resting_ns,self.inventory_authorized_ns),
            ("reverse_resting_ppm",self.reverse_resting_ns,self.inventory_authorized_ns),
            ("fills_with_reverse_ppm",self.fills_with_reverse_resting,self.fills_reverse_observed),
        ] {
            if d > 0 { out.push((key,i128::from(n)*1_000_000/i128::from(d))); }
        }
        let e = &self.economics;
        if self.booking_read_errors != 0 || open.factor != close.factor || close.factor <= 0 { return; }
        let scale = close.factor;
        let per_second = |v:i128,ns:u64| v.checked_mul(1_000_000_000)?.checked_div(i128::from(ns));
        if e.unflagged_fills == 0 && e.maker_notional_atoms >= 0
            && let Some(maker) = e.maker_notional_atoms.checked_mul(scale)
        {
            for (key,ns) in [("maker_per_second_18",self.elapsed_ns),("maker_per_resting_second_18",any)] {
                if let Some(rate) = per_second(maker,ns) { out.push((key,rate)); }
            }
        }
        if let Some(delta) = close.marked_18.zip(open.marked_18).and_then(|(b,a)| b.checked_sub(a)) {
            if let Some(rate) = per_second(delta,self.elapsed_ns) {
                out.push(("net_wealth_per_second_18",rate));
            }
            if let Some(volume) = e.buy_notional_atoms.checked_add(e.sell_notional_atoms)
                .and_then(|n| n.checked_mul(scale)).filter(|n| *n > 0)
                && let Some(ppb) = delta.checked_mul(1_000_000_000).and_then(|n| n.checked_div(volume))
            {
                out.push(("net_wealth_per_notional_ppb",ppb));
            }
        }
    }

    fn fields(&self, out: &mut Vec<(&'static str, i128)>) {
        let mut put = |name: &'static str, value: i128| {
            if value != 0 {
                out.push((name, value));
            }
        };
        for (name, count) in ["depth_snapshot_frames", "depth_delta_frames", "agg_trade_frames",
            "ticker_frames", "mark_frames", "public_decode_errors", "private_frames"].into_iter().zip(self.frames) {
            put(name, count.into());
        }
        for (name, ns) in ["depth_unknown_ns", "depth_aligned_ns", "depth_ticker_lead_ns",
            "depth_service_lead_ns", "depth_both_lead_ns"].into_iter().zip(self.depth_ns) {
            put(name, ns.into());
        }
        for (name, value) in ["depth_unavailable_scans", "depth_aligned_scans",
            "depth_ticker_lead_scans", "depth_service_lead_scans", "depth_both_lead_scans"]
            .into_iter().zip(self.depth_scans) {
            put(name, value.into());
        }
        for (name, value) in ["partial_depth_scans", "exit_uncovered", "matched_paths_sum",
            "ess_milli_sum", "scans_with_matches", "excluded_horizon", "excluded_release",
            "excluded_lag", "excluded_spread", "excluded_working_price", "missing_post", "missing_cancel", "missing_amend",
            "post_time_unknown", "cancel_time_unknown", "amend_time_unknown",
            "post_outcome_unknown", "cancel_outcome_unknown", "amend_outcome_unknown",
            "depth_omitted_bid", "depth_omitted_ask", "joint_prices_bid", "joint_prices_ask",
            "pair_blocked_bid", "pair_blocked_ask", "single_illegal", "single_unknown",
            "single_nonpositive", "single_numerical", "scans_with_economics", "scans_with_fills", "weighted_paths_sum"]
            .into_iter().zip(self.scans) {
            put(name, value.into());
        }
        for (name, v) in ["scan_positive_cash_over_keep", "scan_positive_utility", "scan_fifo_atoms", "scan_fifo_classes"].into_iter().zip(self.economic_counts) {
            put(name, v.into());
        }
        for (name, v) in ["scan_lag_changes", "scan_hold_changes", "scan_release_changes"].into_iter().zip(self.clock_changes) {
            put(name, v.into());
        }
        for (name, v) in ["market_cpu_samples", "market_apply_cpu_ns", "market_max_apply_cpu_ns"].into_iter().zip(self.market_cpu) {
            put(name, v.into());
        }
        put("scan_peak_weight_ppm", self.peak_weight_ppm.into());
        put("proposals_ready", self.proposals_ready.into());
        put("decisions_applied", self.decisions_applied.into());
        put("committed_commands", self.committed_commands.into());
        for (i, [attempt, sent, response]) in [
            ["post_attempt_finished", "post_sent", "post_response"],
            ["cancel_attempt_finished", "cancel_sent", "cancel_response"],
            ["amend_attempt_finished", "amend_sent", "amend_response"],
            ["reduce_attempt_finished", "reduce_sent", "reduce_response"],
            ["unattributed_attempt_finished", "unattributed_sent", "unattributed_response"],
        ].into_iter().enumerate() {
            put(attempt, self.attempts_finished[i].into());
            put(sent, self.handoffs[i].into());
            put(response, self.responses[i].into());
        }
        put("unauthorized_ns", i128::from(self.elapsed_ns - self.authorized_ns));
        put("observable_authorized_ns", i128::from(self.observable_authorized_ns));
        put("positive_b_ns", i128::from(self.positive_b_ns));
        put("positive_b_observable_ns", i128::from(self.positive_b_observable_ns));
        put("valued_quote_ns", i128::from(self.valued_quote_ns));
        put("valued_quote_observable_ns", i128::from(self.valued_quote_observable_ns));
        for side in [ASK, BID] {
            let totals = &self.sides[side];
            for (name, ns) in QUOTE_FIELDS[side].iter().zip(totals.quote_ns) {
                put(name, i128::from(ns));
            }
            let mut classes = [0u64; GAP_CLASS_COUNT];
            classes[GAP_UNATTRIBUTED] = totals.uncaused_ns;
            for (cause, (primary, concurrent)) in GAP_FIELDS[side].iter().enumerate() {
                put(primary, i128::from(totals.primary_ns[cause]));
                put(concurrent, i128::from(totals.concurrent_ns[cause]));
                let class = &mut classes[gap_class(cause)];
                *class = class.saturating_add(totals.primary_ns[cause]);
            }
            for (name, ns) in GAP_CLASS_FIELDS[side].iter().zip(classes) {
                put(name, i128::from(ns));
            }
            put(if side == ASK { "ask_fill_to_resting_ns" } else { "bid_fill_to_resting_ns" }, totals.filled_refill_ns.into());
            put(if side == ASK { "ask_fill_to_resting_count" } else { "bid_fill_to_resting_count" }, totals.filled_refill_completed.into());
            put(REFILL_FIELDS[side][0], i128::from(totals.refills_after_fill));
            put(REFILL_FIELDS[side][1], i128::from(totals.refills_after_cancel));
            for (name, count) in POST_FIELDS[side].iter().zip(totals.posts) {
                put(name, i128::from(count));
            }
        }
        put("backlog_ns", i128::from(self.backlog_ns));
        put("backlog_episodes", i128::from(self.backlog_episodes));
        put("shed_records", i128::from(self.shed_records));
        put("feed_gap_ns", i128::from(self.feed_gap_ns));
        put("feed_gap_episodes", i128::from(self.feed_gap_episodes));
        put("account_gap_ns", i128::from(self.account_gap_ns));
        put("account_gap_episodes", i128::from(self.account_gap_episodes));
        put("opened_lots", i128::from(self.opened_lots));
        put("closed_lots", i128::from(self.closed_lots));
        put("closed_lot_ns", i128::try_from(self.closed_lot_ns).unwrap_or(i128::MAX));
        put("paired_buy_notional_atoms", self.paired_buy_notional_atoms);
        put("paired_sell_notional_atoms", self.paired_sell_notional_atoms);
        put("paired_spread_atoms", self.paired_spread_atoms);
        put("inherited_closed_lots", i128::from(self.inherited_closed_lots));
        put("inherited_close_atoms", self.inherited_close_atoms);
        put("unpriced_closed_lots", i128::from(self.unpriced_closed_lots));
        put("unresolved_fills", i128::from(self.unresolved_fills));
        put("booking_read_errors", i128::from(self.booking_read_errors));
        put("attribution_reanchors", i128::from(self.attribution_reanchors));
        put("halted_with_position_ns", i128::from(self.halted_with_position_ns));
        put("reduce_order_ns", i128::from(self.reduce_order_ns));
        put("unknown_command_ns", i128::from(self.unknown_command_ns));
        put("relevant_changes", i128::from(self.relevant_changes));
        put("change_episodes", i128::from(self.change_episodes));
        put("changes_merged", i128::from(self.changes_merged));
        put("revaluations", i128::from(self.revaluations));
        put("change_episodes_dropped", i128::from(self.change_episodes_dropped));
        put("single_resting_ns", i128::from(self.single_resting_ns));
        put("no_resting_ns", i128::from(self.no_resting_ns));
        put("positive_no_resting_ns",i128::from(self.positive_no_resting_ns));
        put("renewal_paths",self.renewal_paths.into());
        put("renewal_query_ns",self.renewal_query_ns.into());
        put("interval_views",i128::from(self.interval_views));
        put("duplicate_origins",i128::from(self.duplicate_origins));
        put("interval_query_ns",i128::from(self.interval_query_ns));
        put("flat_authorized_ns", i128::from(self.flat_authorized_ns));
        put("inventory_authorized_ns", i128::from(self.inventory_authorized_ns));
        put("flat_both_resting_ns", i128::from(self.flat_both_resting_ns));
        put("inventory_both_resting_ns", i128::from(self.inventory_both_resting_ns));
        put("reverse_resting_ns", i128::from(self.reverse_resting_ns));
        put("reverse_missing_ns", i128::from(self.reverse_missing_ns));
        for (field, ns) in REVERSE_GAP_FIELDS.into_iter().zip(self.reverse_gap_ns) {
            put(field, i128::from(ns));
        }
        put("reverse_unknown_ns", i128::from(self.reverse_unknown_ns));
        put("reverse_placing_ns", i128::from(self.reverse_placing_ns));
        put("reverse_changing_ns", i128::from(self.reverse_changing_ns));
        put("reverse_unverified_ns", i128::from(self.reverse_unverified_ns));
        put("fills_reverse_observed", i128::from(self.fills_reverse_observed));
        put("fills_with_reverse_resting", i128::from(self.fills_with_reverse_resting));
        put("reverse_refill_ns", i128::from(self.reverse_refill_ns));
        put("reverse_refill_count", i128::from(self.reverse_refill_count));
        put("reverse_closed_before_refill", i128::from(self.reverse_closed_before_refill));
        put("pair_funding_refused", i128::from(self.pair_funding_refused));
        put("economic_known_ns",i128::from(self.economic_known_ns));
        put("economic_dual_ns",i128::from(self.economic_dual_ns));
        put("economic_dual_without_desired_ns",i128::from(self.economic_dual_without_desired_ns));
        put("desired_dual_without_resting_ns",i128::from(self.desired_dual_without_resting_ns));
        put("desired_dual_ns",i128::from(self.desired_dual_ns));
        put("desired_known_ns",i128::from(self.desired_known_ns));
        put("both_resting_ns", i128::from(self.both_resting_ns));
        put("both_present_ns", i128::from(self.both_present_ns));
        put("none_present_ns", i128::from(self.none_present_ns));
        put("position_abs_lot_ns", i128::try_from(self.position_abs_lot_ns).unwrap_or(i128::MAX));
        put("decisions", i128::from(self.decisions));
        put("decisions_candidate", i128::from(self.decisions_candidate));
        put("decisions_baseline", i128::from(self.decisions_baseline));
        put("decisions_unknown", i128::from(self.decisions_unknown));
        put("unknown_ticker_ahead", i128::from(self.unknown_ticker_ahead));
        put("unknown_depth_other", i128::from(self.unknown_depth_other));
        put("unknown_settlement", i128::from(self.unknown_settlement));
        put("unknown_clock_proof", i128::from(self.unknown_clock_proof));
        put("decisions_pending_entry", i128::from(self.decisions_pending_entry));
        put("unknown_immature", i128::from(self.unknown_immature));
        put("unknown_fifo_level", i128::from(self.unknown_fifo_level));
        put("unknown_starting_depth", i128::from(self.unknown_starting_depth));
        put("unknown_fee_construction", i128::from(self.unknown_fee_construction));
        put("unknown_delivery", i128::from(self.unknown_delivery));
        put("unknown_horizon", i128::from(self.unknown_horizon));
        put("unknown_spread", i128::from(self.unknown_spread));
        put("unknown_surface_cut", i128::from(self.unknown_surface_cut));
        put("unknown_pre_transition_touch", i128::from(self.unknown_pre_transition_touch));
        put("unknown_path", i128::from(self.unknown_path));
        put("unknown_command_clock", self.unknown_command_clock.into());
        put("unknown_command_outcome", self.unknown_command_outcome.into());
        put("unknown_conditional_deadline", self.unknown_conditional_deadline.into());
        put("unknown_queue_budget", self.unknown_queue_budget.into());
        put("unknown_solver_budget", self.unknown_solver_budget.into());
        put("unknown_entry_queue", self.unknown_entry_queue.into());
        put("unknown_stale_cut", self.unknown_stale_cut.into());
        put("unknown_other", i128::from(self.unknown_other));

        put("decisions_refused", i128::from(self.decisions_refused));
        put("decisions_superseded", i128::from(self.decisions_superseded));
        put("decisions_blocked", i128::from(self.decisions_blocked));
        put("decision_peak_reserved_bytes", i128::from(self.decision_peak_reserved_bytes));
        put("local_reads", i128::from(self.local_reads));
        put("local_rows", i128::from(self.local_rows));
        put("observed_print_atoms", self.observed_print_atoms);
        put("ordinary_print_atoms", self.ordinary_print_atoms);
        put("available_print_atoms", self.available_print_atoms);
        put("resting_print_atoms", self.resting_print_atoms);
        put("unclassified_print_atoms", self.unclassified_print_atoms);
        put("print_gaps", i128::from(self.print_gaps));
        put("paired_entry_atom_ns", self.paired_entry_atom_ns);
        put("paired_entry_atoms", self.paired_entry_atoms);
        if self.paired_entry_atoms > 0 && self.holding_clock_errors == 0 {
            put("paired_notional_weighted_holding_ns", self.paired_entry_atom_ns / self.paired_entry_atoms);
        }
        put("holding_clock_errors", i128::from(self.holding_clock_errors));
        put("decisions_uncovered", i128::from(self.decisions_uncovered));
        put("decisions_positive_b", i128::from(self.decisions_positive_b));
        put("decisions_positive_b_proven", i128::from(self.decisions_positive_b_proven));
        put("decisions_ranking_unproven", i128::from(self.decisions_ranking_unproven));
        put("decisions_search_incomplete", i128::from(self.decisions_search_incomplete));
        put("decisions_model_unidentified", i128::from(self.decisions_model_unidentified));
        put("decisions_numerically_unresolved", i128::from(self.decisions_numerically_unresolved));
        put("decisions_no_positive_edge", i128::from(self.decisions_no_positive_edge));
        put("decisions_without_live_status", i128::from(self.decisions_without_live_status));
        put("scan_prices_valued", i128::from(self.scan_prices_valued));
        put("scan_prices_uncovered", i128::from(self.scan_prices_uncovered));
        put("scan_quantities_valued", i128::from(self.scan_quantities_valued));
        put("scan_no_service", i128::from(self.scan_no_service));
        put("scan_pair_quantities_domain", i128::from(self.scan_pair_quantities_domain));
        put("scan_pair_quantities_valued", i128::from(self.scan_pair_quantities_valued));
        put("scan_pair_nonpositive_leg", i128::from(self.scan_pair_nonpositive_leg));
        put("scan_pair_positive_mixed", i128::from(self.scan_pair_positive_mixed));
        put("scan_pair_crossed", i128::from(self.scan_pair_crossed));
        put("scan_terminal_fee_missing", i128::from(self.scan_terminal_fee_missing));
        put("scan_reverse_queue_missing", i128::from(self.scan_reverse_queue_missing));
        put("scan_quote_fee_missing", i128::from(self.scan_quote_fee_missing));
        put("scan_terminal_unavailable", i128::from(self.scan_terminal_unavailable));
        put("scan_score_unavailable", i128::from(self.scan_score_unavailable));
        put("scan_weighted", self.scan_weighted.into());
        put("positive_utility_cuts", self.positive_cuts.count.into());
        put("positive_repeated_inputs", self.positive_cuts.repeated_inputs.into());
        put("positive_disjoint_exposures", self.positive_cuts.disjoint.into());
        put("positive_exposure_unknown", self.positive_cuts.unclassified.into());
        put("scan_legal_refused", i128::from(self.scan_legal_refused));
        put("priced_rows",self.all_priced.rows.into());
        put("priced_pairs",self.all_priced.pairs.into());
        put("priced_incomplete_service",self.all_priced.incomplete_service.into());
        put("priced_positive_hold",self.all_priced.positive_hold.into());
        put("priced_positive_marked",self.all_priced.positive_marked.into());
        put("priced_positive_final",self.all_priced.positive_final.into());
        put("priced_lost_to_terminal",self.all_priced.lost_to_terminal.into());
        put("priced_lost_to_dispatch",self.all_priced.lost_to_dispatch.into());
        for (i, (sum, missing)) in [
            ("priced_entry_pico","priced_entry_missing"),
            ("priced_move_pico","priced_move_missing"),
            ("priced_fresh_reverse_pico","priced_fresh_reverse_missing"),
            ("priced_inherited_reverse_pico","priced_inherited_reverse_missing"),
            ("priced_maker_fee_pico","priced_maker_fee_missing"),
            ("priced_terminal_fee_pico","priced_terminal_fee_missing"),
            ("priced_stress_pico","priced_stress_missing"),
            ("priced_cash_over_keep_pico","priced_cash_over_keep_missing"),
            ("priced_hold_gain_pico","priced_hold_gain_missing"),
            ("priced_marked_gain_pico","priced_marked_gain_missing"),
            ("priced_gain_pico","priced_gain_missing"),
            ("priced_second_write_pico","priced_second_write_missing"),
            ("priced_both_sent_gain_pico","priced_both_sent_gain_missing"),
            ("priced_dispatch_delta_pico","priced_dispatch_delta_missing"),
            ("priced_service_edge_pico","priced_service_edge_missing"),
            ("priced_service_move_pico","priced_service_move_missing"),
            ("priced_lot_seconds_pico","priced_lot_seconds_missing"),
            ("priced_residual_pico","priced_residual_missing"),
            ("priced_avoided_sweep_pico","priced_avoided_sweep_missing"),
            ("priced_renewal_loss_pico","priced_renewal_loss_missing"),
            ("priced_renewal_lot_seconds_pico","priced_renewal_lot_seconds_missing"),
            ("priced_capital_rate_pico","priced_capital_rate_missing"),
            ("priced_renewal_gain_pico","priced_renewal_gain_missing"),
        ].into_iter().enumerate() {
            put(sum, self.all_priced.sums_pico[i]);
            put(missing, self.all_priced.missing[i].into());
        }
        put("scan_positive_gain", i128::from(self.scan_positive_gain));
        put("scan_mandate_refused", i128::from(self.scan_mandate_refused));
        put("scan_unsafe_pair", i128::from(self.scan_unsafe_pair));
        put("scan_nonpositive_gain", i128::from(self.scan_nonpositive_gain));
        put("scan_numerical_gain", i128::from(self.scan_numerical_gain));
        put("scan_plans_domain", i128::from(self.scan_plans_domain));
        put("scan_plans_visited", i128::from(self.scan_plans_visited));
        put("scan_plans_refused", i128::from(self.scan_plans_refused));
        put("scan_plans_quota_refused", i128::from(self.scan_plans_quota_refused));
        put("scan_positive_ended", i128::from(self.scan_positive_ended));
        put("cut_to_diff_samples", i128::from(self.cut_to_diff_samples));
        put("cut_to_diff_missing", i128::from(self.cut_to_diff_missing));
        if self.elapsed_ns > 0 {
            put("valuations_per_second_milli", i128::from(self.scan_quantities_valued)
                * 1_000_000_000_000 / i128::from(self.elapsed_ns));
        }
        put("scan_elapsed_ns", i128::from(self.scan_elapsed_ns));
        put("omissions", i128::from(self.omissions));
        put("sends", i128::from(self.sends));
        put("sends_without_response", i128::from(self.sends_without_response));
        put("decisions_without_ingress", i128::from(self.decisions_without_ingress));
        put("decisions_missing_apply_clock", i128::from(self.decisions_missing_apply_clock));
        put("decisions_inverted_ingress_clock", i128::from(self.decisions_inverted_ingress_clock));
        put("certified_sends_without_ingress", i128::from(self.certified_sends_without_ingress));
        put("writes_not_sent", i128::from(self.writes_not_sent));
        put("effects_proven", i128::from(self.effects_proven));
        put("effects_unproven", i128::from(self.effects_unproven));
        let e = &self.economics;
        put("fills", i128::from(e.fills));
        put("maker_fills", i128::from(e.maker_fills));
        put("taker_fills", i128::from(e.taker_fills));
        put("unflagged_fills", i128::from(e.unflagged_fills));
        put("rebooked_fills", i128::from(e.rebooked_fills));
        put("maker_notional_atoms", e.maker_notional_atoms);
        put("taker_notional_atoms", e.taker_notional_atoms);
        put("unflagged_notional_atoms", e.unflagged_notional_atoms);
        put("buy_notional_atoms", e.buy_notional_atoms);
        put("sell_notional_atoms", e.sell_notional_atoms);
        put("gross_cash_18", e.gross_cash_18);
        put("fees_18", e.fees_18);
        put("funding_receipts", i128::from(e.funding_receipts));
        put("funding_18", e.funding_18);
        put("other_cash_18", e.other_cash_18);
        put("capital_18", e.capital_18);
    }
}

/// The ledger's exact trading cash and, when an official Mark is known, its
/// exact marked trading wealth (10^-18 settlement units, capital flows out),
/// with the mark value of the open lots over their opening prices.
#[derive(Clone, Copy, Default)]
struct Wealth {
    cash_18: Option<i128>,
    marked_18: Option<i128>,
    /// The ledger's margin occupied integrated over time (atoms × ns).
    capital_atom_ns: i128,
    opening_sequence: Option<u64>,
    /// Marked position less the signed opening cost, in 10^-18 money units.
    unpaired_18: Option<i128>,
    /// The lots built from the ledger's fills are the ledger's position,
    /// and the operating ledger books fills (`OperatingLedger::bookings`).
    inventory_matches: bool,
    projecting: bool,
    /// 10^-18 settlement units in one money atom.
    factor: i128,
}
impl Wealth {
    /// The change since `open`, and the check of the attribution of
    /// final design §6 (已配对价差与未配对库存): passive pairs + inherited closes + change of the
    /// unpaired mark value − fees + Funding + other trading cash equals the
    /// change of exact trading cash plus the change of the position's mark
    /// value. It is checked when both ends have a Mark, every lot has a
    /// price, the lots match the ledger's position and the ledger booked
    /// every fill between them.
    fn change(&self, open: &Self, totals: &Totals, out: &mut Vec<(&'static str, i128)>) {
        let same_period = self.opening_sequence == open.opening_sequence;
        if same_period && self.capital_atom_ns != open.capital_atom_ns
            && let Some(change) = self.capital_atom_ns.checked_sub(open.capital_atom_ns)
        {
            out.push(("capital_atom_ns", change));
        }
        let delta = |end: Option<i128>, start: Option<i128>| end?.checked_sub(start?);
        if let Some(change) = delta(self.cash_18, open.cash_18) {
            out.push(("trading_cash_change_18", change));
        }
        let wealth = delta(self.marked_18, open.marked_18);
        out.push(("wealth_marked", i128::from(wealth.is_some())));
        if let Some(change) = wealth {
            out.push(("trading_wealth_change_18", change));
        }
        let unpaired = delta(self.unpaired_18, open.unpaired_18);
        if let Some(change) = unpaired {
            out.push(("unpaired_mtm_change_18", change));
        }
        let checked = same_period && self.inventory_matches && open.inventory_matches
            && self.projecting && open.projecting
            && totals.unpriced_closed_lots == 0 && totals.unresolved_fills == 0
            && totals.attribution_reanchors == 0 && totals.booking_read_errors == 0;
        let residual = || {
            let e = &totals.economics;
            let attributed = totals.paired_spread_atoms.checked_add(totals.inherited_close_atoms)?
                .checked_mul(self.factor)?.checked_add(unpaired?)?.checked_sub(e.fees_18)?
                .checked_add(e.funding_18)?.checked_add(e.other_cash_18)?;
            wealth?.checked_sub(attributed)
        };
        if checked && let Some(value) = residual() {
            out.push(("attribution_checked", 1));
            out.push(("attribution_residual_18", value));
        } else {
            out.push(("attribution_checked", 0));
        }
    }
}

/// Process and host resources at one instant (`ResourceSample`) and the CPU
/// time of the event thread.
#[derive(Clone, Copy)]
struct Resources {
    sample: Option<ResourceSample>,
    event_thread_cpu_ns: Option<u64>,
    flow: [u64; 5],
}
use crate::model_lifecycle::resource_pressure::thread_cpu_ns;
impl Resources {
    fn read(log: &RunLog) -> Self {
        Self {
            sample: log.resources(),
            event_thread_cpu_ns: thread_cpu_ns(),
            flow: mm_core::joint::response::flow_metrics(),
        }
    }
    /// The change since `open`. CPU steal and memory pressure are separate
    /// sources: `host_cpu_steal_ticks` over `host_cpu_total_ticks` is the
    /// share of host CPU time the hypervisor withheld; `psi_memory_*` is
    /// time tasks stalled on memory. `resource_sources` says which the host
    /// offered (`ResourceSample::*` bits); a source not offered has no field.
    fn change(&self, open: &Self, out: &mut Vec<(&'static str, i128)>) {
        for (i, name) in ["flow_cache_hits", "flow_operator_builds", "flow_build_errors", "flow_build_ns"].into_iter().enumerate() {
            out.push((name, i128::from(self.flow[i].saturating_sub(open.flow[i]))));
        }
        out.push(("flow_process_max_build_ns", self.flow[4].into()));
        if let (Some(now), Some(then)) = (self.event_thread_cpu_ns, open.event_thread_cpu_ns) {
            out.push(("event_thread_cpu_ns", i128::from(now.saturating_sub(then))));
        }
        let (Some(now), Some(then)) = (self.sample, open.sample) else {
            out.push(("resource_sources", 0));
            return;
        };
        let sources = now.sources & then.sources;
        out.push(("resource_sources", i128::from(sources)));
        out.push(("resource_samples", i128::from(now.samples.saturating_sub(then.samples))));
        let mut delta = |source: u64, name: &'static str, now: u64, then: u64| {
            if sources & source != 0 {
                out.push((name, i128::from(now.saturating_sub(then))));
            }
        };
        delta(ResourceSample::HOST_CPU, "host_cpu_total_ticks", now.cpu_total_ticks, then.cpu_total_ticks);
        delta(ResourceSample::HOST_CPU, "host_cpu_steal_ticks", now.cpu_steal_ticks, then.cpu_steal_ticks);
        delta(ResourceSample::HOST_CPU, "host_cpu_idle_ticks", now.cpu_idle_ticks, then.cpu_idle_ticks);
        delta(ResourceSample::PROCESS_CPU, "process_cpu_ns", now.process_cpu_ns, then.process_cpu_ns);
        delta(ResourceSample::PSI_CPU, "psi_cpu_some_us", now.psi_cpu_some_us, then.psi_cpu_some_us);
        delta(ResourceSample::PSI_MEMORY, "psi_memory_some_us", now.psi_memory_some_us, then.psi_memory_some_us);
        delta(ResourceSample::PSI_MEMORY, "psi_memory_full_us", now.psi_memory_full_us, then.psi_memory_full_us);
        delta(ResourceSample::PSI_IO, "psi_io_some_us", now.psi_io_some_us, then.psi_io_some_us);
        delta(ResourceSample::PSI_IO, "psi_io_full_us", now.psi_io_full_us, then.psi_io_full_us);
        out.push(("solver_live_bytes", i128::from(now.solver_live_bytes)));
        out.push(("solver_peak_live_bytes", i128::from(now.solver_peak_live_bytes)));
        out.push(("solver_memory_refusals", i128::from(now.solver_memory_refusals.saturating_sub(then.solver_memory_refusals))));
        for (side, names) in [
            ["public_ingress_bytes", "public_ingress_peak_bytes", "public_ingress_refusals"],
            ["private_ingress_bytes", "private_ingress_peak_bytes", "private_ingress_refusals"],
        ].into_iter().enumerate() {
            out.push((names[0], i128::from(now.ingress_bytes[side])));
            out.push((names[1], i128::from(now.ingress_peak_bytes[side])));
            out.push((names[2], i128::from(now.ingress_refusals[side].saturating_sub(then.ingress_refusals[side]))));
        }
        if now.has(ResourceSample::RSS) {
            out.push(("rss_bytes", i128::from(now.rss_bytes)));
        }
        if now.has(ResourceSample::MEMORY_AVAILABLE) {
            out.push(("memory_available_bytes", i128::from(now.memory_available_bytes)));
            out.push(("unreclaimable_cache_bytes", i128::from(now.unreclaimable_cache_bytes)));
        }
        if now.has(ResourceSample::RSS) {
            out.push(("unadmitted_growth_peak_bytes", i128::from(now.unadmitted_growth_peak_bytes)));
        }
    }
}

/// Open inventory lots of the ledger's fills, oldest first. All open lots
/// are on the side of the position they make up.
#[derive(Clone, Copy)]
struct Lot {
    /// When its fill was booked; None for lots held when the run began.
    opened_ns: Option<u64>,
    lots: u64,
    /// The opening price (price atoms): its fill's, or the Official Mark
    /// when the run began; None when the run began without a Mark.
    price: Option<i64>,
}

/// A side's confirmed order is gone and its next one is not yet resting.
#[derive(Clone, Copy)]
struct Refill {
    after_fill: bool,
    since_ns: u64,
    valued: bool,
    sent: bool,
}
#[derive(Clone, Copy, Default)]
struct SideTrack {
    /// The active order of the side, and whether it was seen confirmed.
    order: Option<u64>,
    confirmed: bool,
    refill: Option<Refill>,
    resting_since: Option<u64>,
    // Latest newly booked fill of the active generation. A partial fill
    // alone does not create a refill obligation.
    booked_fill: Option<(u64,u64)>,
    /// The socket handoff of the post that made an order of this side (its
    /// order id and the time), and whether a fill of it was seen.
    sent: Option<(u64, u64)>,
    fill_seen: bool,
}

/// The last completed decision that sent nothing, per side.
#[derive(Clone, Copy)]
struct Valuation {
    review_ns: u64,
    causes: [u32; 2],
}

/// The current window and the run so far, for the status snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct OperatingStatus {
    pub sequence: u64,
    pub as_of_ns: u64,
    pub account: serde_json::Value,
    pub quote: Option<serde_json::Value>,
    pub installed_market: serde_json::Value,
    pub depth_evidence: serde_json::Value,
    pub window_depth_unknown_ns: BTreeMap<&'static str, u64>,
    /// Bid, Ask, applied positive decision, elapsed ns. Each authorized
    /// nanosecond belongs to exactly one cell, including pending writes.
    pub peer_delivery: serde_json::Value,
    /// Inventory held, bid, ask, identified dual intent, elapsed ns.
    pub run_dual_by_position: Vec<(bool, &'static str, &'static str, Option<bool>, u64)>,
    pub run_joint_quotes: Vec<(&'static str,&'static str,bool,u64)>,
    pub run_depth_unknown_ns: BTreeMap<&'static str, u64>,
    pub feature_calibration: serde_json::Value,
    pub latest_scan: Option<mm_core::control::select::ScanEvidence>,
    pub window_inventory_release: Option<InventoryRelease>,
    pub run_inventory_release: Option<InventoryRelease>,
    /// Totals of the current window so far, by the field names of the
    /// `operating_window` run log record. A field left out is zero.
    pub window: BTreeMap<&'static str, i128>,
    /// The same totals since this process started.
    pub run: BTreeMap<&'static str, i128>,
    /// Latency segments of the current window so far.
    pub segments: Vec<SegmentQuantiles>,
    /// The request budget now (`OperatingMetrics::requests`).
    pub requests: serde_json::Value,
    /// The running service's identity record (`Event::ServiceIdentity`).
    pub service_identity: Option<mm_core::engine::ServiceIdentity>,
}

/// Levels, wealth and resources read once for the summaries of an instant.
struct Now {
    required_atoms_per_second: Option<f64>,
    levels: Vec<(&'static str, i128)>,
    wealth: Wealth,
    resources: Resources,
}

/// The inputs an applied record valued, and whether they were the state at
/// its application: the engine applies a record evaluated at the applying
/// instant only on the current sequence, execution signature and economic
/// observation (`State::apply_decision`), while a deferred one binds its
/// earlier economic cut.
struct Valued {
    inputs: (String, String),
    current: bool,
}

pub struct OperatingMetrics {
    touch_log: RunLog,
    logged_touch: Option<([i64;2], Option<(u64, Option<u32>)>)>,
    last_print: Option<u64>,
    last_ns: u64,
    depth_since_ns: u64,
    depth_class: usize,
    depth_reason: &'static str,
    held: Held,
    reverse_since: Option<(usize, u64)>,
    window: Totals,
    run: Totals,
    window_open_ns: u64,
    run_open_ns: u64,
    sides: [SideTrack; 2],
    command_in_flight: bool,
    /// The last decision note was an applied record that chose a positive
    /// B, or one that valued the domain and kept the incumbent.
    positive_b: bool,
    valued_decision: bool,
    /// The gates were open at the last `read`.
    gates_open: bool,
    /// What the last applied decision that sent nothing says of each side,
    /// until the orders, the commands, the position or the gates change.
    valuation: Option<Valuation>,
    sequence: u64,
    /// The last booking batch counted (its WAL sequence).
    booked_through: Option<u64>,
    /// Only fills awaiting a venue flag, keyed to the original WAL batch.
    pending_roles: mm_core::ledger::PendingTrades<u64>,
    window_after: Option<u64>,
    /// The position the booked fills make up from the run's start, and its
    /// open lots, oldest first.
    position: i64,
    open_lots: VecDeque<Lot>,
    backlog_since_ns: Option<u64>,
    shed_total: u64,
    /// The execution signature and economic observation last seen while a
    /// decision could be made, the open change episode (since when, and the
    /// inputs it waits to see valued), and what the last record applied in
    /// this turn valued.
    inputs: Option<(String, String)>,
    change: Option<(u64, (String, String))>,
    valued: Option<Valued>,
    /// A record applied in this turn ended the open episode.
    revalued_in_turn: bool,
    /// The state changed since the last end-of-turn observation.
    inputs_pending: bool,
    /// Per request dimension, the largest use of one of its budget windows
    /// seen at an observation of this operating window. The budget drops a
    /// window once it has ended, so the largest is kept here as it is seen.
    request_peaks: BTreeMap<String, u64>,
    request_observed_peaks: BTreeMap<String, u64>,
    /// Sent Posts and Amendments (command id, socket handoff) whose
    /// exchange-proven effect is not read yet (`note_effects`): at most the
    /// commands in flight.
    awaiting_effect: Vec<(u64, u64)>,
    release_window: Option<ReleaseClock>,
    release_run: Option<ReleaseClock>,
    wealth_window: Wealth,
    wealth_run: Wealth,
    resources_window: Resources,
    resources_run: Resources,
}

impl OperatingMetrics {
    pub fn new(state: &State, now_ns: u64, log: &RunLog) -> Self {
        let resources = Resources::read(log);
        let (position, open_lots) = Self::anchor(state);
        let wealth = Self::wealth_of(state, position, &open_lots);
        let depth = state.depth_evidence(now_ns);
        let mut metrics = Self {
            touch_log: log.clone(),
            logged_touch: None,
            last_print: state.last_public_trade.as_ref().map(|p| p.trade_id),
            last_ns: now_ns,
            depth_since_ns: now_ns,
            depth_class: depth.class(),
            depth_reason: depth.reason(),
            held: Held::default(),
            reverse_since: None,
            window: Totals::default(),
            run: Totals::default(),
            window_open_ns: now_ns,
            run_open_ns: now_ns,
            sides: [SideTrack::default(); 2],
            command_in_flight: false,
            positive_b: false,
            valued_decision: false,
            gates_open: false,
            valuation: None,
            sequence: state.sequence,
            // Bookings before this process are not this run's.
            booked_through: state.operating_ledger.last_booking_sequence(),
            pending_roles: Default::default(),
            window_after: None,
            position,
            open_lots,
            backlog_since_ns: None,
            shed_total: 0,
            request_peaks: BTreeMap::new(),
            request_observed_peaks: BTreeMap::new(),
            awaiting_effect: Vec::new(),
            inputs: None,
            change: None,
            valued: None,
            revalued_in_turn: false,
            inputs_pending: false,
            release_window: Some(ReleaseClock::new(now_ns, position)),
            release_run: Some(ReleaseClock::new(now_ns, position)),
            wealth_window: wealth,
            wealth_run: wealth,
            resources_window: resources,
            resources_run: resources,
        };
        metrics.read(state, now_ns, false, None);
        metrics.note_requests(state);
        metrics
    }

    /// Account for intermediate alignment changes inside a bounded drain.
    pub fn note_depth(&mut self, state: &State, now_ns: u64) {
        let dt = now_ns.saturating_sub(self.depth_since_ns);
        let previous = self.depth_class;
        let reason = self.depth_reason;
        if dt > 0 {
            self.each(|t| {
                t.depth_ns[previous] += dt;
                if previous == 0 {
                    *t.depth_reason_ns.entry(reason).or_default() += dt;
                }
            });
        }
        self.depth_since_ns = self.depth_since_ns.max(now_ns);
        let current = state.depth_evidence(self.depth_since_ns);
        self.depth_class = current.class();
        self.depth_reason = current.reason();
    }

    /// Count dequeued wire frames before Core acceptance or deduplication.
    pub fn note_market_cpu(&mut self, start: u64) {
        if let Some(ns) = thread_cpu_ns().and_then(|t| t.checked_sub(start)) {
            self.each(|totals| {
                totals.market_cpu[0] += 1;
                totals.market_cpu[1] = totals.market_cpu[1].saturating_add(ns);
                totals.market_cpu[2] = totals.market_cpu[2].max(ns);
            });
        }
    }

    pub fn note_frame(&mut self, body: &crate::stream::Body) {
        use mm_core::input::PublicStream::*;
        let i = match body {
            crate::stream::Body::Public(frame) => match frame.event.as_ref().map(|e| e.source.stream) {
                Ok(DepthSnapshot) => 0, Ok(DepthDelta) => 1, Ok(AggregateTrade) => 2,
                Ok(BookTicker) => 3, Ok(Mark) => 4, Err(_) => 5,
            },
            crate::stream::Body::Private(_) => 6,
            _ => return,
        };
        self.each(|t| t.frames[i] += 1);
    }

    fn each(&mut self, mut add: impl FnMut(&mut Totals)) {
        add(&mut self.window);
        add(&mut self.run);
    }

    /// Adds the time since the previous observation to the state that held
    /// over it, then reads the state that holds from now. `review_due`: a
    /// due review is waiting for its record (`Session::decision_due_since`).
    /// `ingress`, at the end of a turn: whether the turn's drain of the
    /// ingress queue ended at its time bound instead of at an
    /// empty queue, and the public records shed so far.
    pub fn observe(
        &mut self,
        state: &State,
        now_ns: u64,
        review_due: bool,
        ingress: Option<(bool, u64)>,
        latency: &mut Latency,
    ) {
        // A turn can emit a decision note from before the last private
        // booking in this same state. Never date the observed order book,
        // coverage or fill counters earlier than the facts being read.
        let now_ns = now_ns.max(state.clock_ns).max(self.last_ns);
        self.note_depth(state, now_ns);
        let dt = now_ns - self.last_ns;
        let held = self.held;
        let valid = held.desired_until_ns.saturating_sub(self.last_ns).min(dt);
        self.last_ns = now_ns;
        self.each(|totals| {
            if (held.desired_dual.is_some() || held.economic_dual.is_some()) && valid < dt {
                totals.accrue(&held, valid);
                totals.accrue(&Held { economic_dual: None, desired_dual: None, ..held }, dt - valid);
            } else {
                totals.accrue(&held, dt);
            }
        });
        let changed = state.sequence != self.sequence;
        if changed {
            // Attribute each observed aggregate once to the PREVIOUS
            // exposure. Batched state advances can skip prints. Count
            // breaks explicitly and never infer the missing volume.
            if let Some(print) = &state.last_public_trade
                && self.last_print != Some(print.trade_id) {
                let gap = self.last_print.is_some_and(|id| id.checked_add(1) != Some(print.trade_id));
                self.last_print = Some(print.trade_id);
                let contract = &state.config.contract;
                let total = contract.notional(print.price, print.quantity).ok();
                let ordinary = print.normal_quantity.and_then(|q| {
                    if q == print.quantity { total } else { contract.notional(print.price, q).ok() }
                });
                let resting = if print.side > 0 { ASK } else { BID };
                self.each(|t| {
                    t.print_gaps += u64::from(gap || total.is_none());
                    let Some(total) = total else { return };
                    t.observed_print_atoms = t.observed_print_atoms.saturating_add(total);
                    let Some(ordinary) = ordinary else {
                        t.unclassified_print_atoms = t.unclassified_print_atoms.saturating_add(total);
                        return;
                    };
                    t.ordinary_print_atoms = t.ordinary_print_atoms.saturating_add(ordinary);
                    if !gap && held.authorized && !held.feed_gap && !held.account_gap {
                        t.available_print_atoms = t.available_print_atoms.saturating_add(ordinary);
                        if held.valued && held.quotes[resting] == Quote::Resting {
                            t.resting_print_atoms = t.resting_print_atoms.saturating_add(ordinary);
                        }
                    }
                });
            }
            self.inputs_pending = true;
            self.sequence = state.sequence;
            let before = self.run.economics.fills;
            self.book(state, latency);
            if self.touch_log.enabled() {
                // No interpolation across a missing quote. Record price transitions
                // and booking cuts, including a fill with an unchanged prior touch.
                let ticker = state.economic_bbo_at(now_ns).ok().flatten();
                let prices = ticker.map(|t| [t.bid,t.ask]);
                let source = state.public_sources.get(mm_core::input::PublicStream::BookTicker.source())
                    .filter(|p| p.gap.is_none() && ticker.is_some_and(|t| t.receive_ns == p.last_receive_ns))
                    .and_then(|p| p.last.as_ref()).filter(|o| !o.historical);
                let key = prices.map(|px| (px, source.map(|o| (o.epoch, o.connection))));
                if key != self.logged_touch || self.run.economics.fills != before {
                    self.logged_touch = key;
                    self.touch_log.emit(Event::new(Category::Operating, Reason::ObservedTouch)
                        .state_sequence(state.sequence)
                        .diagnostic(serde_json::json!({
                            "observed_ns": now_ns,
                            "ticker_ns": ticker.map(|t| t.receive_ns),
                            "bid_ask_atoms": prices,
                            "epoch": source.map(|o| o.epoch),
                            "connection": source.and_then(|o| o.connection),
                            "native_sequence": source.and_then(|o| o.native_sequence),
                            "transaction_ms": source.and_then(|o| o.transaction_ms),
                            "event_ms": source.and_then(|o| o.event_ms),
                            "booking_through": self.booked_through,
                            "fills": self.run.economics.fills
                        })));
                }
            }
            if self.position != state.ledger.position || state.operating_ledger.first_unprojected_sequence.is_some() {
                self.release_window = None;
                self.release_run = None;
            }
            self.note_requests(state);
            self.note_effects(state, now_ns, latency);
        }
        if let Some((backlog, shed_total)) = ingress {
            self.note_ingress(backlog, shed_total, now_ns, latency);
        }
        self.read(state, now_ns, review_due, Some(latency));
        if ingress.is_some() {
            // The end of a turn: the state may have changed at an earlier
            // observation of this turn (a decision note's).
            if std::mem::take(&mut self.inputs_pending) || self.inputs.is_none() {
                self.note_inputs(state, now_ns, latency);
            }
            self.end_turn();
        }
    }

    /// What this turn's records valued answers this turn only: also when a
    /// turn ends without its end-of-turn observation.
    pub fn end_turn(&mut self) {
        self.valued = None;
        self.revalued_in_turn = false;
    }

    /// A relevant change at the end of a turn (`Totals::relevant_changes`).
    fn note_inputs(&mut self, state: &State, now_ns: u64, latency: &mut Latency) {
        let valued = self.valued.take();
        let prior = self.inputs.take();
        let mut previous = prior.as_ref();
        // A record applied at the current state in this turn valued every
        // change of the turn before its application, also when its own
        // commands leave nothing decidable at the end of the turn. A change
        // since the last turn end that it did not end as part of an open
        // episode opened and ended at once (latency 0).
        if let Some(Valued { inputs: at_application, current: true }) = &valued
            && let Some(before) = previous
            && before != at_application
        {
            self.each(|totals| totals.relevant_changes += 1);
            if self.revalued_in_turn {
                self.each(|totals| totals.changes_merged += 1);
            } else {
                self.each(|totals| {
                    totals.change_episodes += 1;
                    totals.revaluations += 1;
                });
                latency.record(Stage::ChangeToRevaluation, 0);
            }
            previous = Some(at_application);
        }
        if !self.gates_open || self.command_in_flight {
            if self.change.take().is_some() {
                self.each(|totals| totals.change_episodes_dropped += 1);
            }
            return;
        }
        let (Ok(execution), Ok(economic)) = (state.execution_signature(), state.economic_observation()) else {
            return;
        };
        let inputs = (execution, economic);
        self.inputs = Some(inputs.clone());
        if previous.is_none_or(|previous| previous == &inputs) {
            return;
        }
        self.each(|totals| totals.relevant_changes += 1);
        if valued.is_some_and(|valued| valued.inputs == inputs) {
            // A record applied in this turn valued the changed state: the
            // open episode, or one opened and closed within this turn, ends
            // revalued.
            let since = match self.change.take() {
                Some((since, _)) => since,
                None => {
                    self.each(|totals| totals.change_episodes += 1);
                    now_ns
                }
            };
            latency.record(Stage::ChangeToRevaluation, now_ns.saturating_sub(since));
            self.each(|totals| totals.revaluations += 1);
            return;
        }
        match &mut self.change {
            Some((_, waiting)) => {
                *waiting = inputs;
                self.each(|totals| totals.changes_merged += 1);
            }
            None => {
                self.change = Some((now_ns, inputs));
                self.each(|totals| totals.change_episodes += 1);
            }
        }
    }

    /// Each sent Post or Amendment once it is settled: the send → effect
    /// delay where the exchange proved the effect time
    /// (`mm_core::learning::command_effect_delay_ns`, an interval because
    /// the exchange time is placed on the local clock through the clock
    /// proof's offset bounds; its upper end is capped by this observation,
    /// which comes at or after the evidence), else counted unproven.
    fn note_effects(&mut self, state: &State, now_ns: u64, latency: &mut Latency) {
        if self.awaiting_effect.is_empty() {
            return;
        }
        let mut proven = 0u64;
        let mut unproven = 0u64;
        self.awaiting_effect.retain(|&(command_id, send_ns)| {
            let Some(intent) = state.commands.get(&command_id) else {
                unproven += 1;
                return false;
            };
            let effect = intent.receipt.as_ref()
                .filter(|receipt| receipt.outcome.confirms_command() && receipt.effective_ms.is_some());
            if let Some(receipt) = effect {
                let delay = mm_core::learning::command_effect_delay_ns(state, receipt, send_ns, now_ns);
                if self.touch_log.enabled() {
                    self.touch_log.emit(Event::new(Category::Operating, Reason::CommandTiming)
                        .command(command_id).state_sequence(state.sequence)
                        .diagnostic(serde_json::json!({
                            "stage": "effect", "observed_ns": now_ns, "send_ns": send_ns,
                            "effective_ms": receipt.effective_ms, "placed_ms": receipt.placed_ms,
                            "delay_bounds_ns": delay
                        })));
                }
                match delay {
                    Some([lower, upper]) => {
                        latency.record(Stage::SendToEffectLower, lower);
                        latency.record(Stage::SendToEffectUpper, upper);
                        proven += 1;
                    }
                    None => unproven += 1,
                }
                return false;
            }
            // A confirmed command's effect time can follow its answer (the
            // private order event): it waits while its order is active.
            let order = match &intent.command.action {
                Action::Post { key, .. } | Action::Amend { key, .. } => Some(key.id),
                _ => None,
            };
            let settled = match intent.status {
                CommandStatus::Rejected | CommandStatus::Abandoned => true,
                CommandStatus::Confirmed => order.is_none_or(|id| !state.active_orders().any(|(active, _)| *active == id)),
                _ => false,
            };
            unproven += u64::from(settled);
            !settled
        });
        if self.awaiting_effect.capacity() > state.calibration_index_budget_bytes() as usize / size_of::<(u64, u64)>() {
            let limit = state.calibration_index_budget_bytes() as usize / size_of::<(u64, u64)>();
            unproven += self.awaiting_effect.len().saturating_sub(limit) as u64;
            self.awaiting_effect.truncate(limit);
            self.awaiting_effect.shrink_to_fit();
        }
        if proven + unproven > 0 {
            self.each(|totals| {
                totals.effects_proven += proven;
                totals.effects_unproven += unproven;
            });
        }
    }

    /// Keeps the largest use of a budget window of each request dimension,
    /// and the largest count the venue itself reported for one window
    /// (`Usage::observed`: the `X-MBX-*` response headers and the ws-fapi
    /// answers' `rateLimits`).
    fn note_requests(&mut self, state: &State) {
        for (dimension, windows) in &state.requests.budget.usage {
            let used = windows.values().filter_map(|usage| usage.upper_bound().ok()).max();
            let observed = windows.values().map(|usage| usage.observed).max();
            for (peaks, value) in [(&mut self.request_peaks, used), (&mut self.request_observed_peaks, observed)] {
                let Some(value) = value else { continue };
                match peaks.get_mut(dimension) {
                    Some(peak) => *peak = (*peak).max(value),
                    None => {
                        peaks.insert(dimension.clone(), value);
                    }
                }
            }
        }
    }

    /// The request budget: per venue dimension its capacity and window, the
    /// use of its latest window (observed, attempted and reserved together,
    /// the budget's own upper bound) and the largest use of one window seen
    /// in this operating window, the venue's own reported count of the
    /// latest window and its largest in this operating window (the actual
    /// rateLimits readings; 0 where no response reported one), and the
    /// cooldown.
    fn requests(&self, state: &State) -> serde_json::Value {
        let budget = &state.requests.budget;
        let dimensions: serde_json::Map<String, serde_json::Value> = budget
            .limits
            .iter()
            .map(|(dimension, limit)| {
                let start = budget.latest_server_lower_ms / limit.window_ms * limit.window_ms;
                let latest = budget.usage.get(dimension).and_then(|windows| windows.get_key_value(&start));
                let last = latest.and_then(|(_, usage)| usage.upper_bound().ok());
                let last_observed = latest.map(|(_, usage)| usage.observed);
                (
                    dimension.clone(),
                    serde_json::json!({
                        "capacity": limit.capacity,
                        "window_ms": limit.window_ms,
                        "last_window_used": last,
                        "peak_window_used": self.request_peaks.get(dimension),
                        "last_window_venue_count": last_observed,
                        "peak_window_venue_count": self.request_observed_peaks.get(dimension),
                    }),
                )
            })
            .collect();
        serde_json::json!({
            "ready": budget.ready,
            "blocked_until_ms": budget.blocked_until_ms,
            "throttle_streak": budget.throttle_streak,
            "reservations": budget.reservations.len(),
            "dimensions": dimensions,
        })
    }

    /// A backlog lasts from the first turn whose drain ended at its bound
    /// to the first turn that emptied the queue. The flag holds from this
    /// observation on: the time before it was already added to what held.
    fn note_ingress(&mut self, backlog: bool, shed_total: u64, now_ns: u64, latency: &mut Latency) {
        let shed = shed_total.saturating_sub(self.shed_total);
        self.shed_total = shed_total;
        if shed != 0 {
            self.each(|totals| totals.shed_records += shed);
        }
        match (backlog, self.backlog_since_ns) {
            (true, None) => {
                self.backlog_since_ns = Some(now_ns);
                self.each(|totals| totals.backlog_episodes += 1);
            }
            (false, Some(since)) => {
                self.backlog_since_ns = None;
                latency.record(Stage::BacklogRecovery, now_ns.saturating_sub(since));
            }
            _ => {}
        }
        self.held.backlog = backlog;
    }

    /// The ledger's position as one lot held from before, opened at the
    /// Official Mark.
    fn anchor(state: &State) -> (i64, VecDeque<Lot>) {
        let position = state.ledger.position;
        let opening = Lot {
            opened_ns: None,
            lots: position.unsigned_abs(),
            price: state.official_mark.as_ref().map(|mark| mark.price_atoms),
        };
        (position, (position != 0).then_some(opening).into_iter().collect())
    }

    /// The wealth of now and the mark value of the open lots.
    fn wealth_of(state: &State, position: i64, open_lots: &VecDeque<Lot>) -> Wealth {
        let contract = &state.config.contract;
        let decimals = contract.money_decimals;
        let marked = state.marked_trading_wealth(state.clock_ns);
        let factor = 10i128.pow(u32::from(mm_core::RESIDUAL_DECIMALS.saturating_sub(decimals)));
        let side = i128::from(position.signum());
        // Mark the net position once at venue precision. Subtract the
        // signed FIFO cost basis in the same 10^-18 settlement units.
        let unpaired_18 = marked.as_ref().filter(|value| value.position == position).and_then(|value| {
            open_lots.iter().try_fold(value.marked_position_18, |sum, lot| {
                let lots = i64::try_from(lot.lots).ok()?;
                let entry = contract.notional(lot.price?, lots).ok()?.checked_mul(factor)?;
                sum.checked_sub(side.checked_mul(entry)?)
            })
        });
        Wealth {
            cash_18: (state.ledger.missing_fees() == 0)
                .then(|| state.ledger.exact_trading_cash_ratio(decimals).ok().map(|v| v.0)).flatten(),
            marked_18: marked.and_then(|value| value.trading_wealth_18()),
            opening_sequence: state.operating_opening.as_ref()
                .and_then(|cut| cut.wal_anchor.as_ref()).map(|anchor| anchor.sequence),
            capital_atom_ns: state.operating_ledger.capital_atom_ns,
            unpaired_18,
            inventory_matches: position == state.ledger.position,
            projecting: state.operating_opening.is_some() && state.operating_ledger.closing.is_none()
                && state.operating_ledger.first_unprojected_sequence.is_none(),
            factor,
        }
    }

    /// One fill of the ledger, at its booking: it closes the oldest open
    /// lots of the other side, first in first out, and opens the rest.
    fn fill(&mut self, state: &State, side: i64, quantity: i64, price: i64, booked_ns: u64, latency: &mut Latency) {
        let contract = &state.config.contract;
        let mut left = quantity.unsigned_abs();
        let mut closed = Totals::default();
        while left != 0 && self.position.signum() == -side {
            let Some(lot) = self.open_lots.front_mut() else { break };
            let take = left.min(lot.lots);
            let take_signed = i64::try_from(take).unwrap_or(i64::MAX);
            let priced = lot.price.and_then(|opening| {
                Some((contract.notional(price, take_signed).ok()?, contract.notional(opening, take_signed).ok()?))
            });
            match (lot.opened_ns, priced) {
                (_, None) => closed.unpriced_closed_lots += take,
                (opened_ns, Some((exit, entry))) => {
                    // A long lot is bought at its opening and sold now.
                    let (buy, sell) = if side < 0 { (entry, exit) } else { (exit, entry) };
                    match opened_ns {
                        Some(opened_ns) => {
                            let held_ns = booked_ns.saturating_sub(opened_ns);
                            if let Some(weighted) = booked_ns.checked_sub(opened_ns)
                                .and_then(|dt| entry.checked_mul(i128::from(dt)))
                                .and_then(|x| closed.paired_entry_atom_ns.checked_add(x)) {
                                closed.paired_entry_atom_ns = weighted;
                                closed.paired_entry_atoms = closed.paired_entry_atoms.saturating_add(entry);
                            } else {
                                closed.holding_clock_errors += 1;
                            }
                            closed.closed_lots += take;
                            closed.closed_lot_ns = closed.closed_lot_ns.saturating_add(u128::from(take) * u128::from(held_ns));
                            closed.paired_buy_notional_atoms += buy;
                            closed.paired_sell_notional_atoms += sell;
                            closed.paired_spread_atoms += sell - buy;
                            latency.record(Stage::Holding, held_ns);
                        }
                        None => {
                            closed.inherited_closed_lots += take;
                            closed.inherited_close_atoms += sell - buy;
                        }
                    }
                }
            }
            lot.lots -= take;
            left -= take;
            self.position += side * take_signed;
            if lot.lots == 0 {
                self.open_lots.pop_front();
            }
        }
        if left != 0 {
            self.open_lots.push_back(Lot { opened_ns: Some(booked_ns), lots: left, price: Some(price) });
            self.position += side * i64::try_from(left).unwrap_or(i64::MAX);
        }
        self.each(|totals| {
            totals.opened_lots += left;
            totals.closed_lots += closed.closed_lots;
            totals.closed_lot_ns = totals.closed_lot_ns.saturating_add(closed.closed_lot_ns);
            totals.holding_clock_errors += closed.holding_clock_errors;
            match (totals.paired_entry_atom_ns.checked_add(closed.paired_entry_atom_ns),
                totals.paired_entry_atoms.checked_add(closed.paired_entry_atoms)) {
                (Some(weighted), Some(amount)) => {
                    totals.paired_entry_atom_ns = weighted;
                    totals.paired_entry_atoms = amount;
                }
                _ => totals.holding_clock_errors += 1,
            }
            totals.paired_buy_notional_atoms += closed.paired_buy_notional_atoms;
            totals.paired_sell_notional_atoms += closed.paired_sell_notional_atoms;
            totals.paired_spread_atoms += closed.paired_spread_atoms;
            totals.inherited_closed_lots += closed.inherited_closed_lots;
            totals.inherited_close_atoms += closed.inherited_close_atoms;
            totals.unpriced_closed_lots += closed.unpriced_closed_lots;
        });
    }

    /// Counts the booking batches committed since the last one counted.
    fn book(&mut self, state: &State, latency: &mut Latency) {
        let mut through = self.booked_through;
        let mut added = Economics::default();
        let read = state.operating_ledger.visit_bookings_after(self.booked_through, |sequence, batch| {
            through = Some(sequence);
            let prior = self.position;
            let mut fills = 0usize;
            for trade in &batch.trades {
                let fill = match state.ledger.lookup_trade(trade.trade_id) {
                    Ok(fill) => fill,
                    Err(_) => {
                        self.each(|totals| totals.booking_read_errors += 1);
                        None
                    }
                };
                // Local observation immediately preceding the booking batch.
                // Never infer exchange-time queue priority from this flag.
                let reverse = fill.as_ref().filter(|_| trade.newly_booked && self.held.authorized)
                    .map(|f| if f.side > 0 { ASK } else { BID });
                let resting = reverse.map(|s| self.held.quotes[s] == Quote::Resting);
                if self.touch_log.enabled() {
                    self.touch_log.emit(Event::new(Category::Operating, Reason::FillBooking)
                        .state_sequence(state.sequence)
                        .diagnostic(serde_json::json!({
                            "booking_sequence": sequence, "receive_ns": batch.receive_ns,
                            "trade_id": trade.trade_id, "order_id": trade.order_id,
                            "execution_ms": trade.execution_ms, "maker": trade.maker,
                            "newly_booked": trade.newly_booked,
                            "reverse_resting_before_booking": resting,
                            "gross_cash_18": trade.gross_cash_18.to_string(),
                            "fee_delta_18": trade.fee_delta_18.to_string(),
                            "native_trade_id": fill.as_ref().and_then(|f| f.native_trade_id),
                            "generation": fill.as_ref().and_then(|f| f.managed_order_generation),
                            "side": fill.as_ref().map(|f| f.side),
                            "price_atoms": fill.as_ref().map(|f| f.price),
                            "quantity_atoms": fill.as_ref().map(|f| f.quantity)
                        })));
                }
                added.fees_18 = added.fees_18.saturating_add(trade.fee_delta_18);
                if !trade.newly_booked {
                    added.rebooked_fills += 1;
                    if trade.maker.is_some()
                        && let Some(original) = self.pending_roles.remove(trade.trade_id).unwrap_or_else(|_| {
                            self.each(|totals| totals.booking_read_errors += 1);
                            None
                        })
                    {
                        self.run.economics.classify(trade.maker, trade.notional_atoms, true);
                        if self.window_after.is_none_or(|after| original > after) {
                            self.window.economics.classify(trade.maker, trade.notional_atoms, true);
                        }
                    }
                    continue;
                }
                fills += 1;
                match fill {
                    Some(fill) => {
                        if let Some(id) = trade.order_id {
                            self.sides[usize::from(fill.side > 0)].booked_fill = Some((id,batch.receive_ns));
                        }
                        self.fill(state, fill.side, fill.quantity, fill.price, batch.receive_ns, latency);
                        if let (Some(s), Some(already)) = (reverse, resting) {
                            self.each(|t| {
                                t.fills_reverse_observed += 1;
                                t.fills_with_reverse_resting += u64::from(already);
                            });
                            if self.reverse_since.is_some_and(|(side, _)| self.position == 0
                                || (side == ASK) != (self.position > 0)) {
                                self.reverse_since = None;
                                self.each(|t| t.reverse_closed_before_refill += 1);
                            }
                            if !already && self.position.signum() == fill.side {
                                self.reverse_since.get_or_insert((s, batch.receive_ns));
                            }
                        }
                    }
                    None => {
                        self.release_window = None;
                        self.release_run = None;
                        self.each(|totals| totals.unresolved_fills += 1);
                    }
                }
                added.fills += 1;
                added.gross_cash_18 = added.gross_cash_18.saturating_add(trade.gross_cash_18);
                // A buy pays cash: its gross execution cash is negative.
                if trade.gross_cash_18 < 0 {
                    added.buy_notional_atoms = added.buy_notional_atoms.saturating_add(trade.notional_atoms);
                } else {
                    added.sell_notional_atoms = added.sell_notional_atoms.saturating_add(trade.notional_atoms);
                }
                if trade.maker.is_none()
                    && self.pending_roles.insert(trade.trade_id, sequence, state.calibration_index_budget_bytes()).is_err()
                {
                    self.each(|totals| totals.booking_read_errors += 1);
                }
                self.each(|totals| totals.economics.classify(trade.maker, trade.notional_atoms, false));
            }
            if fills != 0 {
                // Only the net change of an indivisible batch starts or
                // ends a spell. The FIFO attribution above remains per fill.
                let net = i128::from(self.position) - i128::from(prior);
                for slot in [&mut self.release_window, &mut self.release_run] {
                    if let Some(clock) = slot && clock.batch(batch.receive_ns, net, fills).is_err() {
                        *slot = None;
                    }
                }
            }
            for booking in &batch.cash {
                if booking.capital {
                    added.capital_18 = added.capital_18.saturating_add(booking.amount_18);
                } else if mm_core::input::is_funding_cash_identity(&booking.identity) {
                    added.funding_receipts += 1;
                    added.funding_18 = added.funding_18.saturating_add(booking.amount_18);
                } else {
                    added.other_cash_18 = added.other_cash_18.saturating_add(booking.amount_18);
                }
            }
        });
        if read.is_err() {
            self.release_window = None;
            self.release_run = None;
            self.each(|totals| totals.booking_read_errors += 1);
        }
        if through == self.booked_through {
            return;
        }
        self.booked_through = through;
        self.each(|totals| {
            let e = &mut totals.economics;
            e.fills += added.fills;
            e.rebooked_fills += added.rebooked_fills;
            e.buy_notional_atoms = e.buy_notional_atoms.saturating_add(added.buy_notional_atoms);
            e.sell_notional_atoms = e.sell_notional_atoms.saturating_add(added.sell_notional_atoms);
            e.gross_cash_18 = e.gross_cash_18.saturating_add(added.gross_cash_18);
            e.fees_18 = e.fees_18.saturating_add(added.fees_18);
            e.funding_receipts += added.funding_receipts;
            e.funding_18 = e.funding_18.saturating_add(added.funding_18);
            e.other_cash_18 = e.other_cash_18.saturating_add(added.other_cash_18);
            e.capital_18 = e.capital_18.saturating_add(added.capital_18);
        });
    }

    /// Reads what holds from `now_ns`: each side's quote, the causes of an
    /// empty side and the refill of a side whose order is gone.
    fn read(&mut self, state: &State, now_ns: u64, review_due: bool, mut latency: Option<&mut Latency>) {
        let mandate = &state.config.mandate;
        let authorized = mandate.operating.is_some()
            && state.operating_opening.is_some() && state.operating_ledger.closing.is_none();
        let private_usable = state.position_confirmed
            && state
                .system_health
                .as_ref()
                .is_some_and(|health| health.private.is_usable(now_ns) && health.account.is_usable(now_ns));
        // The ordinary order of each side: confirmed and idle ranks first.
        let mut seen: [(Quote, Option<u64>); 2] = [(Quote::Empty, None); 2];
        let mut filled = [false; 2];
        let mut reduce_order = false;
        for (id, managed) in state.active_orders() {
            if managed.reduce_only {
                reduce_order = true;
                continue;
            }
            let quote = match managed.order.pending {
                Pending::None if private_usable => Quote::Resting,
                Pending::None => Quote::Unverified,
                Pending::Place | Pending::UnknownPlace => Quote::Placing,
                Pending::Cancel
                | Pending::UnknownCancel
                | Pending::Amend { .. }
                | Pending::UnknownAmend { .. } => Quote::Changing,
            };
            let side = usize::from(managed.order.side > 0);
            if quote as usize >= seen[side].0 as usize {
                seen[side] = (quote, Some(*id));
                filled[side] = managed.order.filled > 0;
            }
        }
        if let Some((s, since)) = self.reverse_since {
            if !authorized || state.ledger.position == 0 || (state.ledger.position > 0) != (s == ASK) {
                self.reverse_since = None;
                if authorized { self.each(|t| t.reverse_closed_before_refill += 1); }
            } else if seen[s].0 == Quote::Resting {
                self.reverse_since = None;
                self.each(|t| {
                    t.reverse_refill_count += 1;
                    t.reverse_refill_ns = t.reverse_refill_ns.saturating_add(now_ns.saturating_sub(since));
                });
            }
        }
        let position_abs = state.ledger.position.unsigned_abs();
        let transition = self.held.authorized != authorized
            || self.held.position_abs != position_abs
            || self.held.long != (state.ledger.position > 0)
            || [ASK, BID].iter().any(|&i| (self.held.quotes[i], self.sides[i].order) != seen[i]);
        let mut pending_side = [false; 2];
        let mut command_in_flight = false;
        let mut unknown_command = false;
        for (_, intent) in state.pending_commands() {
            command_in_flight = true;
            match &intent.command.action {
                Action::Post { side, .. } => pending_side[usize::from(*side > 0)] = true,
                Action::Cancel { key } | Action::Amend { key, .. } => {
                    if let Some(order) = state.orders.get(&key.id) {
                        pending_side[usize::from(order.order.side > 0)] = true;
                    }
                }
                Action::Reduce { .. } => pending_side = [true; 2],
            }
            unknown_command |= intent.status == CommandStatus::Unknown;
        }
        // A change of the orders, the commands or the position ends what the
        // last decision said: it bound the ones it was applied to.
        if command_in_flight != self.command_in_flight
            || position_abs != self.held.position_abs
            || [ASK, BID].iter().any(|&side| self.sides[side].order != seen[side].1
                || (self.held.quotes[side] == Quote::Empty) != (seen[side].0 == Quote::Empty))
        {
            self.valuation = None;
        }
        self.command_in_flight = command_in_flight;

        for side in [ASK, BID] {
            let (quote, order) = seen[side];
            let track = &mut self.sides[side];
            // The life of an order whose post this run sent: first fill,
            // full fill, or its end without one.
            if track.order != order || quote != Quote::Resting {
                if let Some(start) = track.resting_since.take()
                    && let Some(latency) = latency.as_deref_mut()
                {
                    latency.record(Stage::RestingSpell, now_ns.saturating_sub(start));
                }
            }
            if quote == Quote::Resting {
                track.resting_since.get_or_insert(now_ns);
            }
            let ended = track.order.filter(|_| track.order != order);
            let ended_filled = ended
                .and_then(|id| state.orders.get(&id))
                .is_some_and(|managed| managed.order.filled == managed.order.total);
            if let Some((sent_order, send_ns)) = track.sent
                && let Some(latency) = latency.as_deref_mut()
            {
                let since_send = now_ns.saturating_sub(send_ns);
                let fill = (order == Some(sent_order) && filled[side])
                    || (ended == Some(sent_order) && ended_filled);
                if fill && !std::mem::replace(&mut track.fill_seen, true) {
                    latency.record(Stage::SendToFirstFill, since_send);
                }
                if ended == Some(sent_order) {
                    if ended_filled {
                        latency.record(Stage::SendToFilled, since_send);
                    } else if track.confirmed {
                        latency.record(Stage::SendToCancelled, since_send);
                    }
                    track.sent = None;
                }
            }
            // A confirmed order that is no longer the side's active order
            // ended: filled, cancelled or expired.
            if track.confirmed && track.order != order {
                let filled = ended_filled;
                if track.refill.is_none() {
                    let since_ns = track.booked_fill.filter(|&(id,t)| filled && Some(id) == ended && t <= now_ns)
                        .map_or(now_ns, |(_,t)| t);
                    track.refill = Some(Refill { after_fill: filled, since_ns, valued: false, sent: false });
                }
                let totals = [&mut self.window.sides[side], &mut self.run.sides[side]];
                for totals in totals {
                    if filled {
                        totals.refills_after_fill += 1;
                    } else {
                        totals.refills_after_cancel += 1;
                    }
                }
                track.confirmed = false;
            }
            track.order = order;
            if matches!(quote, Quote::Resting | Quote::Unverified | Quote::Changing) {
                track.confirmed = true;
            }
            if quote == Quote::Resting && let Some(refill) = track.refill.take() {
                let dt = now_ns.saturating_sub(refill.since_ns);
                if let Some(latency) = latency.as_deref_mut() {
                    latency.record(Stage::RefillToResting, dt);
                    if refill.after_fill { latency.record(Stage::FillToResting, dt); }
                }
                if refill.after_fill {
                    for totals in [&mut self.run.sides[side], &mut self.window.sides[side]] {
                        totals.filled_refill_completed += 1;
                        totals.filled_refill_ns = totals.filled_refill_ns.saturating_add(dt);
                    }
                }
            }
        }

        // Causes that close the gates before any decision, as the engine
        // orders its own work (`Engine::next_work`).
        let mut gates = 0u32;
        if state.operating_opening.is_none() {
            gates |= bit(Gap::PeriodNotOpen);
        }
        if state.book.invalid.is_some()
            || state.system_health.as_ref().is_none_or(|health| !health.book.is_usable(now_ns))
        {
            gates |= bit(Gap::FeedGap);
        }
        if !private_usable
            || state.recovery.is_none()
            || !state.authority_faults.is_empty()
            || state.health.as_ref().is_none_or(|health| health.expired(now_ns))
        {
            gates |= bit(Gap::AccountGap);
        }
        if !state.halted.is_empty() {
            gates |= bit(Gap::Halted);
        }
        // The cooldown end is venue time and the service clock is local Unix
        // time (`daemon::absolute_clock_base`): the boundary is placed
        // within the clock offset.
        if state.requests.budget.blocked_until_ms > now_ns / 1_000_000 {
            gates |= bit(Gap::RequestCooldown);
        }
        if state.safety.renewal_needed_at(now_ns / 1_000_000) {
            gates |= bit(Gap::Deadman);
        }
        if state.model_fault.is_some()
            || state.model_unavailable.is_some()
            || state.model.is_none()
        {
            gates |= bit(Gap::ModelUnavailable);
        }
        match &state.control {
            None => gates |= bit(Gap::ControlMissing),
            Some(control) if !control.covers(now_ns) => {
                gates |= bit(Gap::ControlExpired);
            }
            Some(_) => {}
        }
        let feed_gap = gates & bit(Gap::FeedGap) != 0;
        let account_gap = gates & bit(Gap::AccountGap) != 0;
        let (feed_began, account_began) = (feed_gap && !self.held.feed_gap, account_gap && !self.held.account_gap);
        if feed_began || account_began {
            self.each(|totals| {
                totals.feed_gap_episodes += u64::from(feed_began);
                totals.account_gap_episodes += u64::from(account_began);
            });
        }
        let open = gates == 0;
        self.gates_open = open;
        if !open || self.valuation.is_some_and(|valuation| now_ns > valuation.review_ns) {
            self.valuation = None;
        }
        let mut causes = pending_side.map(|pending| {
            if pending { gates | bit(Gap::CommandInFlight) } else { gates }
        });
        if let Some(sides) = mandate.quote_sides {
            if !sides.ask {
                causes[ASK] |= bit(Gap::SideNotAuthorized);
            }
            if !sides.bid {
                causes[BID] |= bit(Gap::SideNotAuthorized);
            }
        } else {
            causes = causes.map(|mask| mask | bit(Gap::SideNotAuthorized));
        }
        if open {
            for side in [ASK, BID] {
                causes[side] |= match self.valuation {
                    Some(valuation) => valuation.causes[side],
                    None if review_due => bit(Gap::DecisionPending),
                    None => bit(Gap::NoReviewDue),
                };
            }
        }
        // Preserve actual observed transitions, including moves to Empty.
        // The timeline is keyed by local observation time, not trade time.
        if self.touch_log.enabled() && transition {
            let side = |i: usize| {
                let (quote, id) = seen[i];
                let label = match quote {
                    Quote::Empty => "empty", Quote::Placing => "placing",
                    Quote::Changing => "changing", Quote::Unverified => "unverified",
                    Quote::Resting => "resting",
                };
                let order = id.and_then(|id| state.orders.get(&id));
                serde_json::json!({
                    "status": label, "order_id": id, "generation": order.map(|o| o.generation),
                    "price_atoms": order.map(|o| o.price),
                    "remaining_atoms": order.map(|o| o.order.total - o.order.filled),
                    "refill_since_ns": self.sides[i].refill.map(|r| r.since_ns),
                    "after_fill": self.sides[i].refill.map(|r| r.after_fill)
                })
            };
            self.touch_log.emit(Event::new(Category::Operating, Reason::QuoteState)
                .state_sequence(state.sequence)
                .diagnostic(serde_json::json!({
                    "observed_ns": now_ns, "authorized": authorized,
                    "position_atoms": state.ledger.position,
                    "bid": side(BID), "ask": side(ASK)
                })));
        }
        let last = state.last_decision.as_ref();
        let live = last.filter(|r| r.review_ns > now_ns
            && state.protective_cancel_ttl_ns.is_none() && state.halted.is_empty());
        self.held = Held {
            // A Keep seed alone is not a completed valuation. Record
            // pre-admission intent only after a real comparison.
            economic_dual: live
                .and_then(|r| r.decision.live_scan.as_ref())
                .filter(|scan| scan.evidence.economic_valued > 0)
                .and_then(|scan| scan.evidence.economic_quotes)
                .map(|quotes| quotes.iter().all(Option::is_some)),
            desired_until_ns: last.map_or(0, |r| r.review_ns),
            desired_dual: live
                .filter(|r| matches!(r.decision.choice, Choice::Baseline | Choice::Candidate(_)))
                .and_then(|r| r.decision.desired_state.as_ref()).map(|target| target.dual()),
            authorized,
            quotes: [seen[ASK].0, seen[BID].0],
            causes,
            position_abs,
            long: state.ledger.position > 0,
            backlog: self.held.backlog,
            feed_gap,
            account_gap,
            halted_with_position: !state.halted.is_empty() && position_abs != 0,
            reduce_order,
            unknown_command,
            // Closed gates end both: no decision stands while they hold.
            positive_b: open && self.positive_b,
            valued: open && self.valued_decision,
        };
    }

    /// A decision note of this turn, after an `observe` of the state it was
    /// applied to: the decision latency of a record, the search coverage,
    /// the refill's valuation and what an empty side is attributed to until
    /// the orders, the commands or the gates change.
    pub fn note_decision(&mut self, note: &DecisionNote, latency: &mut Latency) {
        self.each(|totals| {
            totals.proposals_ready += u64::from(note.cut_to_proposal_ns.is_some());
            if note.applied_at_ns.is_some() && !note.superseded && let Some(record) = &note.record {
                totals.decisions_applied += 1;
                totals.committed_commands += record.plan.commands.len() as u64;
            }
        });
        if note.elapsed_ns > 0 {
            latency.record(Stage::DecisionCompute, note.elapsed_ns);
        }
        if let Some(elapsed_ns) = note.cut_to_proposal_ns {
            latency.record(Stage::DecisionCutToProposal, elapsed_ns);
        }
        // A positive B stands until the next note says otherwise; a
        // superseded search leaves the applied one in force.
        if !note.superseded {
            let status = note.record.as_ref().and_then(|record| {
                record.decision.live_status.map(|status| (status, &record.decision.choice))
            });
            self.positive_b = status.is_some_and(|(status, _)| status.positive_economic_advantage);
            self.valued_decision = status.is_some_and(|(status, choice)| {
                status.positive_economic_advantage || matches!(choice, Choice::Baseline)
            });
            self.held.positive_b = self.gates_open && self.positive_b;
            self.held.valued = self.gates_open && self.valued_decision;
        }
        if note.blocked {
            self.each(|totals| totals.decisions_blocked += 1);
            return;
        }
        if note.superseded {
            // The current cut is still to be valued.
            self.each(|totals| totals.decisions_superseded += 1);
            return;
        }
        let Some(record) = &note.record else {
            self.each(|totals| totals.decisions_refused += 1);
            self.valuation = Some(Valuation { review_ns: u64::MAX, causes: [bit(Gap::DecisionUnknown); 2] });
            return;
        };
        if !matches!(record.decision.choice, Choice::Unknown(_) | Choice::PendingEntry) {
            if let Some(ns) = note.cut_to_diff_ns {
                latency.record(Stage::DecisionCutToDiff, ns);
                self.each(|totals| totals.cut_to_diff_samples += 1);
            } else {
                self.each(|totals| totals.cut_to_diff_missing += 1);
            }
        }
        // The inputs this record valued. Evaluated at its application, with
        // an economic observation, it valued the state then: the open
        // episode, whose changes all came before, ends revalued. A deferred
        // record ends only an episode waiting for exactly its cut.
        let valued = Valued {
            inputs: (
                record.execution_signature.clone(),
                record.economic_observation.clone(),
            ),
            current: record.decision.now_ns == note.now_ns,
        };
        if let Some((since, waiting)) = &self.change
            && (valued.current || *waiting == valued.inputs)
        {
            latency.record(Stage::ChangeToRevaluation, note.now_ns.saturating_sub(*since));
            self.change = None;
            self.revalued_in_turn = true;
            self.each(|totals| totals.revaluations += 1);
        }
        self.valued = Some(valued);
        latency.record(Stage::DecisionDueToProposal, note.now_ns.saturating_sub(note.due_ns));
        match (note.ingress_receive_ns, note.applied_at_ns) {
            (None, _) => self.each(|totals| totals.decisions_without_ingress += 1),
            (Some(_), None) => self.each(|totals| totals.decisions_missing_apply_clock += 1),
            (Some(received), Some(applied)) => match applied.checked_sub(received) {
                Some(elapsed) => { latency.record(Stage::IngressToAppliedDecision, elapsed); }
                None => self.each(|totals| totals.decisions_inverted_ingress_clock += 1),
            },
        }
        // The engine applied this record: it binds the orders as they are,
        // so it is the valuation after any order that ended before it.
        for track in &mut self.sides {
            if let Some(refill) = &mut track.refill
                && record.decision.live_status.is_some()
                && !matches!(record.decision.choice, Choice::PendingEntry)
                && !refill.valued
            {
                refill.valued = true;
                latency.record(Stage::RefillToValuation, note.now_ns.saturating_sub(refill.since_ns));
            }
        }
        let decision = &record.decision;
        let empty_scan = Default::default();
        let scan = decision.live_scan.as_ref().unwrap_or(&empty_scan);
        let omitted = decision.omitted_count() as u64;
        let sends = matches!(decision.choice, Choice::Candidate(_)) && !record.plan.commands.is_empty();
        // A joint omission can name both sides. Classify it once before
        // accumulating window and run counters; stop codes have no side.
        let need_sides = decision.live_scan.is_some()
            && matches!(decision.choice, Choice::Baseline | Choice::PendingEntry);
        let mut positive_stop = false;
        let mut missing_model = [0u32; 2];
        let mut refused = [0u32; 2];
        for omission in &decision.omissions {
            let (masks, cause) = match omission.code {
                OmissionCode::PositiveBoundReached => {
                    positive_stop = true;
                    if !need_sides { break; }
                    continue;
                }
                OmissionCode::UnvaluedModel => (&mut missing_model, Gap::ConditionMissing),
                OmissionCode::NumericalUnresolved => (&mut refused, Gap::NumericallyUnresolved),
                OmissionCode::CandidateRejected => (&mut refused, Gap::CandidateRefused),
            };
            if need_sides {
                for side in [ASK, BID] {
                    if omission.is_post_side(if side == BID { 1 } else { -1 }) {
                        masks[side] |= bit(cause);
                    }
                }
            }
        }
        let fifo_atoms = scan.evidence.fifo_atoms.iter().copied().fold(0u64, u64::saturating_add);
        let fifo_classes = scan.evidence.fifo_classes.iter().copied().fold(0u64, u64::saturating_add);
        self.each(|totals| {
            totals.decisions += 1;
            if decision.live_scan.is_some() {
                let e = scan.evidence;
                if let Some(clocks) = e.clocks_ns
                    && let Some(previous) = totals.previous_clocks.replace(clocks) {
                    for i in 0..3 { totals.clock_changes[i] += u64::from(previous[i] != clocks[i]); }
                }
                for (total, value) in totals.economic_counts.iter_mut().zip([
                    e.positive_cash, scan.positive_gain,
                    fifo_atoms, fifo_classes,
                ]) { *total = total.saturating_add(value); }
                if scan.positive_gain > 0 {
                    totals.positive_cuts.observe([
                        &record.execution_signature, &record.economic_observation,
                        &decision.model_sha256, &decision.basis_sha256,
                    ], decision.now_ns, e.clocks_ns.and_then(|[l,h,r]| {
                        let span = if e.renewal_paths > 0 { r.checked_mul(2)? } else { r };
                        Some([l,h,span])
                    }));
                }
                totals.pair_funding_refused = totals.pair_funding_refused.saturating_add(e.pair_funding_refused);
                totals.latest_scan = Some(e);
                totals.scan_weighted += u64::from(e.weighted_paths > 0);
                totals.renewal_paths=totals.renewal_paths.saturating_add(e.renewal_paths);
                totals.renewal_query_ns=totals.renewal_query_ns.saturating_add(e.renewal_query_ns);
                totals.interval_views=totals.interval_views.saturating_add(e.interval_views);
                totals.duplicate_origins=totals.duplicate_origins.saturating_add(e.duplicate_origins);
                totals.interval_query_ns=totals.interval_query_ns.saturating_add(e.interval_query_ns);
                let [h, r, l, spread, working] = e.match_excluded;
                let [post, cancel, amend] = e.operation_missing;
                let [pt, ct, at] = e.timing_missing.map(u64::from);
                let [po, co, ao] = e.outcome_missing.map(u64::from);
                let sum = |[a, b]: [u64; 2]| a.saturating_add(b);
                if let Some(count) = totals.depth_scans.get_mut(usize::from(e.depth_class)) {
                    *count = count.saturating_add(1);
                }
                totals.scan_terminal_fee_missing = totals.scan_terminal_fee_missing.saturating_add(e.terminal_fee_missing);
                totals.scan_reverse_queue_missing = totals.scan_reverse_queue_missing.saturating_add(e.reverse_queue_missing);
                totals.scan_quote_fee_missing = totals.scan_quote_fee_missing.saturating_add(sum(e.fee_omitted));
                let values: [u64; 32] = [
                    matches!(e.depth_class, 2..=4).into(), e.exit_uncovered, e.matched, e.effective_milli,
                    (e.matched > 0).into(), h, r, l, spread, working, post, cancel, amend, pt, ct, at, po, co, ao,
                    e.depth_omitted[0], e.depth_omitted[1], e.joint_prices[0], e.joint_prices[1],
                    e.pair_blocked[0], e.pair_blocked[1], sum(e.single_illegal), sum(e.single_unknown),
                    sum(e.single_nonpositive), sum(e.single_numerical),
                    e.economics.is_some().into(), e.fills_ppm.is_some().into(), e.weighted_paths,
                ];
                for (total, value) in totals.scans.iter_mut().zip(values) {
                    *total = total.saturating_add(value);
                }
                totals.peak_weight_ppm = totals.peak_weight_ppm.max(e.max_weight_ppm);
            }
            match decision.choice {
                Choice::Candidate(_) => totals.decisions_candidate += 1,
                Choice::Baseline => totals.decisions_baseline += 1,
                Choice::PendingEntry => totals.decisions_pending_entry += 1,
                Choice::Unknown(ref reason) => {
                    totals.decisions_unknown += 1;
                    let cause = match reason.as_str() {
                        "Unknown: no latency observations" | "Unknown: no command times"
                        | "Unknown: latency support" | "Unknown: operation has no response clock" =>
                            &mut totals.unknown_command_clock,
                        "Unknown: command rejection share" | "Unknown: amendment termination share" =>
                            &mut totals.unknown_command_outcome,
                        "Unknown: depth behind ticker time" =>
                            &mut totals.unknown_ticker_ahead,
                        "Unknown: execution crosses funding settlement" => &mut totals.unknown_settlement,
                        "Unknown: placement exceeds exchange clock proof" | "Unknown: reference review exceeds exchange clock proof" => &mut totals.unknown_clock_proof,
                        "Unknown: path sample immature" => &mut totals.unknown_immature,
                        "Unknown: existing FIFO lacks aligned level" => &mut totals.unknown_fifo_level,
                        "Unknown: insufficient starting liquidation depth" => &mut totals.unknown_starting_depth,
                        "Unknown: path fee construction" => &mut totals.unknown_fee_construction,
                        "Unknown: unresolved delivery or position" => &mut totals.unknown_delivery,
                        "Unknown: path horizon mismatch" => &mut totals.unknown_horizon,
                        "Unknown: path spread mismatch" => &mut totals.unknown_spread,
                        "Unknown: surface lacks active depth cut" => &mut totals.unknown_surface_cut,
                        "Unknown: native touch predates private transition" => &mut totals.unknown_pre_transition_touch,
                        r if r.starts_with("Unknown: path ") => &mut totals.unknown_path,
                        r if r.starts_with("Unknown: depth ") || r.starts_with("Unknown: surface ") =>
                            &mut totals.unknown_depth_other,
                        CONDITIONAL_DEADLINE => &mut totals.unknown_conditional_deadline,
                        QUEUE_BUDGET => &mut totals.unknown_queue_budget,
                        r if r.starts_with(SOLVER_BUDGET) => &mut totals.unknown_solver_budget,
                        "Unknown: entry queue coverage" => &mut totals.unknown_entry_queue,
                        r if r.starts_with("Unknown: deferred decision superseded:") || r == "Unknown: decision cut expired before application" => &mut totals.unknown_stale_cut,
                        _ => &mut totals.unknown_other,
                    };
                    *cause += 1;
                }
            }
            totals.decisions_uncovered += u64::from(scan.prices_uncovered > 0);
            totals.decision_peak_reserved_bytes = totals.decision_peak_reserved_bytes.max(scan.peak_reserved_bytes);
            totals.local_reads += u64::from(scan.local_rows > 0);
            totals.local_rows = totals.local_rows.saturating_add(scan.local_rows as u64);
            match decision.live_status {
                Some(status) => {
                    totals.decisions_positive_b += u64::from(status.positive_economic_advantage);
                    // `ranking_unproven` already holds with any omission.
                    totals.decisions_positive_b_proven +=
                        u64::from(status.positive_economic_advantage && !status.ranking_unproven);
                    totals.decisions_ranking_unproven += u64::from(status.ranking_unproven);
                    totals.decisions_search_incomplete += u64::from(status.search_incomplete);
                    totals.decisions_model_unidentified += u64::from(status.model_unidentified);
                    totals.decisions_numerically_unresolved += u64::from(status.numerical_unresolved);
                    totals.decisions_no_positive_edge += u64::from(status.no_positive_edge);
                }
                None => totals.decisions_without_live_status += 1,
            }
            totals.scan_prices_valued += u64::from(scan.prices_valued);
            totals.scan_prices_uncovered += u64::from(scan.prices_uncovered);
            totals.scan_quantities_valued = totals.scan_quantities_valued.saturating_add(scan.quantities_valued);
            totals.scan_no_service = totals.scan_no_service.saturating_add(scan.no_service);
            totals.scan_pair_quantities_domain = totals.scan_pair_quantities_domain.saturating_add(scan.pair_quantities_domain);
            totals.scan_pair_quantities_valued = totals.scan_pair_quantities_valued.saturating_add(scan.pair_quantities_valued);
            totals.scan_pair_nonpositive_leg = totals.scan_pair_nonpositive_leg.saturating_add(scan.pair_nonpositive_leg);
            totals.scan_pair_positive_mixed = totals.scan_pair_positive_mixed.saturating_add(scan.pair_positive_mixed);
            totals.scan_pair_crossed = totals.scan_pair_crossed.saturating_add(scan.pair_crossed);
            totals.scan_terminal_unavailable = totals.scan_terminal_unavailable.saturating_add(scan.terminal_unavailable);
            totals.scan_score_unavailable = totals.scan_score_unavailable.saturating_add(scan.score_unavailable);
            totals.scan_legal_refused = totals.scan_legal_refused.saturating_add(scan.legal_refused);
            let source = &scan.evidence.all_priced;
            let target = &mut totals.all_priced;
            target.rows = target.rows.saturating_add(source.rows);
            target.pairs = target.pairs.saturating_add(source.pairs);
            target.incomplete_service = target.incomplete_service.saturating_add(source.incomplete_service);
            target.positive_hold = target.positive_hold.saturating_add(source.positive_hold);
            target.positive_marked = target.positive_marked.saturating_add(source.positive_marked);
            target.positive_final = target.positive_final.saturating_add(source.positive_final);
            target.lost_to_terminal = target.lost_to_terminal.saturating_add(source.lost_to_terminal);
            target.lost_to_dispatch = target.lost_to_dispatch.saturating_add(source.lost_to_dispatch);
            for i in 0..target.sums_pico.len() {
                target.sums_pico[i] = target.sums_pico[i].saturating_add(source.sums_pico[i]);
                target.missing[i] = target.missing[i].saturating_add(source.missing[i]);
            }
            totals.scan_positive_gain = totals.scan_positive_gain.saturating_add(scan.positive_gain);
            totals.scan_mandate_refused = totals.scan_mandate_refused.saturating_add(scan.mandate_refused);
            totals.scan_unsafe_pair = totals.scan_unsafe_pair.saturating_add(scan.unsafe_pair);
            totals.scan_nonpositive_gain = totals.scan_nonpositive_gain.saturating_add(scan.nonpositive_gain);
            totals.scan_numerical_gain = totals.scan_numerical_gain.saturating_add(scan.numerical_gain);
            totals.scan_plans_domain = totals.scan_plans_domain.saturating_add(scan.plans_domain);
            totals.scan_plans_visited = totals.scan_plans_visited.saturating_add(scan.plans_visited);
            totals.scan_plans_refused = totals.scan_plans_refused.saturating_add(scan.plans_refused);
            totals.scan_plans_quota_refused = totals.scan_plans_quota_refused.saturating_add(scan.plans_quota_refused);
            totals.scan_positive_ended += u64::from(positive_stop);
            totals.scan_elapsed_ns = totals.scan_elapsed_ns.saturating_add(scan.elapsed_ns);
            totals.omissions = totals.omissions.saturating_add(omitted);
            for side in [ASK, BID] {
                let post = &scan.posts[side];
                let counts = [post.prices, post.valued, post.no_legal_quantity, post.uncovered];
                for (total, count) in totals.sides[side].posts.iter_mut().zip(counts) {
                    *total += u64::from(count);
                }
            }
        });
        if sends {
            // Its command changes the orders: the next decision reads them.
            self.valuation = None;
            return;
        }
        let mut causes = [0u32; 2];
        for side in [ASK, BID] {
            causes[side] = match (&decision.choice, &decision.live_scan) {
                (Choice::Unknown(reason), _) => bit(unknown_gap(reason)),
                (Choice::Baseline, None) => bit(Gap::DecisionUnknown),
                (Choice::PendingEntry, None) => bit(Gap::PendingEntry),
                (Choice::Candidate(_), _) => bit(Gap::CandidateRefused),
                (Choice::Baseline | Choice::PendingEntry, Some(scan)) => {
                    let post = &scan.posts[side];
                    let mut mask = scan_gap_mask(scan, side, matches!(decision.choice, Choice::PendingEntry));
                    let model = missing_model[side];
                    mask |= refused[side];
                    if post.no_legal_quantity > 0 && post.valued == 0 {
                        mask |= bit(Gap::NoLegalQuantity);
                    }
                    // A valued post of this side whose sign the error
                    // leaves open (§6 数值未分辨).
                    let unresolved = if decision.live_status
                        .is_some_and(|status| status.numerical_unresolved_posts[side])
                    {
                        bit(Gap::NumericallyUnresolved)
                    } else {
                        0
                    };
                    if mask != 0 {
                        mask | model | unresolved
                    } else if post.valued > 0 {
                        // The side had valued candidates and none with a
                        // positive B: unresolved first when one of them had
                        // an open sign. The decision's unidentified models
                        // are not said of either side.
                        unresolved | bit(Gap::EvaluatedNoAction) | model
                    } else if (model | unresolved) != 0 {
                        model | unresolved
                    } else {
                        // Omissions beyond the retained ones name no side.
                        bit(Gap::NoCandidate)
                    }
                }
            };
        }
        self.valuation = Some(Valuation { review_ns: record.review_ns, causes });
    }

    /// The local times of an order write that just finished.
    pub fn note_send(&mut self, trace: &SendTrace, state: &State, latency: &mut Latency) {
        let intent = state.commands.get(&trace.command_id);
        if self.touch_log.enabled() {
            let receipt = intent.and_then(|i| i.receipt.as_ref());
            self.touch_log.emit(Event::new(Category::Operating, Reason::CommandTiming)
                .command(trace.command_id).state_sequence(state.sequence)
                .diagnostic(serde_json::json!({
                    "stage": "dispatch", "decision_ingress_ns": trace.decision_ingress_ns,
                    "checked_ns": intent.and_then(|i| i.decision_certificate.as_ref()).map(|c| c.checked_ns),
                    "created_ns": intent.map(|i| i.created_ns), "attempt_ns": trace.attempt_ns,
                    "origin":intent.map(|i|i.origin),
                    "protection_reason":intent.and_then(|i|i.protection_reason.as_deref()),
                    "decision_sequence":intent.and_then(|i|i.decision_sequence),
                    "durable_observed_ns":trace.durable_wait_ns.and_then(|dt|trace.attempt_ns.checked_add(dt)),
                    "permit_sample_ns": trace.permit_sample_ns,
                    "durable_wait_ns": trace.durable_wait_ns, "send_ns": trace.send_ns,
                    "response_ns": trace.response_ns, "ws": trace.ws,
                    "placed_ms": receipt.and_then(|r| r.placed_ms),
                    "effective_ms": receipt.and_then(|r| r.effective_ms),
                    "confirmed": receipt.map(|r| r.outcome.confirms_command())
                })));
        }
        let operation = match intent.map(|i| &i.command.action) {
            Some(Action::Post { .. }) => 0,
            Some(Action::Cancel { .. }) => 1,
            Some(Action::Amend { .. }) => 2,
            Some(Action::Reduce { .. }) => 3,
            None => 4,
        };
        // A completed write trace can lack a socket handoff. A response
        // can be a refusal. Only private evidence establishes effect.
        self.each(|totals| {
            totals.attempts_finished[operation] += 1;
            totals.handoffs[operation] += u64::from(trace.send_ns.is_some());
            totals.responses[operation] += u64::from(trace.response_ns.is_some());
        });
        if let Some(intent) = intent {
            latency.record(Stage::DecisionToAttempt, trace.attempt_ns.saturating_sub(intent.created_ns));
        }
        if let Some(wait) = trace.durable_wait_ns {
            latency.record(Stage::AttemptToDurable, wait);
        }
        let Some(send_ns) = trace.send_ns else {
            self.each(|totals| totals.writes_not_sent += 1);
            return;
        };
        latency.record(Stage::AttemptToSend, send_ns.saturating_sub(trace.attempt_ns));
        if let Some(certificate) = intent.and_then(|intent| intent.decision_certificate.as_ref()) {
            if let Some(elapsed) = intent.and_then(|i| send_ns.checked_sub(i.created_ns)) {
                latency.record(Stage::DecisionCommitToSend, elapsed);
            }
            if let Some(elapsed_ns) = send_ns.checked_sub(certificate.checked_ns) {
                latency.record(Stage::DecisionCutToSend, elapsed_ns);
            }
            if let Some(elapsed_ns) = trace.decision_ingress_ns.and_then(|ns| send_ns.checked_sub(ns)) {
                latency.record(Stage::IngressToSend, elapsed_ns);
            } else {
                self.each(|totals| totals.certified_sends_without_ingress += 1);
            }
        }
        match trace.response_ns {
            // The answer's round trip, by protocol: the ordinary command
            // connection (ws-fapi) or a REST write (protection).
            Some(response_ns) => latency.record(
                if trace.ws { Stage::SendToAckWs } else { Stage::SendToAckRest },
                response_ns.saturating_sub(send_ns),
            ),
            None => self.each(|totals| totals.sends_without_response += 1),
        }
        self.each(|totals| totals.sends += 1);
        if let Some(intent) = intent
            && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
        {
            if crate::model_lifecycle::learner::reserve_observation(
                &mut self.awaiting_effect, state.calibration_index_budget_bytes() as usize,
            ) {
                self.awaiting_effect.push((trace.command_id, send_ns));
            } else {
                // This is only a latency label. Preserve the command and
                // count the missing measurement in its send window.
                self.each(|totals| totals.effects_unproven += 1);
            }
        }
        let Some(Action::Post { key, side, .. }) = intent.map(|intent| &intent.command.action) else {
            return;
        };
        let track = &mut self.sides[usize::from(*side > 0)];
        track.sent = Some((key.id, send_ns));
        track.fill_seen = false;
        if let Some(refill) = &mut track.refill
            && !refill.sent
        {
            // A post of the side after its order ended: the engine admits
            // no second order of a side while one is active.
            refill.sent = true;
            if let Some(dt) = send_ns.checked_sub(refill.since_ns) {
                latency.record(Stage::RefillToSend, dt);
                if refill.after_fill { latency.record(Stage::FillToPost, dt); }
            }
        }
    }

    /// What is read from the state and the host now, once for every summary:
    /// levels, the wealth and the resource counters.
    fn now(&self, state: &State, log: &RunLog) -> Now {
        let mut levels = vec![
            ("position_lots", i128::from(state.ledger.position)),
            ("effects_awaiting", self.awaiting_effect.len() as i128),
            ("roles_awaiting", self.pending_roles.len() as i128),
            ("roles_spilled", self.pending_roles.spilled() as i128),
            // The ledger books only inside an open operating period.
            (
                "ledger_projecting",
                i128::from(state.operating_opening.is_some() && state.operating_ledger.closing.is_none()),
            ),
        ];
        // The exchange clock apart from the local one (#408): the
        // `server − local` offset interval of the clock proof in force (ms;
        // `GET /fapi/v1/time`), kept apart from the delays measured on the
        // local clock. Absent without a proof.
        if let Some((lower, upper)) = state.authority_sources.get("/fapi/v1/time")
            .and_then(|proof| proof.clock_offset_ms)
        {
            levels.push(("server_clock_offset_lower_ms", i128::from(lower)));
            levels.push(("server_clock_offset_upper_ms", i128::from(upper)));
        }
        let mut level = |name: &'static str, value: i128| {
            if value != 0 {
                levels.push((name, value));
            }
        };
        for side in [ASK, BID] {
            if let Some(refill) = &self.sides[side].refill {
                level(REFILL_FIELDS[side][2], i128::from(self.last_ns.saturating_sub(refill.since_ns)));
            }
        }
        if let Some((_, since)) = self.reverse_since {
            level("reverse_refill_open_ns", i128::from(self.last_ns.saturating_sub(since)));
        }
        level("missing_fees", state.ledger.missing_fees() as i128);
        if let Some(since) = self.backlog_since_ns {
            level("backlog_open_ns", i128::from(self.last_ns.saturating_sub(since)));
        }
        // Exit and risk responsibility now: loss consumed of the mandate,
        // the ledger's observed marked drawdown, unresolved commands,
        // latched halts, and inventory whose opening predates this run.
        level("consumed_loss_atoms", state.safety.consumed_loss);
        if let Some(drawdown) = &state.operating_ledger.observed_drawdown {
            level("observed_drawdown_18", drawdown.maximum_drawdown_18);
            level("drawdown_skipped_cuts", i128::from(drawdown.skipped_cuts));
        }
        level("halts", state.halted.len() as i128);
        let (mut pending, mut unknown) = (0i128, 0i128);
        for (_, intent) in state.pending_commands() {
            pending += 1;
            unknown += i128::from(intent.status == CommandStatus::Unknown);
        }
        level("pending_commands", pending);
        level("unknown_commands", unknown);
        level(
            "open_inherited_lots",
            i128::from(self.open_lots.iter().filter(|lot| lot.opened_ns.is_none()).map(|lot| lot.lots).sum::<u64>()),
        );
        if let Some(Lot { opened_ns: Some(opened_ns), .. }) = self.open_lots.front() {
            level("oldest_open_lot_ns", i128::from(self.last_ns.saturating_sub(*opened_ns)));
        }
        level("fill_position_lots", i128::from(self.position));
        let wealth = Self::wealth_of(state, self.position, &self.open_lots);
        if let Some(unpaired) = wealth.unpaired_18 {
            levels.push(("unpaired_mtm_18", unpaired));
        }
        state.surface_metrics(&mut levels);
        let required_atoms_per_second = state.config.volume_progress.as_ref()
            .and_then(|v| v.required_rate(state, self.last_ns))
            .map(|rate| rate * 10_f64.powi(i32::from(state.config.contract.money_decimals)))
            .filter(|rate| rate.is_finite() && *rate > 0.);
        Now { levels, wealth, resources: Resources::read(log), required_atoms_per_second }
    }

    fn summary(
        totals: &Totals,
        open_ns: u64,
        wealth: &Wealth,
        resources: &Resources,
        now: &Now,
    ) -> Vec<(&'static str, i128)> {
        let mut out = vec![
            ("open_ns", i128::from(open_ns)),
            ("window_ns", i128::from(totals.elapsed_ns)),
            ("authorized_ns", i128::from(totals.authorized_ns)),
        ];
        out.extend_from_slice(&now.levels);
        totals.fields(&mut out);
        totals.continuous(wealth, &now.wealth, &mut out);
        // A projection at the current reconciled target rate. These are
        // operational opportunity proxies, never actual matched fills.
        if totals.print_gaps == 0 && totals.unclassified_print_atoms == 0 && totals.elapsed_ns > 0 {
            let market = totals.ordinary_print_atoms;
            let available = totals.available_print_atoms;
            let resting = totals.resting_print_atoms;
            if market > 0 {
                out.push(("available_share_ppm", (available as f64 / market as f64 * 1e6) as i128));
            }
            if available > 0 {
                out.push(("resting_share_ppm", (resting as f64 / available as f64 * 1e6) as i128));
            }
            if let Some(rate) = now.required_atoms_per_second {
                let target = rate * totals.elapsed_ns as f64 / 1e9;
                out.push(("projected_target_atoms", target.ceil() as i128));
                out.push(("resting_capacity_shortfall", i128::from(target > resting as f64)));
                if resting > 0 {
                    out.push(("required_resting_capture_ppm", (target / resting as f64 * 1e6).ceil() as i128));
                }
            }
        }
        now.wealth.change(wealth, totals, &mut out);
        now.resources.change(resources, &mut out);
        out
    }

    /// The current window and the run so far.
    pub fn status(&self, state: &State, latency: &Latency, log: &RunLog, emergency: bool) -> OperatingStatus {
        let now = self.now(state, log);
        // Use only already priced single legs. Endpoint units are utility,
        // not basis points. Unpriced or omitted actions have no estimate.
        let quote = state.last_decision.as_ref().filter(|_| !emergency).and_then(|record| {
            let scan = record.decision.live_scan.as_ref()?;
            let mut best = [None::<i128>;2];
            for (plan, value) in scan.candidates.iter().zip(&scan.candidate_values_pico) {
                let Some([_,gain]) = value else { continue };
                let side = match (plan[0],plan[2]) {
                    (bid,-1) if bid > 0 => 0,
                    (-1,ask) if ask > 0 => 1,
                    _ => continue,
                };
                let value = i128::from(*gain);
                best[side] = Some(best[side].map_or(value, |b| b.max(value)));
            }
            Some(serde_json::json!({
                "sequence": record.sequence, "bid_utility_pico": best[0],
                "ask_utility_pico": best[1], "positive": scan.positive_gain,
                "numerical": scan.numerical_gain, "nonpositive": scan.nonpositive_gain,
                "illegal": scan.legal_refused, "unpriced": scan.score_unavailable,
                "no_service": scan.no_service, "quota_refused": scan.plans_quota_refused,
                "mandate_refused": scan.mandate_refused,
            }))
        });
        OperatingStatus {
            sequence: state.sequence,
            as_of_ns: self.last_ns,
            account: serde_json::json!({
                "money_decimals":state.config.contract.money_decimals,
                "position_confirmed":state.position_confirmed,
                "health":state.health.as_ref().map(|h| serde_json::json!({
                    "observed_ns":h.observed_ns,"valid_until_ns":h.valid_until_ns,
                    "equity_atoms":h.equity,"free_margin_atoms":h.free_margin,
                    "reconciled_position":h.reconciled_position,
                })),
            }),
            quote,
            installed_market: if emergency { serde_json::Value::Null } else { state.hawkes_diagnostics(self.last_ns) },
            depth_evidence: state.depth_diagnostics(self.last_ns),
            window_depth_unknown_ns: self.window.depth_reason_ns.clone(),
            run_depth_unknown_ns: self.run.depth_reason_ns.clone(),
            peer_delivery:state.peer_delivery_metrics(),
            run_dual_by_position: self.run.dual_by_position.iter()
                .map(|(&(held,b,a,d),&ns)| (held,b,a,d,ns)).collect(),
            run_joint_quotes: self.run.joint_quotes.iter().map(|(&(b,a,p),&ns)|(b,a,p,ns)).collect(),
            feature_calibration: if emergency { serde_json::Value::Null } else { state.scale_metrics() },
            latest_scan: self.run.latest_scan,
            window_inventory_release: self.release_window.clone()
                .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok()),
            run_inventory_release: self.release_run.clone()
                .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok()),
            window: Self::summary(&self.window, self.window_open_ns, &self.wealth_window, &self.resources_window, &now)
                .into_iter()
                .collect(),
            run: Self::summary(&self.run, self.run_open_ns, &self.wealth_run, &self.resources_run, &now)
                .into_iter()
                .collect(),
            segments: latency.segments(),
            requests: self.requests(state),
            service_identity: state.service_identity.clone(),
        }
    }

    /// Ends the window: its record (`Latency::flush` adds the window's
    /// latency segments and emits it) and a new window from now.
    pub fn close_window(&mut self, state: &State, log: &RunLog) -> Event {
        // Separate payloads retain independent runlog size bounds.
        for (reason, value) in [
            (Reason::InstalledMarket, state.hawkes_diagnostics(self.last_ns)),
            (Reason::FeatureCalibration, state.scale_metrics()),
            (Reason::MarketEvidence, serde_json::json!({
                "unknown_ns_by_reason": self.window.depth_reason_ns,
                "depth": state.depth_diagnostics(self.last_ns), "last_scan": self.window.latest_scan,
            })),
        ] {
            log.emit(Event::new(Category::Operating, reason).state_sequence(state.sequence).diagnostic(value));
        }
        let mut event = Event::new(Category::Operating, Reason::OperatingWindow)
            .state_sequence(state.sequence);
        let now = self.now(state, log);
        for (name, value) in
            Self::summary(&self.window, self.window_open_ns, &self.wealth_window, &self.resources_window, &now)
        {
            event = event.value(name, value);
        }
        if let Some(peak) = log.take_rss_window_peak() {
            event = event.value("rss_window_peak_bytes", peak);
        }
        // What the window ran: the service identity record, the model and
        // the control snapshot of the decision in force.
        let decision = state.last_decision.as_ref();
        let booked_inventory_release = self.release_window.take()
            .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok());
        self.release_window = state.operating_ledger.first_unprojected_sequence.is_none()
            .then(|| ReleaseClock::new(self.last_ns, state.ledger.position));
        event = event.diagnostic(serde_json::json!({
            "booked_inventory_release": booked_inventory_release,
            "requests": self.requests(state),
            "service_identity": state.service_identity,
            "model_sha256": decision.map(|record| &record.decision.model_sha256),
            "basis_sha256": decision.map(|record| &record.decision.basis_sha256),
            "decision_sequence": decision.map(|record| record.sequence),
            // The installed release's reduction readings (§5.0): its
            // refusals by name, rows, nonzeros, structural bound and work.
            "execution_surface": state.control.as_ref()
                .and_then(|control| control.continuation.released.as_ref())
                .map(|table| table.surface_summary()),
        }));
        if let Some(identity) = &state.service_identity {
            event = event.value("service_identity_sequence", identity.sequence);
        }
        self.window = Totals::default();
        self.window_after = self.booked_through;
        self.window_open_ns = self.last_ns;
        self.wealth_window = now.wealth;
        // Lots that no longer make up the ledger's position, or hold a lot
        // without a price once a Mark is known, are anchored again so the
        // next window can be checked.
        let unpriced = state.official_mark.is_some() && self.open_lots.iter().any(|lot| lot.price.is_none());
        if !now.wealth.inventory_matches || unpriced {
            (self.position, self.open_lots) = Self::anchor(state);
            self.wealth_window = Self::wealth_of(state, self.position, &self.open_lots);
            self.run.attribution_reanchors += 1;
            event = event.value("attribution_reanchored", 1);
        }
        self.resources_window = now.resources;
        for peak in self.request_peaks.values_mut().chain(self.request_observed_peaks.values_mut()) {
            *peak = 0;
        }
        event
    }
}

#[test]
fn continuous_coverage_and_economics_use_matching_units() {
    let mut t = Totals::default();
    let mut out = Vec::new();
    let a = Wealth { factor: 10_000_000_000, marked_18: Some(0), ..Default::default() };
    let b = Wealth { marked_18: Some(-1_000_000_000_000_000), ..a };
    t.continuous(&a,&b,&mut out);
    assert!(out.is_empty());
    t.elapsed_ns = 2_000_000_000;
    t.authorized_ns = 1_000_000_000;
    t.both_resting_ns = 400_000_000;
    t.single_resting_ns = 100_000_000;
    t.no_resting_ns = 500_000_000;
    t.economics.maker_notional_atoms = 100_000_000;
    t.economics.buy_notional_atoms = 100_000_000;
    t.continuous(&a,&b,&mut out);
    assert!(out.contains(&("both_resting_ppm",400_000)));
    assert!(out.contains(&("maker_per_second_18",500_000_000_000_000_000)));
    assert!(out.contains(&("maker_per_resting_second_18",2_000_000_000_000_000_000)));
    assert!(out.contains(&("net_wealth_per_notional_ppb",-1_000_000)));
    assert!(!out.iter().any(|(k,_)| *k=="inventory_both_resting_ppm"));
}


#[test]
fn dual_time_partitions_authorized_intervals_once() {
    let mut t = Totals::default();
    let mut h = Held { economic_dual: Some(true), desired_dual: Some(true), quotes: [Quote::Resting, Quote::Changing],
        ..Held::default() };
    t.accrue(&h, 17);
    h.authorized = true;
    t.accrue(&h, 5);
    h.position_abs = 1;
    h.quotes[BID] = Quote::Resting;
    t.accrue(&h, 3);
    h.desired_dual = None;
    h.quotes = [Quote::Empty;2];
    t.accrue(&h, 7);
    assert_eq!((t.economic_known_ns,t.economic_dual_ns), (15,15));
    assert_eq!(t.economic_dual_without_desired_ns,7);
    assert_eq!(t.desired_dual_without_resting_ns,5);
    assert_eq!(t.dual_by_position.values().sum::<u64>(), 15);
    assert_eq!(t.dual_by_position[&(false, "changing", "resting", Some(true))], 5);
    assert_eq!((t.desired_dual_ns,t.desired_known_ns,t.both_resting_ns), (8,8,3));
}

#[test]
fn reverse_compute_gaps_follow_primary_cause_and_preserve_missing_time() {
    let mut t = Totals::default();
    let mut h = Held { authorized: true, position_abs: 1, long: true,
        quotes: [Quote::Empty; 2], ..Held::default() };
    for (reason, expected) in [
        (CONDITIONAL_DEADLINE, Gap::ConditionalDeadline),
        (QUEUE_BUDGET, Gap::QueueBudget),
        ("Unknown: inventory solver resource admission stopped: Work", Gap::SolverBudget),
    ] {
        let mask = bit(unknown_gap(reason));
        assert_eq!(mask, bit(expected));
        assert_eq!(gap_class(mask.trailing_zeros() as usize), gap_class(Gap::DecisionPending as usize));
        h.causes[ASK] = mask;
        t.accrue(&h, 3);
        h.causes[ASK] |= bit(Gap::AccountGap);
        t.accrue(&h, 2);
        assert_eq!(t.reverse_gap_ns[mask.trailing_zeros() as usize], 3);
    }
    assert_eq!(t.reverse_gap_ns[Gap::AccountGap as usize], 6);
    assert_eq!(t.reverse_gap_ns.iter().sum::<u64>(), 15);
    assert_eq!(t.reverse_missing_ns, 15);
    assert_eq!(bit(unknown_gap("Unknown: depth behind ticker time")), bit(Gap::DepthMissing));
    assert_eq!(bit(unknown_gap("Unknown: other")), bit(Gap::DecisionUnknown));
}

#[test]
fn pending_entry_preserves_the_unlocked_sides_scan() {
    let mut scan = mm_core::control::select::LiveScanCoverage::default();
    scan.evidence.locked_side[0] = true; // bid in controller order
    scan.prices_uncovered = 1;
    scan.posts[BID].uncovered = 1;
    assert_eq!(scan_gap_mask(&scan, ASK, true), bit(Gap::PendingEntry));
    scan.posts[ASK].prices = 2;
    scan.posts[ASK].uncovered = 1;
    scan.evidence.depth_omitted[1] = 1;
    let expected = bit(Gap::DepthMissing) | bit(Gap::SearchUncovered);
    assert_eq!(scan_gap_mask(&scan, ASK, true), expected | bit(Gap::PendingEntry));
    assert_eq!(scan_gap_mask(&scan, ASK, false), expected);
    assert_eq!(scan_gap_mask(&scan, BID, true), bit(Gap::PendingEntry));
    scan.evidence.conditional_book = true;
    assert_eq!(scan_gap_mask(&scan, ASK, true), expected | bit(Gap::CommandInFlight) | bit(Gap::PendingEntry));
    assert_eq!(scan_gap_mask(&scan, BID, true), bit(Gap::CommandInFlight) | bit(Gap::PendingEntry));
}
