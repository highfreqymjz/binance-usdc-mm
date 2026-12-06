//! Finite-horizon values of a fixed reference policy by the renewal
//! equation of its cycles (#407 K6, final design §10):
//!
//!   V_i(t) = B_i(t) + Σ_j ∫_[0,t) V_j(t − s) K_ij(ds),   K_ij(ds) = P(σ ∈ ds, q′ = j | i),
//!
//! t the time left, σ the time the quote's cycle ends (the true no-order
//! state), B the reward to min(σ, t) and, for a cycle still running at the
//! operating end, the authorized disposal G after the terminal Cancel
//! flight. With L_i(t) = g_i t + b_i the long-run line of the same policy,
//! d = V − L solves the relative equation d = η + K d, η = B + K L − L: the
//! values are computed as V, every read split into its gain line (exact:
//! ∫ g_j (t − s) K_ij(ds) = g_j (t p_ij − m_ij), each successor by its own
//! mass p_ij and its own first moment m_ij of σ) and the deviation
//! d̃_j = V_j − g_j t read over the cycle's window. A state that waits keeps
//! its inventory: its value accrues its holding reward exactly.
//!
//! Two reads of a cycle:
//! - whole (`evaluate_cycle`), wherever its window holds no authorization
//!   end: the joint law of σ and the fills of `kernel::CycleRow` (the uncut
//!   tables: no calendar node), each successor's deviation read at its mean
//!   age within the convex and concave hulls of the published values over
//!   the window (`WindowRead`), the worst joint law of acceptance and rows
//!   taken at every time (`ReferenceCycle::worst`), a settlement inside the
//!   window carried on each successor's inventory;
//! - cut at the calendar nodes (`quote_value`, `kernel::CycleTruncation`),
//!   within the nodes of the operating end, where the cycles still running
//!   are closed at it.
//!
//! Errors are published, each an upper bound (`CalendarOutput`). The
//! published value V̂ is linear between the calendar times; e = V̂ − V
//! solves e = R + K e with R the residual of V̂ in the renewal equation, so
//! over each step x = sup |e| satisfies
//!   x ≤ ρ + P_in max(x, E) + P_out E,
//! ρ the bound on |R| over the step (`SOURCE_NAMES`: the hull's width at
//! each successor's mean, the interpolation inside the step, the step's
//! predictor, the Post's answer delay, the cycle's tail past the window,
//! the fills after a settlement, the kinds of change that share a time
//! moment, the allocation's choice, rounding), E the bounds of the steps
//! the window reads below this one, P_in the mass that may read inside the
//! step and P_out the mass that cannot (`error_bounds`). Nothing is added
//! per step beyond ρ: a quote whose fills lead to states that wait carries
//! ρ times its expected cycles to them, whatever the time since the start.
//! The cut cycles carry the truncation law's own error (`TruncationError`)
//! and the bounds of `quote_value`.
//!
//! Every calendar time up to the clock is computed: nothing is extrapolated
//! from the values computed. A recursion its deadline or the solver's
//! resources stop publishes nothing (Unknown); far from every boundary the
//! values are the long-run reference within the embedded chain's transient
//! bound instead (`control::transient`).

use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::{CycleAllocation, CycleStepWeights, CycleTimeLaw, CycleTruncation, ReferenceCycle};
use super::reward::OperatingConstraints;
use crate::Result;

/// One state of the published policy as the calendar reads it.
#[derive(Clone, Copy)]
pub(crate) enum CalendarAction<'a> {
    /// No order: the inventory is kept and accrues `holding` per second.
    Wait,
    /// The quote's cycle, with its truncations at the calendar nodes, and
    /// the joint law of its acceptance and its rows the policy is published
    /// at (the reference's, `inventory`: the one its long-run line and the
    /// values the recursion starts from are of).
    Quote(&'a ReferenceCycle, &'a CycleAllocation),
}

#[derive(Clone)]
pub(crate) enum FundingCash {
    Linear(f64),
    Conditional(crate::facts::SettlementCash),
}

impl FundingCash {
    pub(crate) fn at(&self, lots: i64) -> f64 {
        match self {
            Self::Linear(per_lot) => *per_lot * lots as f64,
            Self::Conditional(cash) => cash.at(lots),
        }
    }

    fn max_step(&self, lots: i64, side: i64, width: usize) -> f64 {
        match self {
            Self::Linear(per_lot) => per_lot.abs(),
            Self::Conditional(_) => (1..width).map(|k| {
                let q = lots + side * k as i64;
                (self.at(q) - self.at(q - side)).abs()
            }).fold(0.0, f64::max),
        }
    }
}

pub(crate) struct CalendarInputs<'a> {
    /// The inventory of each state, consecutive lots.
    pub lots: Vec<i64>,
    pub actions: Vec<CalendarAction<'a>>,
    /// Holding reward per second of each inventory (its Wait law).
    pub holding: &'a [f64],
    /// Point score of the terminal disposal of each state.
    pub terminal: &'a [f64],
    /// (remaining seconds, cash per long lot) of each settlement, each at
    /// the latest time it can happen.
    pub funding: Vec<(f64, FundingCash)>,
    /// The widest window of times a settlement can happen in, seconds
    /// before the latest (`InventoryFunding::earliest_remaining_seconds`):
    /// Funding is paid on the inventory held at the actual settlement
    /// (final design §8), so the fills inside the window may or may not be
    /// paid for.
    pub funding_window: f64,
    /// ν_r and ν_c.
    pub request_weight: f64,
    pub capital_weight: f64,
    /// Gain and bias of the same policy (`smdp::evaluate`).
    pub gain: &'a [f64],
    pub bias: &'a [f64],
    /// Each state's mean time between inventory changes, the shortest: the
    /// spacing of the published nodes, and the step of the times near the
    /// operating end.
    pub step_seconds: f64,
    /// The cycles' read window and their tail past it (`CycleWindow`).
    pub window: CycleWindow,
    /// The smallest difference the ranking resolves (one tick on one lot):
    /// what the step's own residual is held against (`calendar_values`).
    pub resolution: f64,
    /// Where the recursion starts: the operating end (None), or a
    /// settlement below the read window with each state's value there (the
    /// settlement paid) and its error (`transient`: the previous segment's
    /// transient bound carried to it). A read below the start is the
    /// previous segment's line within its transient bound there
    /// (`CalendarStart::below`); below its own boundary, within the range
    /// of the values computed (`History::read`).
    pub start: Option<CalendarStart>,
    /// Stop where the values have left the transient of the start
    /// (`BandRequest`) and return the band they stay in (`Band`) instead of
    /// the published nodes.
    pub band: Option<BandRequest<'a>>,
}

/// The request of the band of d = V − g t − b past the start's transient
/// (`Band`, #407 P0 A: the extremal principle). `groups[i]`: the set of
/// states state i's band is taken over, closed under the policy's
/// transitions (a closed class and the states absorbed into it alone); None
/// for a state that can reach several, whose band is over every state.
/// `width`: the band's width at or below which the recursion stops.
/// `kind`: what the recursion solves (`BandKind`).
pub(crate) struct BandRequest<'a> {
    pub groups: &'a [Option<usize>],
    pub width: f64,
    pub kind: BandKind,
}

/// What a band's recursion solves, and so what its band holds past its
/// time (`Band::tail`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BandKind {
    /// d = V − g t − b of a value with its line: the line's residual R[L]
    /// is a source of d (its far part γ t + β is bounded apart, the rest
    /// is not homogeneous near a boundary), so the band drifts past its
    /// time by every cycle's residual (`Band::tail`, #683 review B1).
    Transient,
    /// A unit settlement's response Φ = V_with − V_without: the difference
    /// of the two solutions of one equation under one kernel and policy
    /// with and without that settlement's cash. Every reward, holding,
    /// terminal value, weight and the line cancel in it, R[L] with them,
    /// and Φ = K Φ exactly past the settlement; the recursion solves Φ
    /// itself (`unit_response`: no reward, holding, terminal value, weight,
    /// gain or bias, only the cash), so its computed values' errors are
    /// bounds of the true Φ. Past the band's time Φ stays inside the band
    /// but for the mass a cycle reads beyond its read window (`Band::tail`).
    UnitResponse,
}

/// Whether `inputs` solve a unit settlement's response (`BandKind::
/// UnitResponse`): then no reward, holding, terminal value, weight or line
/// may enter (checked by `calendar_values`).
fn unit_response(inputs: &CalendarInputs<'_>) -> bool {
    inputs.band.as_ref().is_some_and(|band| band.kind == BandKind::UnitResponse)
}

/// The band of d = V − g t − b at the calendar time `time` (#407 P0 A).
///
/// Past the reads of the start (every cycle read whole, its read window
/// above the start) the true d obeys d = η + K d (final design §10), K a
/// probability over the successors and the ages of the read window, η the
/// line's own residual under these cycles (R[L], not zero: the calendar's
/// cycles are not exactly the ones g and b solve, `CalendarOutput::
/// residuals`). Split d = d_far + h: d_far carries η (γ t + β, bounded
/// apart and published apart, `smdp::difference_bounds`), h the start's
/// transient and solves the homogeneous equation but for each cycle's
/// residual of the deviation R[d̂] (with the step's interpolation and
/// predictor) and the tail past the window. So h at every later time stays
/// between the least and the largest value it takes on one read window,
/// over a set of states closed under the transitions (the extremal
/// principle), less and plus what that residual adds: per second left
/// past `time` at most `tail` (the largest per cycle, times the cycles
/// chained in a second, `error_bounds`' z over the step). The true h on
/// the window ending at `time` lies within the computed d̂ ∓ its error
/// bound e there, so at every later time
///   min(d̂ − e) − tail·Δ ≤ h ≤ max(d̂ + e) + tail·Δ  (over the window and
///   the state's set). `middle` and `half` are that band's per state.
///
/// Valid for the whole-cycle reads only: the computed errors e are those of
/// the Jensen hull reads (`WindowRead`, `ErrorRead`), which read no node.
///
/// A unit settlement's response (`BandKind::UnitResponse`) is not d of a
/// value with its line but Φ = V_with − V_without, and its band holds past
/// its time without the cycles' residual R[d̂] (that residual is of the
/// computed values; it is already in their error bounds e, which bound the
/// true Φ). Three conditions, each checked:
/// 1. One kernel and one policy past the band's time: Φ = K Φ exactly. The
///    recursion runs one policy's cycles over the horizon (a settlement that
///    changed the policy, its laws or the constraints would be another
///    segment), and the cash is the settlement's point cash times each
///    state's lots, which `InventoryPolicy::far_test` checks before it
///    reuses the response for any other settlement.
/// 2. What leaves the band is only the mass a cycle reads beyond its read
///    window (and the part with no end read), which reads values outside
///    the band, anywhere in the range Φ took since the settlement within
///    its errors: per cycle (window.mass + window.unresolved) × that range,
///    chained per second as the transient's residual is (`tail`).
/// 3. e bounds the true Φ, not an intermediate quantity: the recursion
///    solves Φ itself, with no reward, holding, terminal value, weight,
///    gain or bias (`calendar_values` refuses a unit response with any of
///    them), so its values' error system bounds the true Φ.
/// The band of a value with its line (`BandKind::Transient`) keeps the
/// cycles' residual per second: R[L] is a source of d, not homogeneous
/// near a boundary (#683 review B1).
pub(crate) struct Band {
    pub time: f64,
    pub middle: Vec<f64>,
    pub half: Vec<f64>,
    pub tail: f64,
    /// Whether the widest band is within the width requested.
    pub resolved: bool,
    /// The widest band, and the amplitude of d̂ alone in it.
    pub width: f64,
    pub amplitude: f64,
    /// The whole-cycle times computed up to the stop.
    pub steps: usize,
}

/// The window of a whole cycle's reads and the cycles' length tail past
/// it, from any state (`kernel::InventoryReview::cycle_running_bound`, the
/// real order's: from its Post, the answer delay included): W seconds after
/// the Post; `mass` ≥ P(σ > W); `beyond_seconds` ≥ E[(σ − W)⁺] over the
/// ends up to the last tail time read; `unresolved` ≥ the probability of
/// no end by that time.
#[derive(Debug, Clone)]
pub(crate) struct CycleWindow {
    pub seconds: f64,
    pub mass: f64,
    pub beyond_seconds: f64,
    pub unresolved: f64,
    /// ≥ ∫_T^∞ P(σ > s) ds past the last tail time T read: the Keep
    /// phase's Chernoff bound over its decay rate there
    /// (`kernel::InventoryReview::model_cycle_tail_parts`); None where a
    /// share never ends (a Cancel never answered) or the bound does not
    /// decay, and the ends' time past T has no bound.
    pub beyond_last: Option<f64>,
    /// The cycles' length tail read, (v, ≥ P(σ > v)), v increasing and the
    /// tail nonincreasing: the mass a read window shorter than `seconds`
    /// leaves outside it (near the operating end, where the window cannot
    /// reach back a whole W) is the tail at its own span, not all of it.
    pub tails: Vec<(f64, f64)>,
}

impl CycleWindow {
    /// ≥ P(σ > span): the tail at the latest time read at or below `span`
    /// (the tail does not increase), one below the first.
    fn tail_at(&self, span: f64) -> f64 {
        self.tails.iter().take_while(|&&(time, _)| time <= span).last().map_or(1.0, |&(_, tail)| tail)
    }
}

pub(crate) struct CalendarStart {
    pub time: f64,
    pub values: Vec<f64>,
    pub errors: Vec<f64>,
    /// Below the start, back to the previous segment's boundary: each
    /// state's value is its line g t + b + d∞ (`line`: the settlement not
    /// yet paid), within the transient bound of that boundary at the
    /// elapsed time, nonincreasing in it: (time, bound) pairs, times
    /// increasing, each bound holding at and above its time.
    pub line: Vec<f64>,
    pub below: Vec<(f64, f64)>,
    /// States that wait for ever (a closed class of one Wait state): the
    /// line is their value exactly at every time, no transient.
    pub exact: Vec<bool>,
    /// States whose line lacks their closed class's constant c (one per
    /// class, the deviation of a member at the start): the transient bound
    /// holds for differences at one time only, so below the start such a
    /// state's deviation from c is within the hull of its class's
    /// deviations since the previous boundary, `hull` (that segment's
    /// span S: the deviations there and a cycle in flight across it).
    pub lacking: Vec<bool>,
    pub hull: f64,
}

impl CalendarStart {
    /// The value of state `to` at `when` below the start and its error,
    /// when the previous segment's bound covers `when`.
    fn read(&self, gain: &[f64], to: usize, when: f64) -> Option<(f64, f64)> {
        if when >= self.time {
            return None;
        }
        let at = self.below.partition_point(|&(time, _)| time <= when).checked_sub(1)?;
        let error = if self.exact[to] { 0.0 } else if self.lacking[to] { self.hull } else { self.below[at].1 };
        Some((gain[to] * when + self.line[to], error))
    }
}

pub(crate) struct CalendarOutput {
    /// Per state, the residual of one whole-cycle evaluation of the line
    /// L = g t + b itself, ρ_far = R[L] (zero for a state that waits), and
    /// the same without the Cancel answer law's published steps
    /// (`CANCEL_STEPS`, `CANCEL_MONEY`, `CANCEL_SECONDS`). Far from the
    /// operating end it does not depend on the time (the kernel and the
    /// scheme are the same at every time; a settlement does not change
    /// them), so its error is the Poisson part γ t + β of the error
    /// equation (`smdp::difference_bounds`), once for the whole horizon.
    /// The error system here carries only the rest, R[V̂] − R[L] = R[d̂]
    /// (`evaluate_cycle` on the deviation d̂ = V̂ − L).
    /// The third: per state, the statistical part of that evaluation
    /// (`Evaluated::statistical`), published apart.
    pub residuals: [Vec<f64>; 3],
    /// The published times, increasing, from below the read window to `now`.
    pub nodes: Vec<f64>,
    /// Scores at each node (after a settlement there).
    pub scores: Vec<Vec<f64>>,
    /// Per published segment and state, the bound on the state's value
    /// inside it beyond the hull of its two node scores, its node values'
    /// own errors included.
    pub errors: Vec<Vec<f64>>,
    /// Per published segment and state, the largest bound on the state's
    /// own value error at any time inside it, its two nodes included: the
    /// part of `errors` that is not the computed values' distance from
    /// their chord.
    pub segment_errors: Vec<Vec<f64>>,
    /// Per published segment and adjacent pair (n, n + 1), the computed
    /// difference V̂(n + 1) − V̂(n) at the times inside it beyond the chord
    /// of its two node differences (the right node at its left limit): the
    /// band of the difference itself, without either value's own error.
    pub pair_bands: Vec<Vec<f64>>,
    /// Funding cash by inventory settled at each published node.
    pub settlements: Vec<Vec<f64>>,
    /// Per published node, each state's own value error.
    pub value_errors: Vec<Vec<f64>>,
    /// V and ∂V/∂t at `now`, a node.
    pub at_now: Vec<f64>,
    pub slope: Vec<f64>,
    /// Calendar times computed.
    pub times: usize,
    /// Per quoting state whose cycle is read whole at the clock: its
    /// advantage there over waiting at its state through the same clock
    /// (the same random time σ, then the same values), the infimum over the
    /// joint laws of its acceptance and its rows, and the bound on its
    /// error: Σ_j ∫ (V_j − V_i)(t − s) K_ij(ds) + B − h_i E[σ], both values
    /// read at the same times, so a mass that stays at the state compares
    /// nothing (#407 P0 A: one conditional clock for both sides).
    pub advantages: Vec<Option<(f64, f64)>>,
    /// The whole-cycle evaluations made and the sum of their local
    /// residuals by source (`SOURCE_NAMES`), for the solve's log.
    pub sources: [f64; SOURCES],
    pub evaluations: usize,
    /// The largest statistical part of a whole cycle's local residual
    /// (`Evaluated::statistical`) over the evaluations whose values were
    /// kept, and their sum: published apart, not in any error here.
    pub statistical: (f64, f64),
    /// The seconds the whole-cycle times took, for the solve's log.
    pub whole_seconds: f64,
    /// With a band requested (`CalendarInputs::band`): the narrowest band
    /// found up to the stop, None when no time's read window lay above the
    /// start with every cycle read whole. The nodes are then not published.
    pub band: Option<Band>,
}

/// The change of a cycle's reads over one cell of its truncation nodes,
/// from the node `low` to any elapsed time up to the node `high`, each an
/// upper bound (the quantities named monotone are nondecreasing in the
/// elapsed time, `kernel::CycleTruncation`):
/// - `ended`: Σ_k ended_k, the mass that ends inside the cell;
/// - `running`: the running mass that moves (ends, or fills a lot) inside
///   it, at most Δended + Δfilled_lots;
/// - `reward`: the change of the reward to min(σ, e): |edge|·Δfilled +
///   Δprice_moves + Δrecede_moves for the fills (|edge|·Δfilled ≤
///   |Δprofit| + Δprice_moves + Δrecede_moves, the price part of profit
///   moving by at most those), ν_r Δrequests, ν_c Δcapital_seconds and
///   max|h| Σ_k Δholding_k;
/// - `terminal`: the change of the terminal flight's own reward: the
///   running mass that moves changes which flights there are, each by at
///   most the per-order bound of a flight (`per_order`); a flight that
///   stays running changes inside the cell too (its fills shrink with the
///   time left, not monotone), each by at most twice that bound.
struct CellBound {
    ended: f64,
    running: f64,
    reward: f64,
    terminal: f64,
}

fn cell_bound(low: &CycleTruncation, high: &CycleTruncation, request_weight: f64, capital_weight: f64, holding: f64) -> CellBound {
    let sum = |values: &[f64]| values.iter().sum::<f64>();
    let ended = (sum(&high.ended) - sum(&low.ended)).max(0.0);
    let filled = (high.filled_lots - low.filled_lots).max(0.0);
    let moves = (high.price_moves - low.price_moves).max(0.0) + (high.recede_moves - low.recede_moves).max(0.0);
    let reward = (high.profit - low.profit).abs() + 2.0 * moves
        + request_weight.abs() * (high.requests - low.requests).max(0.0)
        + capital_weight.abs() * (high.capital_seconds - low.capital_seconds).max(0.0)
        + holding * high.holding.iter().zip(&low.holding).map(|(high, low)| (high - low).max(0.0)).sum::<f64>();
    let running = ended + filled;
    // The running mass that moves inside the cell changes which flights
    // there are and from which state; the mass running at `low` that stays
    // running keeps its flight, whose value still changes with the time
    // left, by at most two flights' bounds (#660 review B3).
    let held = low.running.iter().sum::<f64>();
    let terminal = (running + 2.0 * held) * per_order(low, request_weight, capital_weight, holding);
    CellBound { ended, running, reward, terminal }
}

/// The bound on the reward of the terminal flight of one order still
/// running at a node: it earns at most `terminal_order_money` from its
/// fills, pays at most one Cancel, `terminal_order_capital_seconds` of
/// margin and `terminal_order_seconds` of holding (`kernel::CycleTruncation`,
/// each an upper bound from that order's state over the whole cell).
fn per_order(node: &CycleTruncation, request_weight: f64, capital_weight: f64, holding: f64) -> f64 {
    let bound = (|| -> Result<Interval> {
        let base = Interval::point(node.terminal_order_money)
            .add(Interval::point(request_weight.abs()))?;
        let capital =
            Interval::point(capital_weight.abs()).scale(node.terminal_order_capital_seconds)?;
        let seconds = Interval::point(holding).scale(node.terminal_order_seconds)?;
        Ok(base.add(capital)?.add(seconds)?)
    })();
    bound.map_or(f64::INFINITY, |bound| bound.upper)
}

/// The history of computed calendar times kept for the reads of later
/// ones: times increasing, each state's value and own error.
struct History {
    times: std::collections::VecDeque<f64>,
    values: std::collections::VecDeque<Vec<f64>>,
    errors: std::collections::VecDeque<Vec<f64>>,
    /// Per kept time and state, the bound on the published value's error
    /// over the whole step that ends at it (the value is linear inside).
    intervals: std::collections::VecDeque<Vec<f64>>,
    /// Per state, its least and largest deviation over the kept times
    /// (`reach_deviation_ranges`). `first` is the sequence of the oldest
    /// kept time.
    deviation_extremes: Extremes,
    first: u64,
}

/// Per state, the least and largest of a series over a sliding window of
/// times, as monotone queues of (sequence, entry): the fronts are the
/// extremes. O(1) amortized per state and time.
#[derive(Default)]
struct Extremes {
    lows: Vec<std::collections::VecDeque<(u64, f64)>>,
    highs: Vec<std::collections::VecDeque<(u64, f64)>>,
}

impl Extremes {
    fn push(&mut self, sequence: u64, entries: impl ExactSizeIterator<Item = f64>) {
        if self.lows.len() != entries.len() {
            self.lows = vec![Default::default(); entries.len()];
            self.highs = vec![Default::default(); entries.len()];
        }
        for (at, entry) in entries.enumerate() {
            let (lows, highs) = (&mut self.lows[at], &mut self.highs[at]);
            while lows.back().is_some_and(|&(_, low)| low >= entry) {
                lows.pop_back();
            }
            lows.push_back((sequence, entry));
            while highs.back().is_some_and(|&(_, high)| high <= entry) {
                highs.pop_back();
            }
            highs.push_back((sequence, entry));
        }
    }

    /// The time of sequence `first` leaves the window.
    fn pop(&mut self, first: u64) {
        for queue in self.lows.iter_mut().chain(self.highs.iter_mut()) {
            if queue.front().is_some_and(|&(at, _)| at == first) {
                queue.pop_front();
            }
        }
    }

    /// Per state, the range of the entries of the states `reaches[at]` over
    /// the window (unbounded where the window holds none of them).
    fn reach_ranges(&self, reaches: &[Vec<usize>]) -> Vec<f64> {
        reaches.iter().map(|reach| {
            let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &to| (
                self.lows.get(to).and_then(|queue| queue.front()).map_or(low, |&(_, least)| low.min(least)),
                self.highs.get(to).and_then(|queue| queue.front()).map_or(high, |&(_, largest)| high.max(largest)),
            ));
            if low <= high { high - low } else { f64::INFINITY }
        }).collect()
    }
}

impl History {
    /// The value of state `at` at `time` and its error: its deviation
    /// d = V − g t − b interpolated between the two calendar times around
    /// it, ending at the right knot's pre-Funding limit. Its error includes
    /// the larger node error, deviation motion and `amplitude(at, step)`, the
    /// bound on how far d moves beyond its two ends inside one step
    /// (`amplitude`). None before the kept history.
    fn read(
        &self, inputs: &CalendarInputs<'_>, at: usize, time: f64, left_limit: bool,
        amplitude: &dyn Fn(usize, f64) -> f64,
    ) -> Option<(f64, f64)> {
        let index = self.times.partition_point(|&kept| kept < time);
        let settlement_at = |row: usize| {
            let when = self.times[row];
            let cash = inputs.funding.iter()
                .filter(|(settlement, _)| when > 0.0 && *settlement == when)
                .map(|(_, cash)| Interval::point(cash.at(inputs.lots[at])));
            Interval::sum(cash)
        };
        if index < self.times.len() && self.times[index] == time {
            let error = self.errors[index][at];
            if !left_limit {
                return Some((self.values[index][at], error));
            }
            return Some(settlement_at(index).and_then(|cash| {
                let value = Interval::point(self.values[index][at]).sub(cash)?;
                let center = value.midpoint();
                let displacement = value.sub(Interval::point(center))?;
                let radius = displacement.lower.abs().max(displacement.upper.abs());
                // With a settlement window, the actual cash may already
                // be present immediately before the nominal time.
                let window = if inputs.funding_window > 0.0 {
                    cash.lower.abs().max(cash.upper.abs())
                } else {
                    0.0
                };
                let error = Interval::point(error).add(Interval::point(radius))?
                    .add(Interval::point(window))?.upper;
                Ok((center, error))
            }).unwrap_or((self.values[index][at], f64::INFINITY)));
        }
        if index == 0 || index == self.times.len() {
            return None;
        }
        let (low, high) = (index - 1, index);
        let step = self.times[high] - self.times[low];
        let share = (time - self.times[low]) / step;
        let deviation = |row: usize| self.values[row][at] - inputs.gain[at] * self.times[row] - inputs.bias[at];
        let right_limit = settlement_at(high).and_then(|cash| {
            Ok((cash, Interval::point(self.values[high][at]).sub(cash)?))
        });
        let left = deviation(low);
        let right = right_limit.as_ref().map_or(self.values[high][at], |(_, value)| value.midpoint())
            - inputs.gain[at] * self.times[high] - inputs.bias[at];
        let value = inputs.gain[at] * time + inputs.bias[at] + left + share * (right - left);
        let error = (|| -> Result<f64> {
            let gain = Interval::point(inputs.gain[at]);
            let bias = Interval::point(inputs.bias[at]);
            let left_bound = Interval::point(self.values[low][at])
                .sub(gain.scale(self.times[low])?)?
                .sub(bias)?;
            let (cash, right_limit) = right_limit?;
            let right_bound = right_limit.sub(gain.scale(self.times[high])?)?
                .sub(bias)?;
            let elapsed = Interval::point(time).sub(Interval::point(self.times[low]))?;
            let step_bound =
                Interval::point(self.times[high]).sub(Interval::point(self.times[low]))?;
            let share_bound = elapsed.div_positive(step_bound)?;
            let interpolated = gain
                .scale(time)?
                .add(bias)?
                .add(left_bound)?
                .add(share_bound.mul(right_bound.sub(left_bound)?)?)?;
            let rounding = interpolated.sub(Interval::point(value))?;
            let deviation_change = right_bound.sub(left_bound)?;
            let booked_change = Interval::point(self.values[high][at])
                .sub(gain.scale(self.times[high])?)?.sub(bias)?.sub(left_bound)?;
            let deviation_motion = deviation_change.lower.abs().max(deviation_change.upper.abs())
                .max(booked_change.lower.abs()).max(booked_change.upper.abs());
            let arithmetic = rounding.lower.abs().max(rounding.upper.abs());
            let window = if inputs.funding_window > 0.0 {
                cash.lower.abs().max(cash.upper.abs())
            } else {
                0.0
            };
            Interval::point(self.errors[low][at].max(self.errors[high][at]))
                .add(Interval::point(deviation_motion))?
                .add(Interval::point(amplitude(at, step_bound.upper)))?
                .add(Interval::point(arithmetic))?
                .add(Interval::point(window))
                .map(|bound| bound.upper)
        })()
        .unwrap_or(f64::INFINITY);
        Some((value, error))
    }

    /// Keep `time` with its values, its errors and its step's bounds, and
    /// each state's extremes; the times below `from` leave, but the last of
    /// them (a read at `from` lies on its chord to the next).
    fn push(&mut self, inputs: &CalendarInputs<'_>, time: f64, values: &[f64], errors: &[f64], intervals: &[f64], from: f64) {
        let sequence = self.first + self.times.len() as u64;
        self.deviation_extremes.push(sequence, values.iter().enumerate().map(|(at, value)| value - inputs.gain[at] * time - inputs.bias[at]));
        self.times.push_back(time);
        self.values.push_back(values.to_vec());
        self.errors.push_back(errors.to_vec());
        self.intervals.push_back(intervals.to_vec());
        while self.times.len() > 2 && self.times[1] <= from {
            self.times.pop_front();
            self.values.pop_front();
            self.errors.pop_front();
            self.intervals.pop_front();
            self.deviation_extremes.pop(self.first);
            self.first += 1;
        }
    }

    /// Per set of `groups` (the last entry: every state), the least d̂ − e
    /// and the largest d̂ + e over the kept times from the last at or below
    /// `from` (d̂ = V̂ − g t − b on its chords, e each step's bound), the
    /// least and largest d̂ alone, and the least e of a quoting state (a
    /// state that waits has none of its own). None when no kept time is at
    /// or below `from`.
    fn band(&self, inputs: &CalendarInputs<'_>, groups: &[Option<usize>], sets: usize, from: f64) -> Option<Vec<[f64; 5]>> {
        let first = self.times.partition_point(|&kept| kept <= from).checked_sub(1)?;
        let mut bands = vec![[f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY]; sets + 1];
        let deviation = |index: usize, at: usize| self.values[index][at] - inputs.gain[at] * self.times[index] - inputs.bias[at];
        for index in first..self.times.len() {
            for at in 0..groups.len() {
                let here = deviation(index, at);
                // The stretch below this time is on the chord from the time
                // before it, within this time's step bound.
                let (low, high) = if index > first { let before = deviation(index - 1, at); (here.min(before), here.max(before)) } else { (here, here) };
                let error = self.intervals[index][at].max(self.errors[index][at]);
                for set in groups[at].into_iter().chain([sets]) {
                    let band = &mut bands[set];
                    let least = if matches!(inputs.actions[at], CalendarAction::Quote(..)) { band[4].min(error) } else { band[4] };
                    *band = [band[0].min(low - error), band[1].max(high + error), band[2].min(low), band[3].max(high), least];
                }
            }
        }
        Some(bands)
    }

    /// Per state, the range of the deviations of the states `reaches[at]`
    /// over the kept times: the window a cycle of `at` started now reads
    /// (`amplitude`). No range over every state stands in for it (#407 P0 A).
    fn reach_deviation_ranges(&self, reaches: &[Vec<usize>]) -> Vec<f64> {
        self.deviation_extremes.reach_ranges(reaches)
    }

    /// The kept times strictly inside (low, high).
    fn knots_within(&self, low: f64, high: f64) -> impl Iterator<Item = f64> + '_ {
        let from = self.times.partition_point(|&time| time <= low);
        self.times.range(from..).copied().take_while(move |&time| time < high)
    }
}

/// How far a state's deviation d(t′) = V(t′) − g t′ − b can move beyond the
/// range of its deviations at the two calendar times t_i < t′ < t_{i+1}
/// around it, the step Δt = t_{i+1} − t_i (#660 review N1): a state that
/// waits is linear in time (zero); a quoting state's value starts a fresh
/// cycle at t′, which within Δt of elapsed time earns at most its holding
/// reward, pays at most its requests, and moves (ends or fills) with at
/// most the mass `ended + filled_lots` of its truncation at the first node
/// at or above Δt; a moved mass reads a deviation anywhere in the range of
/// the deviations of the states its fills reach over the read window
/// (`deviation_range`, `History::reach_deviation_ranges`), shifted by at
/// most the largest |g|·Δt, and changes its terminal flight by at most one
/// flight's bound.
fn amplitude(
    inputs: &CalendarInputs<'_>, nodes: &[f64], at: usize, step: f64, holding_bound: f64, gain_bound: f64,
    deviation_range: f64,
) -> f64 {
    match &inputs.actions[at] {
        CalendarAction::Wait => 0.0,
        CalendarAction::Quote(cycle, _) => {
            let index = nodes.partition_point(|&node| node < step);
            let Some(node) = cycle.truncated.get(index).or(cycle.truncated.last()) else { return f64::INFINITY };
            let bound = (|| -> Result<f64> {
                let moved = Interval::sum(
                    node.ended
                        .iter()
                        .copied()
                        .map(Interval::point)
                        .chain([Interval::point(node.filled_lots)]),
                )?;
                let held = Interval::point(holding_bound).scale(step)?;
                let requested = Interval::point(inputs.request_weight.abs())
                    .scale(node.requests)?;
                let moved_value = Interval::point(deviation_range)
                    .add(Interval::point(gain_bound).scale(step)?)?
                    .add(Interval::point(per_order(
                        node,
                        inputs.request_weight,
                        inputs.capital_weight,
                        holding_bound,
                    )))?;
                Ok(held.add(requested)?.add(moved.mul(moved_value)?)?.upper)
            })();
            bound.unwrap_or(f64::INFINITY)
        }
    }
}

/// The reads of one state's value over one interval [low, high) of time
/// left (a cycle cell's ends, `quote_value`): the value read V̂ is linear
/// between the kept calendar times (`History::read`), so its deviation
/// d̂ = V̂ − g t is within `residual` of its chord between the interval's
/// ends at every time of the interval (the extremes are at the kept times
/// inside), and the true value within `error` of V̂ (the largest read
/// error over the interval: at its ends, at each kept time inside and at
/// the middle of each piece between them, where a read between kept times
/// carries its interpolation error). With s = t_now − t, the chord is
/// A − β s (`intercept`, `slope`).
struct CellReads {
    intercept: f64,
    slope: f64,
    residual: (f64, f64),
    error: f64,
    points: usize,
}

/// Enclose a difference of calendar times with the shared outward-rounded
/// arithmetic used by the calendar's other temporal bounds.
fn calendar_time_difference(time: f64, earlier: f64) -> Result<Interval> {
    Interval::point(time).sub(Interval::point(earlier))
}

fn cell_reads(
    history: &History, gain: f64, low: f64, high: f64, time: f64,
    funding: &[(f64, FundingCash)], read: &dyn Fn(f64, bool) -> (f64, f64),
) -> CellReads {
    let deviation = |when: f64, value: f64| value - gain * when;
    // An elapsed-time cell (start, end] reads remaining time [low, high).
    // At an interior knot include both limits so Funding jumps enter the
    // residual. At low an exact atom receives the booked settlement.
    let mut reads: Vec<(f64, f64, f64)> = Vec::new();
    let mut push = |when, left_limit| {
        let (value, error) = read(when, left_limit);
        reads.push((when, deviation(when, value), error));
    };
    push(low, false);
    for when in history.knots_within(low, high) {
        if funding.iter().any(|(settlement, _)| *settlement == when) {
            push(when, true);
        }
        push(when, false);
    }
    if high > low {
        push(high, true);
    }
    let (left, right) = (reads[0].1, reads[reads.len() - 1].1);
    let chord_slope = if high > low { (right - left) / (high - low) } else { 0.0 };
    let mut residual = (0.0_f64, 0.0_f64);
    let mut error = 0.0_f64;
    for (index, &(when, deviated, read_error)) in reads.iter().enumerate() {
        let off = deviated - left - chord_slope * (when - low);
        residual = (residual.0.min(off), residual.1.max(off));
        error = error.max(read_error);
        if let Some(&(next, _, _)) = reads.get(index + 1)
            && next > when
        {
            error = error.max(read(when + 0.5 * (next - when), false).1);
        }
    }
    CellReads {
        intercept: gain * time + left + chord_slope * (time - low), slope: gain + chord_slope, residual, error,
        points: 2 * reads.len(),
    }
}

/// The least and largest of Σ_k β_k m_k over the first moments m_k of the
/// successors' masses p_k on a cell [low, high] (`slopes`: (β_k, p_k)):
/// each m_k within p_k·[low, high], their sum within `total` (clamped to
/// what the masses allow). Linear in m, so the extremes take each moment's
/// slack in the order of β (the sum's own range taken only while it helps).
fn moment_range(slopes: &[(f64, f64)], low: f64, high: f64, total: (f64, f64)) -> (f64, f64) {
    let base: f64 = slopes.iter().map(|&(slope, mass)| slope * mass * low).sum();
    let floor: f64 = slopes.iter().map(|&(_, mass)| mass * low).sum();
    let room: f64 = slopes.iter().map(|&(_, mass)| mass * (high - low)).sum();
    let need = (total.0 - floor).clamp(0.0, room);
    let allowed = (total.1 - floor).clamp(need, room);
    let mut order: Vec<(f64, f64)> = slopes.iter().map(|&(slope, mass)| (slope, mass * (high - low))).collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    let extreme = |order: &mut dyn Iterator<Item = &(f64, f64)>, helps: &dyn Fn(f64) -> bool| -> f64 {
        let (mut must, mut may, mut sum) = (need, allowed - need, 0.0);
        for &(slope, slack) in order {
            let taken = slack.min(must);
            must -= taken;
            let extra = if helps(slope) { (slack - taken).min(may) } else { 0.0 };
            may -= extra;
            sum += slope * (taken + extra);
        }
        sum
    };
    (base + extreme(&mut order.iter(), &|slope| slope < 0.0), base + extreme(&mut order.iter().rev(), &|slope| slope > 0.0))
}

/// Whether every published quote's cycle has an end read for all of its
/// mass (no Cancel and no accepted Post left unanswered by its answer law):
/// what a recursion that starts at a settlement needs to read the cycles
/// whole, with no calendar node.
pub(crate) fn whole_cycles(inputs: &CalendarInputs<'_>) -> bool {
    inputs.actions.iter().all(|action| match action {
        CalendarAction::Quote(cycle, _) => cycle.unanswered <= 0.0 && cycle.post.never <= 0.0,
        CalendarAction::Wait => true,
    })
}

/// One quote's cycle as the whole-cycle reads use it at its own state:
/// the state each number of lots filled leads to, and each first row's
/// reward to the end of the cycle there (its profit, requests, margin and
/// the holding reward of every inventory it passes).
struct CycleAt<'a> {
    cycle: &'a ReferenceCycle,
    /// The state of k lots filled, k = 0..=L; None outside the lattice.
    targets: Vec<Option<usize>>,
    rewards: Vec<f64>,
    /// The cycle at the allocation the policy is published at.
    law: Mixed,
}

/// A cycle under one allocation of its acceptance, at its state: the mass
/// and E[σ; that end] of each number of lots filled (the rejected mass
/// with none) and its reward to its end (`kernel::CycleRow`).
#[derive(Clone)]
struct Mixed {
    masses: Vec<f64>,
    /// The rejected mass (in `masses[0]`): its end is not shifted by the
    /// Post's answer delay.
    rejected: f64,
    seconds: Vec<f64>,
    reward: f64,
    flight: super::kernel::FlightSlack,
    flight_fills: Vec<f64>,
    thinned: super::kernel::FlightSlack,
    thinned_fills: Vec<f64>,
}

impl CalendarInputs<'_> {
    fn cycle_reward(&self, profit: f64, requests: f64, capital_seconds: f64) -> Result<f64> {
        OperatingConstraints::score_cash_and_resources(
            profit,
            [requests, capital_seconds],
            [self.request_weight, self.capital_weight],
        )
    }

    /// Terminal disposal after Funding at or before the operating endpoint.
    /// This is also the zero-time read when a cycle ends exactly at that
    /// endpoint, including when the calendar starts from an earlier segment.
    fn terminal_value_at_zero(&self, at: usize) -> f64 {
        self.terminal[at] + self.terminal_funding(self.lots[at])
    }

    fn terminal_funding(&self, lots: i64) -> f64 {
        self.funding.iter()
            .filter(|(time, _)| *time <= 0.0)
            .map(|(_, cash)| cash.at(lots))
            .sum()
    }
}

impl<'a> CycleAt<'a> {
    fn of(
        inputs: &CalendarInputs<'_>, cycle: &'a ReferenceCycle, allocation: &CycleAllocation, at: usize,
        index_of: &dyn Fn(i64) -> Option<usize>,
    ) -> Result<Self> {
        let width = cycle.rows.first().map_or(0, |row| row.ended.len());
        if width < 2 || cycle.rows.iter().any(|row| {
            row.ended.len() != width || row.ended_seconds.len() != width || row.holding.len() != width
                || row.flight_fills.len() != width || row.thinned_fills.len() != width
        }) {
            return Err("Unknown: a published quote's cycle has no joint law of its end and its fills".into());
        }
        let side = i64::from(cycle.side);
        let targets: Vec<Option<usize>> = (0..width).map(|k| index_of(inputs.lots[at] + side * k as i64)).collect();
        let mut rewards = Vec::with_capacity(cycle.rows.len());
        // A unit response has no reward: the cycles' own money cancels in it.
        let paid = if unit_response(inputs) { 0.0 } else { 1.0 };
        for row in &cycle.rows {
            let mut reward = inputs.cycle_reward(row.profit, row.requests, row.capital_seconds)?;
            for k in 0..width {
                if row.holding[k] != 0.0 || row.ended[k] != 0.0 {
                    let to = targets[k].ok_or("Unknown: a cycle's fills leave the calendar lattice")?;
                    reward += inputs.holding[to] * row.holding[k];
                }
            }
            rewards.push(paid * reward);
        }
        let published = cycle.law(allocation)?;
        let mut reward = inputs.cycle_reward(published.profit, published.requests, published.capital_seconds)?
            + inputs.holding[at] * published.rejected_seconds;
        for k in 0..width {
            if published.holding[k] != 0.0 {
                reward += inputs.holding[targets[k].ok_or("Unknown: a cycle's fills leave the calendar lattice")?] * published.holding[k];
            }
        }
        let reward = paid * reward;
        let (mut masses, mut seconds) = (published.ended, published.ended_seconds);
        masses[0] += published.rejected;
        seconds[0] += published.rejected_seconds;
        Ok(Self {
            cycle, targets, rewards,
            law: Mixed {
                masses, rejected: published.rejected, seconds, reward,
                flight: published.flight, flight_fills: published.flight_fills,
                thinned: published.thinned, thinned_fills: published.thinned_fills,
            },
        })
    }
}

/// One state's value over a cycle's read window below a time t, as a
/// function of the age a = t − τ ∈ [0, `span`]: the deviation
/// d̃(a) = Ṽ(t − a) − g·(t − a) of the published piecewise-linear value Ṽ
/// from its gain line, a settlement inside the window carried to every
/// time below it on the state's own inventory (Ṽ is then continuous across
/// it: what a cycle that ends below the settlement was paid at it, but for
/// its fills after it, `Evaluated`). A mass that ends in the window with
/// mean age μ reads E[d̃] within [`lower`(μ), `upper`(μ)], the convex and
/// the concave hull of d̃'s knots: the exact range over every law on
/// [0, span] with that mean (#407 P0 A: each successor read by its own mass
/// and first moment; no law of the ends inside the window is assumed).
struct WindowRead {
    /// The knots (age, d̃), ascending in age from zero.
    points: Vec<(f64, f64)>,
    lower: Vec<(f64, f64)>,
    upper: Vec<(f64, f64)>,
    span: f64,
    /// d̃(0) and the chord's slope per second of age over the window.
    front: f64,
    chord: f64,
    /// The largest distance of d̃ from that chord.
    envelope: f64,
    /// The least and largest slope of Ṽ per second left, over the window.
    slopes: (f64, f64),
    /// The largest |slope change| of Ṽ at a knot inside the window, times
    /// the most knots any stretch of ages one step long holds: a kink at
    /// age a turns the slope of a cycle's read, as the time moves through
    /// the step, by its size times the mass that ends at the ages (a, a +
    /// step); those stretches overlap at most that many times, so the
    /// masses sum to at most it.
    kink: f64,
    /// The range of d̃ over the window.
    spread: f64,
    /// The bound on the published value's error over the window below the
    /// step being computed.
    error: f64,
}

/// The value at `x` of the piecewise-linear function through `hull`
/// (ascending in its first coordinate), held at its ends.
fn hull_at(hull: &[(f64, f64)], x: f64) -> f64 {
    let at = hull.partition_point(|&(age, _)| age <= x);
    match (at.checked_sub(1).map(|below| hull[below]), hull.get(at)) {
        (Some((low, value)), Some(&(high, next))) => value + (next - value) * (x - low) / (high - low),
        (Some((_, value)), None) | (None, Some(&(_, value))) => value,
        (None, None) => 0.0,
    }
}

/// The convex (`sign` = 1) or concave (−1) hull of `points`, ascending in
/// age with distinct ages: the vertices of its graph.
fn hull_of(points: &[(f64, f64)], sign: f64) -> Vec<(f64, f64)> {
    let mut hull: Vec<(f64, f64)> = Vec::with_capacity(points.len());
    for &point in points {
        while hull.len() >= 2 {
            let (a, b) = (hull[hull.len() - 2], hull[hull.len() - 1]);
            // b lies on or beyond the chord a → point: not a vertex.
            if sign * ((b.1 - a.1) * (point.0 - a.0) - (point.1 - a.1) * (b.0 - a.0)) >= 0.0 {
                hull.pop();
            } else {
                break;
            }
        }
        hull.push(point);
    }
    hull
}

impl WindowRead {
    /// From the window's knots (age, d̃), ascending in age from 0; `step`
    /// the step being computed.
    fn of(points: &[(f64, f64)], gain: f64, error: f64, step: f64) -> Self {
        let (first, last) = (points[0], points[points.len() - 1]);
        let span = last.0;
        let chord = if span > 0.0 { (last.1 - first.1) / span } else { 0.0 };
        let mut envelope = 0.0_f64;
        // Slopes per second left: τ = t − a.
        let (mut least, mut largest, mut kink, mut before) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64, None::<f64>);
        for pair in points.windows(2) {
            let slope = gain + (pair[0].1 - pair[1].1) / (pair[1].0 - pair[0].0);
            least = least.min(slope);
            largest = largest.max(slope);
            if let Some(before) = before {
                kink = kink.max((slope - before).abs());
            }
            before = Some(slope);
        }
        // The most interior knots within any stretch of ages `step` long.
        let (mut crowd, mut from) = (1usize, 1usize);
        for index in 1..points.len().saturating_sub(1) {
            while points[index].0 - points[from].0 > step {
                from += 1;
            }
            crowd = crowd.max(index - from + 1);
        }
        let (mut lowest, mut highest) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(age, value) in points {
            envelope = envelope.max((value - first.1 - chord * age).abs());
            lowest = lowest.min(value);
            highest = highest.max(value);
        }
        if before.is_none() {
            (least, largest) = (gain, gain);
        }
        Self {
            points: points.to_vec(), lower: hull_of(points, 1.0), upper: hull_of(points, -1.0), span, front: first.1, chord, envelope,
            slopes: (least, largest), kink: kink * crowd as f64, spread: highest - lowest, error,
        }
    }

    /// (middle, half width) of E[d̃] for a mass of mean age `mean`.
    fn read(&self, mean: f64) -> (f64, f64) {
        let mean = mean.clamp(0.0, self.span);
        let (low, high) = (hull_at(&self.lower, mean), hull_at(&self.upper, mean));
        (0.5 * (low + high), 0.5 * (high - low).max(0.0))
    }

    /// inside it, both hulls being piecewise linear).
    fn range_over(&self, from: f64, to: f64) -> (f64, f64) {
        let (from, to) = (from.clamp(0.0, self.span), to.clamp(0.0, self.span));
        let inside = |hull: &[(f64, f64)], start: f64, pick: fn(f64, f64) -> f64| hull.iter()
            .filter(|&&(age, _)| from < age && age < to).fold(start, |best, &(_, value)| pick(best, value));
        let low = inside(&self.lower, hull_at(&self.lower, from).min(hull_at(&self.lower, to)), f64::min);
        let high = inside(&self.upper, hull_at(&self.upper, from).max(hull_at(&self.upper, to)), f64::max);
        (low, high)
    }
}

/// The sources of a whole-cycle value's local residual ρ (`Evaluated`),
/// each an upper bound.
const QUADRATURE: usize = 0;
const ALLOCATION: usize = 1;
const POST_DELAY: usize = 2;
const TAIL: usize = 3;
const SETTLEMENT: usize = 4;
const INTERPOLATION: usize = 5;
const PREDICTOR: usize = 6;
const ROUNDING: usize = 7;
const CANCEL_STEPS: usize = 8;
const CANCEL_MONEY: usize = 9;
const CANCEL_SECONDS: usize = 10;
const EXECUTION_FEES: usize = 11;
const SOURCES: usize = 12;
pub(crate) const SOURCE_NAMES: [&str; SOURCES] = [
    "quadrature (the ends inside the read window, by their mass and mean)",
    "the ranking of the rows against waiting", "the Post's answer delay", "the cycle's tail past the read window",
    "fills after a settlement inside the cycle", "interpolation inside the step", "the step's predictor", "rounding",
    "the Cancel answer law's published steps: the fills they may move", "their money", "their seconds",
    "Maker execution partition and fee rounding",
];

/// One quote's cycle valued at one time left t (the whole cycle read:
/// no authorization end inside its window, #407 P0 A):
///   V_i(t) = inf over the joint laws of acceptance and rows of
///            B + Σ_k ∫ V_k(t − s_P − σ) K_ik(dσ),
/// each successor k by its own mass p_k and first moment m_k of σ, its value
/// read on its window (`WindowRead`): on V_k = g_k τ + d̃_k the gain part is
/// g_k (t p_k − m_k) exactly, the rest p_k E[d̃_k] within the hull at the
/// mean age m_k/p_k. `masses` are the p_k (the rejected mass with k = 0),
/// `means` those mean ages; `sources` the local residual by source.
struct Evaluated {
    value: f64,
    masses: Vec<f64>,
    means: Vec<f64>,
    sources: [f64; SOURCES],
    /// The statistical part of the local residual (not in `sources`, not in
    /// the error system: R3 §4, §11, not a NumericalError): the answer
    /// laws' resolution (`kernel::ReferenceCycle::cancel_resolution`,
    /// `kernel::PostDelay::widened`) times the same variations as their
    /// thinning's numerical part.
    statistical: f64,
}

/// What the evaluation of a cycle compares: its own value, or its
/// advantage over waiting at its state through the same clock
/// (`CalendarOutput::advantages`).
#[derive(Clone, Copy, PartialEq)]
enum Against {
    Nothing,
    Waiting,
}

/// `Evaluated` for the quoting state `at` at `time`, reading every state's
/// window from `reads`. `settled`: the settlements inside the window as
/// (elapsed time since the cycle's Post, cash per long lot).
#[allow(clippy::too_many_arguments)]
fn evaluate_cycle(
    inputs: &CalendarInputs<'_>, held: &CycleAt<'_>, at: usize, time: f64, reads: &[Option<WindowRead>],
    settled: &[(f64, &FundingCash)], range: f64, slope_bound: f64, against: Against, work: &mut dyn SolverWork,
) -> Result<Evaluated> {
    let cycle = held.cycle;
    let width = held.targets.len();
    let rows = cycle.rows.len();
    work.charge(4 * width)?;
    let own = reads[at].as_ref().ok_or("calendar lost a state's read window")?;
    let waiting = against == Against::Waiting;
    // Per successor: its value at the front of its window and its chord's
    // slope per second of age, for the rows' ranking; against waiting, less
    // the state's own (the same time, the same clock).
    let mut fronts = vec![0.0; width];
    let mut declines = vec![0.0; width];
    let (mut least_slope, mut largest_slope, mut envelope) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64);
    for k in 0..width {
        let Some(to) = held.targets[k] else { continue };
        let read = reads[to].as_ref().ok_or("calendar lost a state's read window")?;
        fronts[k] = inputs.gain[to] * time + read.front;
        declines[k] = inputs.gain[to] - read.chord;
        if waiting {
            fronts[k] -= inputs.gain[at] * time + own.front;
            declines[k] -= inputs.gain[at] - own.chord;
        }
    }
    let capital_rate = inputs.cycle_reward(0.0, 0.0, cycle.rejection.margin)?;
    let request_cost = inputs.cycle_reward(0.0, 1.0, 0.0)?;
    let per_second_own = inputs.holding[at] + capital_rate;
    // The policy's value is its cycle at the allocation it is published at;
    // its advantage over waiting is the infimum over the joint laws of its
    // acceptance and its rows (final design §6/§7), ranked on the chords.
    let ranked;
    let law: &Mixed = match against {
        Against::Nothing => &held.law,
        Against::Waiting => {
            work.charge(rows.saturating_mul(2 * width + 4))?;
            let mut accepted = Vec::with_capacity(rows);
            for (row, &reward) in cycle.rows.iter().zip(&held.rewards) {
                let mut total = reward;
                let mut seconds = 0.0;
                for k in 0..width {
                    if row.ended[k] != 0.0 {
                        total += row.ended[k] * fronts[k] - declines[k] * row.ended_seconds[k];
                        seconds += row.ended_seconds[k];
                    }
                }
                accepted.push((0.0, total - inputs.holding[at] * seconds));
            }
            // A rejection: one request and the quote's margin until its
            // receipt, back at the state: the value and the holding cancel.
            let allocation = cycle.worst(&accepted, (0.0, request_cost), capital_rate, 0.0, work)?;
            let mut masses = vec![0.0; width];
            let mut seconds = vec![0.0; width];
            let mut reward = 0.0;
            let mut flight = super::kernel::FlightSlack::default();
            let mut flight_fills = vec![0.0; width];
            let mut thinned = super::kernel::FlightSlack::default();
            let mut thinned_fills = vec![0.0; width];
            for ((row, &mass), &row_reward) in cycle.rows.iter().zip(&allocation.accepted).zip(&held.rewards) {
                if mass == 0.0 {
                    continue;
                }
                reward += mass * row_reward;
                flight.seconds += mass * row.flight.seconds;
                flight.money += mass * row.flight.money;
                thinned.seconds += mass * row.thinned.seconds;
                thinned.money += mass * row.thinned.money;
                for k in 0..width {
                    flight_fills[k] += mass * row.flight_fills[k];
                    thinned_fills[k] += mass * row.thinned_fills[k];
                    masses[k] += mass * row.ended[k];
                    seconds[k] += mass * row.ended_seconds[k];
                }
            }
            masses[0] += allocation.rejected;
            seconds[0] += allocation.rejected_seconds;
            reward += request_cost * allocation.rejected + per_second_own * allocation.rejected_seconds;
            ranked = Mixed { masses, rejected: allocation.rejected, seconds, reward, flight, flight_fills, thinned, thinned_fills };
            &ranked
        }
    };
    let (mut masses, seconds, reward) = (law.masses.clone(), &law.seconds, law.reward);
    // The fills the Cancel answer law's steps may move (`kernel::CycleRow::
    // flight_fills`): one lot between adjacent successors at each number of
    // lots filled, whose values over the window differ by at most the
    // distance of their fronts, each one's range over the window and their
    // gains' difference over its span.
    let mut moved_fills = 0.0;
    let mut thinned_moved_fills = 0.0;
    let mut holding_bound = inputs.holding[at].abs();
    for k in 0..width {
        let Some(to) = held.targets[k] else { continue };
        holding_bound = holding_bound.max(inputs.holding[to].abs());
        if k == 0 || (law.flight_fills[k] == 0.0 && law.thinned_fills[k] == 0.0) {
            continue;
        }
        let (Some(before), Some(read)) = (held.targets[k - 1], reads[to].as_ref()) else { continue };
        let Some(before_read) = reads[before].as_ref() else { continue };
        let variation = (fronts[k] - fronts[k - 1]).abs() + read.spread + before_read.spread
            + (inputs.gain[to] - inputs.gain[before]).abs() * read.span
            + if waiting { 2.0 * own.spread } else { 0.0 };
        moved_fills += law.flight_fills[k] * variation;
        thinned_moved_fills += law.thinned_fills[k] * variation;
    }
    // The masses are one law: each a sum of rows × lots products of table
    // differences (`reward::branch_mass_tolerance` per term); what rounding
    // leaves goes to the unfilled end.
    let total: f64 = masses.iter().sum();
    let terms = rows.saturating_mul(width).saturating_mul(width + 4).saturating_mul(4);
    if !((total - 1.0).abs() <= super::reward::branch_mass_tolerance(terms)) {
        return Err(format!("Unknown: a published quote's cycle is not one law (mass {total})"));
    }
    masses[0] += 1.0 - total;
    let mut sources = [0.0; SOURCES];
    let mut value = reward;
    let mut means = vec![0.0; width];
    let (mut duration, mut fills) = (0.0, 0.0);
    // The Post's answer delay s_P (`kernel::PostDelay`) shifts the reads of
    // the accepted orders' ends s_P further back. The kernel publishes only
    // the partial expectation E[s_P; accepted] within [s_low, s_high] and
    // the delay's last step, whatever the dependence of s_P on the cycle's
    // end and fills: so each successor's mean shift c_k is only known to
    // lie in [0, min(s_high / p_k, last)] (p_k c_k ≤ E[s_P; accepted] ≤
    // s_high; a rejected or an unshifted mass has c_k = 0). Each mass's read
    // over mean ages [μ, μ + that] (`WindowRead::range_over`), less its read
    // at μ already counted, and the line's g·c_k over it. Read directly, not
    // as a slope times s_P: a slope over a short step is not the change over
    // s_P, and extrapolating it made the values diverge on short steps.
    let (early, late) = cycle.post.seconds;
    // The value is read at the point the long-run reference books (`inventory`
    // `cycle_law`: E[s_P; accepted] at its midpoint, on the accepted ends in
    // proportion to their mass, none on the rejected), so that g t + b solves
    // these cycles; its error is that point's distance from either end of
    // each successor's range.
    let accepted = (1.0 - law.rejected).max(0.0);
    let per_accepted = if accepted > 0.0 { 0.5 * (early + late) / accepted } else { 0.0 };
    let mut shift_point = 0.0_f64;
    let (mut shift_low, mut shift_high) = (0.0_f64, 0.0_f64);
    // The same reads over the interval widened by the evidence's resolution
    // (`PostDelay::widened`): what they add is statistical.
    let widened = cycle.post.widened;
    let (wide_early, wide_late) = ((early - widened).max(0.0), late + widened);
    let (mut wide_low, mut wide_high) = (0.0_f64, 0.0_f64);
    for k in 0..width {
        if !(masses[k] > 0.0) {
            masses[k] = 0.0;
            continue;
        }
        let to = held.targets[k].ok_or("Unknown: a cycle's fills leave the calendar lattice")?;
        let read = reads[to].as_ref().ok_or("calendar lost a state's read window")?;
        let mean = seconds[k] / masses[k];
        means[k] = mean;
        duration += seconds[k];
        fills += k as f64 * masses[k];
        let (middle, half) = read.read(mean);
        value += inputs.gain[to] * (time * masses[k] - seconds[k]) + masses[k] * middle;
        let accepted_share = if k == 0 { ((masses[0] - law.rejected) / masses[0]).clamp(0.0, 1.0) } else { 1.0 };
        let point = per_accepted * accepted_share;
        for (pass, (late, low_total, high_total)) in [(late, &mut shift_low, &mut shift_high), (wide_late, &mut wide_low, &mut wide_high)].into_iter().enumerate() {
            let reach = (late / masses[k]).min(cycle.post.last.max(late)).max(point);
            let (low, high) = read.range_over(mean, mean + reach);
            let line = [0.0, -inputs.gain[to] * reach];
            let (mut least, mut largest) = (low - middle + line[0].min(line[1]), high - middle + line[0].max(line[1]));
            let mut at_point = read.read(mean + point).0 - middle - inputs.gain[to] * point;
            if waiting {
                // The state's own read at the same times, subtracted.
                let (own_middle, _) = own.read(mean);
                let (own_low, own_high) = own.range_over(mean, mean + reach);
                let own_line = [0.0, -inputs.gain[at] * reach];
                least -= own_high - own_middle + own_line[0].max(own_line[1]);
                largest -= own_low - own_middle + own_line[0].min(own_line[1]);
                at_point -= own.read(mean + point).0 - own_middle - inputs.gain[at] * point;
            }
            *low_total += masses[k] * least.min(at_point);
            *high_total += masses[k] * largest.max(at_point);
            if pass == 0 {
                shift_point += masses[k] * at_point;
            }
        }
        sources[QUADRATURE] += masses[k] * half;
        if waiting && to != at {
            let (own_middle, own_half) = own.read(mean);
            value -= inputs.gain[at] * (time * masses[k] - seconds[k]) + masses[k] * own_middle;
            sources[QUADRATURE] += masses[k] * own_half;
        } else if waiting {
            // The same state read at the same times: nothing to compare.
            value -= inputs.gain[to] * (time * masses[k] - seconds[k]) + masses[k] * middle;
            sources[QUADRATURE] -= masses[k] * half;
        }
        let (low, high) = if waiting { (read.slopes.0 - own.slopes.1, read.slopes.1 - own.slopes.0) } else { read.slopes };
        least_slope = least_slope.min(low);
        largest_slope = largest_slope.max(high);
        envelope = envelope.max(read.envelope + if waiting { own.envelope } else { 0.0 });
    }
    if waiting {
        value -= inputs.holding[at] * duration;
    }
    // Against waiting the rows were ranked on the chords: the allocation
    // chosen is within the chords' distance from the hulls of the least,
    // over the mass the support lets it move (twice the largest rejected
    // share).
    sources[ALLOCATION] = if waiting { 4.0 * cycle.rejection.share.upper * envelope } else { 0.0 };
    // The Post's answer delay s_P (`kernel::PostDelay`): the reads above,
    // each successor within its own shift's range; and the state's
    // inventory and the quote's margin are held s_P longer for an accepted
    // order, E[s_P; accepted] within [s_low, s_high] (against waiting the
    // holding cancels).
    let held_rate = if waiting { capital_rate } else { per_second_own };
    let (held_low, held_high) = if held_rate >= 0.0 { (held_rate * early, held_rate * late) } else { (held_rate * late, held_rate * early) };
    value += 0.5 * (held_low + held_high) + shift_point;
    sources[POST_DELAY] = 0.5 * (held_high - held_low) + (shift_point - shift_low).max(shift_high - shift_point);
    // The statistical widening: the same over [s_low − w, s_high + w], less
    // the numerical interval's own.
    let (wide_held_low, wide_held_high) = if held_rate >= 0.0 { (held_rate * wide_early, held_rate * wide_late) } else { (held_rate * wide_late, held_rate * wide_early) };
    let mut statistical = (0.5 * (wide_held_high - wide_held_low) + (shift_point - wide_low).max(wide_high - shift_point) - sources[POST_DELAY]).max(0.0);
    // The cycle's tail past the read window (`CycleWindow`): its mass reads
    // a value outside the window's hull, within `range` (the deviations its
    // fills reach over every time computed, and how far their error bounds
    // ever stood above the window's, which the masses already read); the
    // read lies further back by the tail's seconds at the steepest slope;
    // what has no end read is anywhere over the horizon.
    let window = &inputs.window;
    // The mass a read window leaves outside it. The tail is of σ from the
    // order's entry, a read's age is σ + s_P: a window that spans W past
    // the Post's last delay leaves the tail at W; a shorter one (its span
    // cut by the operating end or the start) the tail at its span less
    // that delay (`CycleWindow::tail_at`). W × that covers the ends' time
    // past the span too (∫_s^W tail ≤ (W − s) tail(s)).
    let (covered, short) = match reads[at].as_ref() {
        Some(read) => {
            let reached = read.span - cycle.post.last;
            if reached + 1e-9 * window.seconds >= window.seconds {
                (window.mass, false)
            } else {
                (window.tail_at(reached.max(0.0)).max(window.mass), true)
            }
        }
        None => (1.0, true),
    };
    sources[TAIL] = covered * range + 2.0 * slope_bound * (window.beyond_seconds + window.seconds * covered)
        + window.unresolved * (range + slope_bound * time);
    // A window cut short by the operating end: the mass past it is the
    // cycles that run into the end, whose orders still in the book there
    // are closed through their terminal flight, priced per order as the
    // cut cycles price the same event (`per_order` at the last truncation
    // node, `quote_value`).
    if short && inputs.start.is_none() {
        let last = cycle.truncated.last()
            .ok_or("Unknown: a whole cycle read near the operating end has no truncation to price its orders in flight there")?;
        sources[TAIL] += covered * per_order(last, inputs.request_weight, inputs.capital_weight, holding_bound);
    }
    // A settlement u seconds into the cycle is paid on the inventory held
    // then; the reads carry it on the inventory the cycle ends at, so the
    // fills after the settlement are paid for too: at u = 0 every fill,
    // inside the window any part of them, past it those of the tail.
    // The settlement happens up to `funding_window` earlier than its latest
    // time, so u lies within [u − w, u]: the fills' range over both ends.
    let paid_range = |elapsed: f64| {
        if elapsed <= 0.0 {
            return (fills, fills);
        }
        // The length tail is measured from entry. An accepted Post can
        // spend part of the elapsed time waiting to enter. A cycle ending
        // at the settlement may still owe cash on its pre-fill inventory,
        // so use the tail's left limit at a coincident time.
        let entry_age = (elapsed - cycle.post.last).max(0.0);
        let tail = window.tail_at(entry_age.next_down());
        (0.0, fills.min((width - 1) as f64 * tail))
    };
    for &(elapsed, cash) in settled {
        if let FundingCash::Conditional(_) = cash {
            let q = inputs.lots[at];
            let side = i64::from(cycle.side);
            if elapsed == 0.0 {
                for (k, mass) in masses.iter().enumerate() {
                    value += mass * (cash.at(q) - cash.at(q + side * k as i64));
                }
            } else {
                // Whole-cycle reads lack the conditional in-cycle inventory
                // at this settlement. Bound the unearned cash by the
                // adjacent cash change times the possibly unpaid fills.
                sources[SETTLEMENT] += cash.max_step(q, side, width)
                    * paid_range(elapsed - inputs.funding_window).1;
            }
            continue;
        }
        let FundingCash::Linear(cash) = cash else { unreachable!() };
        let (late, early) = (paid_range(elapsed), paid_range(elapsed - inputs.funding_window));
        let (low, high) = (late.0.min(early.0), late.1.max(early.1));
        let paid = -cash * f64::from(cycle.side);
        value += paid * 0.5 * (low + high);
        sources[SETTLEMENT] += paid.abs() * 0.5 * (high - low);
    }
    // The kernel publishes absolute moment bounds for numerical thinning.
    // Statistical resolution still uses the first-order flight variations.
    let steepest = least_slope.abs().max(largest_slope.abs());
    let seconds_weight = steepest + holding_bound + inputs.capital_weight.abs() * cycle.rejection.margin;
    let seconds_variation = law.flight.seconds * seconds_weight;
    sources[CANCEL_STEPS] = thinned_moved_fills;
    sources[CANCEL_MONEY] = if unit_response(inputs) { 0.0 } else { law.thinned.money };
    sources[EXECUTION_FEES] = if unit_response(inputs) { 0.0 } else { fills * cycle.split_fee_width };
    sources[CANCEL_SECONDS] = law.thinned.seconds * seconds_weight;
    statistical += cycle.cancel_resolution * (moved_fills + law.flight.money + seconds_variation);
    sources[ROUNDING] = 8.0 * f64::EPSILON * (value.abs() + fronts.iter().zip(&masses).map(|(front, mass)| (front * mass).abs()).sum::<f64>()
        + inputs.gain.iter().fold(0.0_f64, |largest, gain| largest.max(gain.abs())) * duration);
    Ok(Evaluated { value, masses, means, sources, statistical })
}

/// ρ_far = R[L] per state (`CalendarOutput::residuals`): one whole-cycle
/// evaluation of the line L = g t + b itself, every read window flat at
/// the state's bias, at a time no cycle reaches the operating end from;
/// the bound is that evaluation's distance from the line (its actual
/// defect: the calendar's cycles against the ones g and b solve) and its
/// local residual, as published and without the Cancel answer law's
/// published steps. Zero for a state that waits.
pub(crate) fn line_residuals(inputs: &CalendarInputs<'_>, time: f64, work: &mut dyn SolverWork) -> Result<[Vec<f64>; 3]> {
    let count = inputs.lots.len();
    let first = *inputs.lots.first().ok_or("empty calendar lattice")?;
    let index_of = |lots: i64| usize::try_from(lots - first).ok().filter(|&at| at < count);
    let gain_bound = inputs.gain.iter().fold(0.0_f64, |largest, gain| largest.max(gain.abs()));
    let mut residuals = [vec![0.0; count], vec![0.0; count], vec![0.0; count]];
    let mut held: Vec<Option<CycleAt<'_>>> = Vec::with_capacity(count);
    let mut post_last = 0.0_f64;
    for at in 0..count {
        held.push(match &inputs.actions[at] {
            CalendarAction::Wait => None,
            CalendarAction::Quote(cycle, allocation) => {
                post_last = post_last.max(cycle.post.last);
                Some(CycleAt::of(inputs, cycle, allocation, at, &index_of)?)
            }
        });
    }
    let span = inputs.window.seconds + post_last;
    let time = time.max(span);
    let reads: Vec<Option<WindowRead>> = (0..count)
        .map(|to| Some(WindowRead::of(&[(0.0, inputs.bias[to]), (span, inputs.bias[to])], inputs.gain[to], 0.0, span))).collect();
    for at in 0..count {
        let Some(cycle) = held[at].as_ref() else { continue };
        work.charge(cycle.targets.len().saturating_mul(4).max(1))?;
        let line = evaluate_cycle(inputs, cycle, at, time, &reads, &[], 0.0, gain_bound, Against::Nothing, work)?;
        let defect = (line.value - inputs.gain[at] * time - inputs.bias[at]).abs();
        let total: f64 = line.sources.iter().sum();
        residuals[0][at] = defect + total;
        residuals[1][at] = defect + (total - line.sources[CANCEL_STEPS] - line.sources[CANCEL_MONEY] - line.sources[CANCEL_SECONDS]).max(0.0);
        residuals[2][at] = line.statistical;
    }
    Ok(residuals)
}

/// One state's error bound below a time t by the age a = t − τ: x over the
/// step being computed (a < `taken`, unknown), and beyond it the bounds of
/// the steps already computed (and of the start, below it), a step
/// function of a held as the vertices of its least concave majorant
/// (`hull`, from a = `taken`). A mass whose ends have a mean age μ reads
/// E[the bound] ≤ the least concave majorant of the whole function at μ
/// (Jensen): no law of the ends' ages is assumed, and a bound that grows
/// with the time left at a steady rate is read exactly at the mean, so the
/// errors grow by their residual per mean cycle, as the renewal equation's.
/// The whole majorant is the largest of: x up to `taken`; the known part's
/// own; the tangent to it from the far end of the step's stretch (taken,
/// x), up to where it touches; and the tangent from its near end (0, x),
/// where the known bounds stand above x (`Tangents`).
struct ErrorRead {
    taken: f64,
    hull: Vec<(f64, f64)>,
    /// The largest known bound.
    top: f64,
    /// What the majorant held is lifted by: vertices a rounding above
    /// their neighbours' chord are left out.
    lift: f64,
}

/// The two tangents of an `ErrorRead` from the step's stretch at one x:
/// each its slope per second of age and the age at which it touches.
#[derive(Clone, Copy, Default)]
struct Tangents {
    far: (f64, f64),
    near: (f64, f64),
}

impl ErrorRead {
    /// From the known pieces (age from, age to, bound), ascending in age
    /// from `taken`, adjacent.
    fn of(taken: f64, pieces: &[(f64, f64, f64)]) -> Self {
        let mut points: Vec<(f64, f64)> = Vec::with_capacity(pieces.len() + 1);
        let mut top = 0.0_f64;
        for (index, &(from, to, bound)) in pieces.iter().enumerate() {
            if !(to > from) {
                continue;
            }
            top = top.max(bound);
            // A vertex per boundary, at the larger of the two bounds there.
            let before = index.checked_sub(1).map_or(bound, |before| pieces[before].2.max(bound));
            match points.last_mut() {
                Some(last) if last.0 >= from => last.1 = last.1.max(before),
                _ => points.push((from, before)),
            }
            points.push((to, bound));
        }
        // The least concave majorant's vertices, those a rounding above the
        // chord of the vertices kept around them left out.
        let slack = 64.0 * f64::EPSILON * top;
        let mut hull: Vec<(f64, f64)> = Vec::with_capacity(points.len().min(8));
        let mut left_out = 0usize;
        for &point in &points {
            while hull.len() >= 2 {
                let (a, b) = (hull[hull.len() - 2], hull[hull.len() - 1]);
                let chord = a.1 + (point.1 - a.1) * (b.0 - a.0) / (point.0 - a.0);
                if b.1 <= chord + slack {
                    hull.pop();
                    left_out += 1;
                } else {
                    break;
                }
            }
            hull.push(point);
        }
        // Each vertex left out stood at most `slack` above a chord that a
        // later one may lower again by as much.
        Self { taken, hull, top, lift: slack * (left_out + 1) as f64 }
    }

    /// The tangent from (`from`, x) to the known part: the vertices form a
    /// concave chain, so the chords' slopes from a point before them rise
    /// to the tangent and fall after it (bisection). (slope, age touched);
    /// with no vertex past `from`, (0, `from`).
    fn tangent(&self, from: f64, x: f64) -> (f64, f64) {
        let first = self.hull.partition_point(|&(age, _)| age <= from);
        if first >= self.hull.len() {
            return (0.0, from);
        }
        let slope = |index: usize| (self.hull[index].1 - x) / (self.hull[index].0 - from);
        let (mut low, mut high) = (first, self.hull.len() - 1);
        while low < high {
            let middle = (low + high) / 2;
            if slope(middle) < slope(middle + 1) { low = middle + 1 } else { high = middle }
        }
        (slope(low), self.hull[low].0)
    }

    fn tangents(&self, x: f64) -> Tangents {
        Tangents { far: self.tangent(self.taken, x), near: self.tangent(0.0, x) }
    }

    /// The known part's own majorant at `mean` ≥ `taken` and its slope to
    /// the right there (held past its last vertex).
    fn known(&self, mean: f64) -> (f64, f64) {
        let at = self.hull.partition_point(|&(age, _)| age <= mean);
        match (at.checked_sub(1).map(|below| self.hull[below]), self.hull.get(at)) {
            (Some((low, value)), Some(&(high, next))) => {
                let slope = (next - value) / (high - low);
                (value + slope * (mean - low), slope)
            }
            (Some((_, value)), None) | (None, Some(&(_, value))) => (value, 0.0),
            (None, None) => (0.0, 0.0),
        }
    }

    /// The most a read of a mean age at or above `low` grows per unit of x:
    /// the step's weight in the chord to the farthest vertex.
    fn weight(&self, low: f64) -> f64 {
        match self.hull.last() {
            None => 1.0,
            _ if low <= self.taken => 1.0,
            Some(&(far, _)) if far > low => (1.0 - (low - self.taken) / (far - self.taken)).clamp(0.0, 1.0),
            Some(_) => 0.0,
        }
    }
}

/// One successor of a quoting state in the step's error system: its
/// state, its mass, the least and largest mean age of its ends inside the
/// window, the known majorant and its slope at the least (`ErrorRead::
/// known`), and the most its read grows per unit of the successor's x.
#[derive(Clone, Copy)]
struct ErrorEdge {
    to: usize,
    mass: f64,
    low: f64,
    high: f64,
    known: (f64, f64),
    weight: f64,
}

impl ErrorEdge {
    /// The bound the mass reads (the majorant over the mean ages in
    /// [low, high]: concave, so within its value at `low` and its slope to
    /// the right there over the stretch), the successor's own bound `x`
    /// and its tangents there. A mean age that may lie inside the step's
    /// own stretch reads the larger of x and every known bound.
    fn read(&self, read: Option<&ErrorRead>, x: f64, tangents: &Tangents) -> f64 {
        let Some(read) = read else { return x };
        if self.low <= read.taken || read.hull.is_empty() {
            return x.max(read.top) + read.lift;
        }
        let (mut value, mut slope) = self.known;
        if self.low <= tangents.far.1 {
            let chord = x + tangents.far.0 * (self.low - read.taken);
            if chord > value {
                (value, slope) = (chord, tangents.far.0);
            }
        }
        if self.low <= tangents.near.1 {
            let chord = x + tangents.near.0 * self.low;
            if chord > value {
                (value, slope) = (chord, tangents.near.0);
            }
        }
        value + slope.max(0.0) * (self.high - self.low) + read.lift
    }
}

/// The whole-step error uses a CDF, whereas the implicit value solve
/// uses the integral of that CDF against the endpoint ramp. An end below
/// the step reads at most `past`. Only the two disjoint inside masses
/// can read an error exceeding that level.
#[derive(Clone, Copy)]
struct StepErrorRead<'a> {
    past: f64,
    accepted: f64,
    rejected: f64,
    targets: &'a [Option<usize>],
}

impl StepErrorRead<'_> {
    fn largest(self, values: &[f64]) -> f64 {
        self.targets.iter().flatten().map(|&to| values[to]).fold(0.0_f64, f64::max)
    }

    fn upper(self, own: f64, largest: f64) -> Result<Interval> {
        let past = Interval::point(self.past);
        let excess = |value: f64| -> Result<Interval> {
            Ok(Interval::point(value).sub(past)?.max(Interval::point(0.0)))
        };
        past.add(excess(own)?.scale(self.rejected)?)?
            .add(excess(largest)?.scale(self.accepted)?)
    }
}

/// An upper solution of x ≥ ρ + Σ_k p_k U_k(x_k) over the quoting states
/// (#407 P0 A: the relative renewal equation's error e = R + K e,
/// propagated by its positive kernel): `rows[i]` lists state i's successors
/// (`ErrorEdge`), U_k(x_k) the bound that mass reads (convex and
/// nondecreasing in the step's own bound x_k, growing by at most the
/// edge's weight per unit of it), `rest[i]` the mass of the successors left
/// out of the list, which read the largest bound of any state, `rho` the
/// local residuals. A state that waits holds its error in `bound`.
/// A row with a `StepErrorRead` instead uses its history bound and the
/// two joint upper masses that can still read into the step. Whenever some z ≥ 1 + W z
/// exists (W the masses times those weights: I − W is then
/// inverse-positive) every upper solution bounds them. `steps` holds such
/// a z, certified by its own residual: the last step's when it still is
/// one, else the constant 1/(1 − the largest row of W) or sweeps of
/// z = 1 + W z from one. `bound` (the last step's) is swept towards the
/// least solution, each state's own end back at itself solved with it,
/// then raised by the most it falls short of its right side times z: an
/// upper solution. Returns the largest normalized z if the rounded
/// candidate passes the final upper-solution check.
fn error_bounds(
    quoting: &[usize], rows: &[Vec<ErrorEdge>], rest: &[f64], rho: &[f64], reads: &[Option<ErrorRead>], bound: &mut [f64],
    steps: &mut [f64], step_reads: &[Option<StepErrorRead<'_>>], work: &mut dyn SolverWork,
) -> Result<Option<f64>> {
    let physical_work = step_reads.iter().flatten().map(|read| read.targets.len()).sum::<usize>();
    let edges = rows.iter().map(Vec::len).sum::<usize>()
        .saturating_add(quoting.len().saturating_mul(16)).saturating_add(physical_work);
    let step_read = |i: usize| step_reads.get(i).copied().flatten();
    let lift = reads.iter().flatten().map(|read| read.lift).fold(0.0_f64, f64::max);
    let top = reads.iter().flatten().map(|read| read.top).fold(0.0_f64, f64::max);
    // The largest bound of any state: what the masses left out read.
    let cap = |x: &[f64]| x.iter().copied().fold(top, f64::max) + lift;
    let self_weight = |i: usize| step_read(i).map_or_else(
        || rows[i].iter().filter(|edge| edge.to == i).map(|edge| edge.mass * edge.weight).sum(),
        |read| read.rejected,
    );
    let inside = |z: &[f64], largest: f64, i: usize| -> Result<Interval> {
        if let Some(read) = step_read(i) {
            return Interval::point(z[i]).scale(read.rejected)?
                .add(Interval::point(read.largest(z)).scale(read.accepted)?);
        }
        let mut row = Interval::point(largest).scale(rest[i])?;
        for edge in &rows[i] {
            row = row.add(Interval::point(z[edge.to]).scale(edge.weight)?.scale(edge.mass)?)?;
        }
        Ok(row)
    };
    let margin = |z: &[f64]| -> Result<f64> {
        let largest = z.iter().copied().fold(0.0_f64, f64::max);
        let mut smallest = f64::INFINITY;
        for &i in quoting {
            smallest = smallest.min(Interval::point(z[i]).sub(inside(z, largest, i)?)?.lower);
        }
        Ok(smallest)
    };
    work.charge(edges.saturating_mul(4).max(1))?;
    // z: only quoting states carry steps (a state that waits reads nothing).
    let kept = margin(steps)?;
    if kept > 0.0 && kept.is_finite() {
        for &i in quoting {
            steps[i] /= kept.min(1.0);
        }
    } else {
        reserve_solver_items::<f64>(work, reads.len())?;
        let unit: Vec<f64> = reads.iter().map(|read| if read.is_some() { 1.0 } else { 0.0 }).collect();
        let mut heaviest = 0.0_f64;
        for &i in quoting {
            heaviest = heaviest.max(inside(&unit, 1.0, i)?.upper);
        }
        let mut found = false;
        if heaviest < 1.0 {
            for &i in quoting {
                steps[i] = 1.0 / (1.0 - heaviest);
            }
            let again = margin(steps)?;
            if again > 0.0 && again.is_finite() {
                for &i in quoting {
                    steps[i] /= again.min(1.0);
                }
                found = true;
            }
        }
        if !found {
            // Some state's mass all reads inside the step: z exists when
            // the quotes lead to states that wait. Sweeps of z = 1 + W z
            // from one rise to it; an iterate whose residual is positive
            // is, scaled, a certificate.
            for &i in quoting {
                steps[i] = 1.0;
            }
            for _ in 0..256 {
                work.charge(edges.saturating_mul(2).max(1))?;
                let largest = steps.iter().copied().fold(0.0_f64, f64::max);
                for order in 0..2 {
                    for index in 0..quoting.len() {
                        let i = quoting[if order == 0 { index } else { quoting.len() - 1 - index }];
                        // The state's own weight solved with it.
                        let own = self_weight(i);
                        let whole = 1.0 + inside(steps, largest, i)?.upper;
                        let next = if own < 1.0 { (whole - own * steps[i]) / (1.0 - own) } else { whole };
                        if !next.is_finite() || next < 0.0 {
                            return Ok(None);
                        }
                        steps[i] = next;
                    }
                }
                let risen = margin(steps)?;
                if risen > 0.5 && risen.is_finite() {
                    for &i in quoting {
                        steps[i] /= risen.min(1.0);
                    }
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return Ok(None);
        }
    }
    // Lower z towards 1 + W z (each sweep of an upper solution is one).
    for _ in 0..4 {
        work.charge(edges.max(1))?;
        let largest = steps.iter().copied().fold(0.0_f64, f64::max);
        for &i in quoting {
            steps[i] = steps[i].min(1.0 + inside(steps, largest, i)?.upper);
        }
    }
    let certificate = margin(steps)?;
    if !(certificate > 0.0 && certificate.is_finite()) {
        return Ok(None);
    }
    for &i in quoting {
        steps[i] /= certificate.min(1.0);
    }
    let certificate = margin(steps)?;
    if !(certificate > 0.0 && certificate.is_finite()) {
        return Ok(None);
    }
    // Each state's tangents at its current bound (`ErrorRead::tangents`),
    // renewed whenever the bound moves.
    let tangents_of = |i: usize, x: f64| reads[i].as_ref().map_or(Tangents::default(), |read| read.tangents(x));
    let mut tangents: Vec<Tangents> = (0..bound.len()).map(|i| tangents_of(i, bound[i])).collect();
    let right = |x: &[f64], tangents: &[Tangents], largest: f64, i: usize| -> Result<Interval> {
        let residual = Interval::point(rho[i]);
        if let Some(read) = step_read(i) {
            return residual.add(read.upper(x[i], read.largest(x))?);
        }
        let mut row = residual.add(Interval::point(largest).scale(rest[i])?)?;
        for edge in &rows[i] {
            let read = edge.read(reads[edge.to].as_ref(), x[edge.to], &tangents[edge.to]);
            row = row.add(Interval::point(read).scale(edge.mass)?)?;
        }
        Ok(row)
    };
    // Sweeps of x = ρ + Σ p U(x) from the last step's bound settle near the
    // least solution (a contraction, from any start); a state's own end
    // back at itself is solved with it: its equation y = c + Σ_own p U(y)
    // has a convex right side that grows by less than one per unit of y,
    // so Newton's iterates rise to its one solution from the first on.
    for _ in 0..64 {
        work.charge(edges.saturating_mul(2).max(1))?;
        let mut moved = 0.0_f64;
        for order in 0..2 {
            let largest = cap(bound);
            for index in 0..quoting.len() {
                let i = quoting[if order == 0 { index } else { quoting.len() - 1 - index }];
                if let Some(read) = step_read(i) {
                    // Freeze the accepted read at the reachable maximum,
                    // and solve the rejected branch's positive part.
                    let accepted = read.accepted * (read.largest(bound) - read.past).max(0.0);
                    let base = rho[i] + read.past + accepted;
                    let rise = (base - read.past).max(0.0) * read.rejected / (1.0 - read.rejected);
                    let y = base + rise;
                    if !y.is_finite() {
                        return Err("Unknown: calendar recursion stopped (its error bounds are not finite): later values not computed".into());
                    }
                    moved = moved.max((bound[i] - y).abs() / y.abs().max(f64::MIN_POSITIVE));
                    bound[i] = y;
                    tangents[i] = tangents_of(i, y);
                    continue;
                }
                let others = rho[i] + rest[i] * largest + rows[i].iter().filter(|edge| edge.to != i)
                    .map(|edge| edge.mass * edge.read(reads[edge.to].as_ref(), bound[edge.to], &tangents[edge.to])).sum::<f64>();
                let own = |y: f64| {
                    let touching = tangents_of(i, y);
                    rows[i].iter().filter(|edge| edge.to == i).map(|edge| edge.mass * edge.read(reads[i].as_ref(), y, &touching)).sum::<f64>()
                };
                let weight: f64 = rows[i].iter().filter(|edge| edge.to == i).map(|edge| edge.mass * edge.weight).sum();
                let mut y = bound[i].max(0.0);
                if weight < 1.0 {
                    for _ in 0..16 {
                        let value = own(y);
                        let short = others + value - y;
                        let step = y.abs().max(others.abs()).max(f64::MIN_POSITIVE) * f64::EPSILON.sqrt();
                        let slope = ((own(y + step) - value) / step).clamp(0.0, weight);
                        let next = y + short / (1.0 - slope);
                        let settled = !((next - y).abs() > 4.0 * f64::EPSILON * next.abs());
                        y = next;
                        if settled {
                            break;
                        }
                    }
                } else {
                    y = others + own(y);
                }
                if !y.is_finite() {
                    // A value or bound that is not finite is no missing
                    // certificate: a shorter step would not bring it back.
                    return Err("Unknown: calendar recursion stopped (its error bounds are not finite): later values not computed".into());
                }
                moved = moved.max((bound[i] - y).abs() / y.abs().max(f64::MIN_POSITIVE));
                bound[i] = y;
                tangents[i] = tangents_of(i, y);
            }
        }
        if moved <= f64::EPSILON.sqrt() {
            break;
        }
    }
    // Check the rounded result, including the historical boundary term.
    // A positive witness permits a common lift of the trial vector.
    for pass in 0..4 {
        let largest = Interval::point(bound.iter().copied().fold(top, f64::max))
            .add(Interval::point(lift))?.upper;
        let mut short = 0.0_f64;
        work.charge(edges.max(1))?;
        for &i in quoting {
            let residual = right(bound, &tangents, largest, i)?.sub(Interval::point(bound[i]))?;
            short = short.max(residual.upper);
        }
        if short == 0.0 {
            let largest_step = steps.iter().copied().fold(1.0_f64, f64::max);
            return Ok(Some(Interval::point(largest_step)
                .div_positive(Interval::point(certificate.min(1.0)))?.upper));
        }
        if pass < 3 {
            // Leave room for outward evaluation of the lifted row.
            let lift = Interval::point(short).scale(2.0)?
                .div_positive(Interval::point(certificate))?;
            for &i in quoting {
                bound[i] = Interval::point(bound[i]).add(lift.scale(steps[i])?)?.upper;
                tangents[i] = tangents_of(i, bound[i]);
            }
        }
    }
    Ok(None)
}

/// The calendar values of the policy (`CalendarInputs`) over [0, horizon],
/// published from the last calendar time at or below `low` to `now`.
#[allow(clippy::too_many_arguments)]
/// The solver's work with where the calendar recursion stands (the time
/// computed, its step and the times computed so far): an exhausted budget
/// says where it ran out.
struct Progressed<'w> {
    inner: &'w mut dyn SolverWork,
    at: &'w std::cell::Cell<(f64, f64, usize)>,
}

impl SolverWork for Progressed<'_> {
    fn remaining(&self) -> usize { self.inner.remaining() }
    fn constrain(&mut self, maximum: usize) { self.inner.constrain(maximum) }
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.inner.charge(amount).map_err(|reason| {
            let (time, step, times) = self.at.get();
            format!("{reason} (calendar at {time:.6} s left, step {step:.3e} s, {times} times computed)")
        })
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> { self.inner.reserve(additional_bytes) }
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> { self.inner.reserve_memory(additional_bytes) }
    fn time_left(&self) -> Option<std::time::Duration> { self.inner.time_left() }
}

pub(crate) fn calendar_values(
    inputs: &CalendarInputs<'_>, horizon: f64, now: f64, low: f64,
    deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
) -> Result<CalendarOutput> {
    let progress = std::cell::Cell::new((now, 0.0, 0usize));
    let mut progressed = Progressed { inner: work, at: &progress };
    let work: &mut dyn SolverWork = &mut progressed;
    let count = inputs.lots.len();
    if count == 0 || inputs.actions.len() != count || inputs.holding.len() != count || inputs.terminal.len() != count
        || inputs.gain.len() != count || inputs.bias.len() != count
        || !(horizon.is_finite() && horizon > 0.0 && now > 0.0 && now <= horizon && 0.0 <= low && low <= now)
        || !(inputs.step_seconds.is_finite() && inputs.step_seconds > 0.0)
        || !(inputs.resolution.is_finite() && inputs.resolution > 0.0)
    {
        return Err("invalid calendar inputs".into());
    }
    // A unit settlement's response (`BandKind::UnitResponse`) is solved as
    // Φ = K Φ itself: nothing but the cash may enter, or the band's
    // extrapolation without the cycles' residual is not that of Φ.
    if unit_response(inputs) && (inputs.holding.iter().chain(inputs.terminal).chain(inputs.gain).chain(inputs.bias).any(|value| *value != 0.0)
        || inputs.request_weight != 0.0 || inputs.capital_weight != 0.0
        || inputs.start.as_ref().is_some_and(|start| start.line.iter().any(|value| *value != 0.0)))
    {
        return Err("a unit settlement's response with a reward, holding, terminal value, weight or line in it".into());
    }
    let first = inputs.lots[0];
    let index_of = |lots: i64| usize::try_from(lots - first).ok().filter(|&at| at < count);
    let origin = inputs.start.as_ref().map_or(0.0, |start| start.time);
    if inputs.start.as_ref().is_some_and(|start| !(0.0 < start.time && start.time <= low)
        || start.values.len() != count || start.errors.len() != count || start.exact.len() != count
        || start.line.len() != count || start.lacking.len() != count || start.below.is_empty())
    {
        return Err("invalid calendar start".into());
    }
    if inputs.band.as_ref().is_some_and(|band| band.groups.len() != count || band.groups.iter().flatten().any(|&set| set >= count)
        || !(band.width.is_finite() && band.width > 0.0))
    {
        return Err("invalid calendar band request".into());
    }
    let quotes = inputs.actions.iter().any(|action| matches!(action, CalendarAction::Quote(..)));
    // From the operating end the cycles still running there are closed at
    // it: within their nodes of it they are read cut at the nodes
    // (`quote_value`). A recursion that starts at a settlement reads no
    // authorization end: every cycle is read whole. A command law that
    // leaves a share never answered (`whole_cycles`) has orders with no end
    // read: their bound is the cut cycles' (the per-order terminal flight,
    // `kernel::CycleTruncation`), so every time is then read cut.
    let near_end = origin == 0.0 || !whole_cycles(inputs);
    let every_cut = !whole_cycles(inputs);
    let nodes: Vec<f64> = if near_end {
        inputs.actions.iter().find_map(|action| match action {
            CalendarAction::Quote(cycle, _) => Some(cycle.truncated.iter().map(|node| node.seconds).collect()),
            CalendarAction::Wait => None,
        }).unwrap_or_default()
    } else {
        Vec::new()
    };
    if near_end {
        for action in &inputs.actions {
            if let CalendarAction::Quote(cycle, _) = action
                && (cycle.truncated.len() != nodes.len() || cycle.truncated.iter().zip(&nodes).any(|(node, &seconds)| node.seconds != seconds))
            {
                return Err("Unknown: a published quote's cycle has no truncation on the calendar nodes".into());
            }
        }
        if nodes.is_empty() && quotes {
            // The queue stage stopped before its first node (#660 review N3).
            return Err("Unknown: a published quote's cycle has no calendar node (the queue stage stopped before the first)".into());
        }
    }
    let window = &inputs.window;
    if quotes && !(window.seconds.is_finite() && window.seconds > 0.0 && (0.0..=1.0).contains(&window.mass)
        && window.beyond_seconds.is_finite() && window.beyond_seconds >= 0.0 && (0.0..=1.0).contains(&window.unresolved)
        && window.beyond_last.is_none_or(|last| last.is_finite() && last >= 0.0))
    {
        return Err("invalid calendar cycle window".into());
    }
    let holding_bound = inputs.holding.iter().fold(0.0_f64, |largest, rate| largest.max(rate.abs()));
    let gain_bound = inputs.gain.iter().fold(0.0_f64, |largest, gain| largest.max(gain.abs()));
    // The whole cycles, each at its own state.
    let quoting: Vec<usize> = (0..count).filter(|&at| matches!(inputs.actions[at], CalendarAction::Quote(..))).collect();
    let mut held: Vec<Option<CycleAt<'_>>> = Vec::with_capacity(count);
    let (mut post_last, mut shortest, mut widest) = (0.0_f64, f64::INFINITY, 0usize);
    for at in 0..count {
        held.push(match &inputs.actions[at] {
            CalendarAction::Wait => None,
            CalendarAction::Quote(cycle, allocation) => {
                work.charge(cycle.rows.len().saturating_mul(cycle.rows.first().map_or(0, |row| row.ended.len()) + 2))?;
                let cycle_at = CycleAt::of(inputs, cycle, allocation, at, &index_of)?;
                post_last = post_last.max(cycle.post.last);
                // The mean cycle of the accepted rows: the step's scale.
                let mean: f64 = cycle.rows.iter().map(|row| row.probability * row.ended_seconds.iter().sum::<f64>()).sum();
                shortest = shortest.min(mean);
                widest = widest.max(cycle_at.targets.len());
                Some(cycle_at)
            }
        });
    }
    reserve_solver_items::<Option<CycleTimeLaw>>(work, count)?;
    let time_laws = inputs.actions.iter().map(|action| match action {
        CalendarAction::Quote(cycle, _) if near_end => {
            cycle.truncated_time_law(&nodes, work).map(Some)
        }
        _ => Ok(None),
    }).collect::<Result<Vec<_>>>()?;
    // The deviation d = V − L's own evaluation (`CalendarOutput::
    // residuals`): the same cycles with no reward, holding, request or
    // capital weight, gain or bias, read on d̂. Each source is an upper
    // bound linear or sublinear in what it reads, so evaluated on d̂ it
    // bounds R[d̂]; what does not depend on the values read (the cycle's
    // reward, the Cancel steps' money) is R[L]'s.
    let zeros = vec![0.0; count];
    let deviation_inputs = CalendarInputs {
        lots: inputs.lots.clone(), actions: inputs.actions.clone(), holding: &zeros, terminal: inputs.terminal,
        funding: inputs.funding.clone(), funding_window: inputs.funding_window, request_weight: 0.0, capital_weight: 0.0, gain: &zeros, bias: &zeros,
        step_seconds: inputs.step_seconds, window: inputs.window.clone(), resolution: inputs.resolution, start: None, band: None,
    };
    let held_deviation: Vec<Option<CycleAt<'_>>> = held.iter().map(|held| held.as_ref().map(|held| CycleAt {
        cycle: held.cycle, targets: held.targets.clone(), rewards: vec![0.0; held.rewards.len()],
        law: Mixed { reward: 0.0, ..held.law.clone() },
    })).collect();
    if quotes && !(shortest.is_finite() && shortest > 0.0) {
        return Err("Unknown: a published quote's cycle has no duration".into());
    }
    // The states whose windows are read: every successor of a quote, and
    // the quotes themselves.
    let mut needed = vec![false; count];
    for &at in &quoting {
        needed[at] = true;
        for &to in held[at].iter().flat_map(|held| held.targets.iter().flatten()) {
            needed[to] = true;
        }
    }
    reserve_solver_items::<f64>(work, count.saturating_mul(16))?;
    // The mandatory calendar times: each settlement and the horizon, the
    // clock and the read window's start, and near the operating end the
    // truncation nodes inside the first segment.
    let mut boundaries: Vec<f64> = inputs.funding.iter().map(|&(time, _)| time)
        .chain([horizon]).filter(|&time| origin < time && time <= horizon).collect();
    boundaries.sort_unstable_by(f64::total_cmp);
    boundaries.dedup();
    let first_boundary = boundaries.first().copied().unwrap_or(horizon);
    let mut funding_read_edges = Vec::new();
    if quotes {
        // The whole-cycle read changes form when its left edge reaches a
        // settlement. Put that known kink on the calendar directly.
        let read_span = window.seconds + post_last;
        work.charge(inputs.funding.len())?;
        reserve_solver_items::<f64>(work, inputs.funding.len())?;
        funding_read_edges.reserve(inputs.funding.len());
        for &(settlement, _) in &inputs.funding {
            let edge = settlement + read_span;
            if edge.is_finite() && origin < edge && edge <= now {
                funding_read_edges.push(edge);
            }
        }
        funding_read_edges.sort_unstable_by(f64::total_cmp);
        funding_read_edges.dedup();
    }
    let mandatory_capacity = boundaries.len()
        .checked_add(nodes.len())
        .and_then(|capacity| capacity.checked_add(2))
        .and_then(|capacity| capacity.checked_add(funding_read_edges.len()))
        .ok_or("calendar boundary capacity overflow")?;
    work.charge(boundaries.len().saturating_add(nodes.len()).saturating_add(2))?;
    reserve_solver_items::<f64>(work, mandatory_capacity)?;
    let mut mandatory = Vec::with_capacity(mandatory_capacity);
    mandatory.extend(boundaries.iter().copied());
    mandatory.extend(nodes.iter().map(|&node| origin + node).filter(|&node| node < first_boundary));
    mandatory.extend([now, low].into_iter().filter(|&time| origin < time && time <= now));
    mandatory.extend(funding_read_edges.iter().copied());
    mandatory.sort_unstable_by(f64::total_cmp);
    mandatory.dedup();
    // Near the operating end: the nodes the cut cycles read.
    let running_after = |h: usize| time_laws.iter().flatten()
        .map(|law| law.running_upper(h)).fold(0.0_f64, f64::max);
    // The first node past which every cycle's running mass is within binary64
    // precision, or the last node the queue stage computed: the ends after
    // it are counted at the largest value range and one flight's bound
    // (`left_over`, #660 review N3).
    let last_read = (0..nodes.len()).find(|&h| running_after(h) <= f64::EPSILON).unwrap_or(nodes.len().saturating_sub(1));
    let lag = nodes.get(last_read).copied().unwrap_or(0.0);
    let left_over = if nodes.is_empty() { 0.0 } else { running_after(last_read) };
    let last_node = nodes.last().copied().unwrap_or(0.0);
    // The history kept: the longest window a later time reads.
    let reach_back = (window.seconds + post_last).max(lag + inputs.step_seconds);
    // The states each quote's fills reach (itself and each fill's
    // inventory): the cut cycles' ranges.
    let reaches: Vec<Vec<usize>> = (0..count).map(|at| match &held[at] {
        None => Ok(vec![at]),
        Some(held) => std::iter::once(Some(at)).chain(held.targets.iter().copied())
            .map(|to| to.ok_or_else(|| "Unknown: a cycle's fills leave the calendar lattice".into())).collect(),
    }).collect::<Result<_>>()?;
    let reach_work = reaches.iter().map(Vec::len).sum::<usize>();
    let mut history = History {
        times: Default::default(), values: Default::default(), errors: Default::default(), intervals: Default::default(),
        deviation_extremes: Extremes::default(), first: 0,
    };
    let mut output = CalendarOutput {
        residuals: [vec![0.0; count], vec![0.0; count], vec![0.0; count]],
        nodes: Vec::new(), scores: Vec::new(), errors: Vec::new(), segment_errors: Vec::new(), pair_bands: Vec::new(),
        settlements: Vec::new(), value_errors: Vec::new(),
        at_now: Vec::new(), slope: Vec::new(), times: 0, advantages: vec![None; count], sources: [0.0; SOURCES], evaluations: 0, statistical: (0.0, 0.0), whole_seconds: 0.0, band: None,
    };
    let settled_at = |time: f64, lots: i64| inputs.funding.iter()
        .filter(|(at, _)| *at == time).map(|(_, cash)| cash.at(lots)).sum::<f64>();
    // t = 0: the terminal disposal, with a settlement at the operating end.
    let (mut values, mut errors): (Vec<f64>, Vec<f64>) = match &inputs.start {
        None => ((0..count).map(|at| inputs.terminal_value_at_zero(at)).collect(), vec![0.0; count]),
        Some(start) => (start.values.clone(), start.errors.clone()),
    };
    // The node index of each cycle cell below an elapsed time.
    let node_below = |elapsed: f64| nodes.partition_point(|&node| node <= elapsed);
    // Per state, the range of its values computed so far (the cut cycles'
    // unresolved reads), and of its deviations from its gain line with the
    // settlements carried (the whole cycles' tails).
    let (mut lows, mut highs) = (values.clone(), values.clone());
    let deviation = |at: usize, time: f64, value: f64| value - inputs.gain[at] * time;
    let mut deviation_lows: Vec<f64> = (0..count).map(|at| deviation(at, origin, values[at])).collect();
    let mut deviation_highs = deviation_lows.clone();
    let cash_bound: f64 = inputs.funding.iter().filter(|(time, _)| origin <= *time && *time <= now)
        .map(|(_, cash)| inputs.lots.iter().map(|&lots| cash.at(lots).abs()).fold(0.0, f64::max)).sum();
    // The steepest slope of a published value per second left, so far.
    let mut slope_bound = gain_bound;
    // The steepest slope of a deviation d̂ = V̂ − L, so far.
    let mut deviation_slope_bound = 0.0_f64;
    // The error system's last solution and its certificate (`error_bounds`).
    let mut bound = errors.clone();
    // Per state, the largest error bound of any time so far (below the
    // start, the start's own).
    let mut ever: Vec<f64> = (0..count).map(|at| inputs.start.as_ref()
        .and_then(|start| start.read(inputs.gain, at, start.below[0].0)).map_or(errors[at], |(_, error)| error.max(errors[at]))).collect();
    let mut steps = vec![0.0; count];
    for &at in &quoting {
        steps[at] = 1.0;
    }
    // The published part: from the read window's start.
    let spacing = inputs.step_seconds;
    // Since the last published node: the computed times strictly inside,
    // and each state's largest interval error.
    let mut inside: Vec<(f64, Vec<f64>)> = Vec::new();
    let mut segment = vec![0.0_f64; count];
    let publish = |output: &mut CalendarOutput, inside: &mut Vec<(f64, Vec<f64>)>, segment: &mut Vec<f64>,
                   time: f64, values: &[f64], errors: &[f64], work: &mut dyn SolverWork| -> Result<()> {
        reserve_solver_items::<f64>(work, (output.nodes.len() + 1).saturating_mul(4 * count + 2))?;
        if let (Some(prior_scores), Some(&previous)) = (output.scores.last(), output.nodes.last()) {
            // Inside the segment V stays within its chord (the right node at
            // its left limit, before a settlement there), the step bounds of
            // the times computed inside it, and their distance from the
            // chord.
            let settled = |at: usize| settled_at(time, inputs.lots[at]);
            work.charge(count.saturating_mul(inside.len() + 1))?;
            let band: Vec<f64> = (0..count).map(|at| {
                let right = values[at] - settled(at);
                let off = inside.iter().map(|(between, computed)| {
                    let share = (between - previous) / (time - previous);
                    (computed[at] - prior_scores[at] - share * (right - prior_scores[at])).abs()
                }).fold(0.0_f64, f64::max);
                segment[at] + off
            }).collect();
            let prior_errors = output.value_errors.last().map_or(&[][..], |errors| errors.as_slice());
            let own: Vec<f64> = (0..count).map(|at|
                segment[at].max(errors[at]).max(prior_errors.get(at).copied().unwrap_or(0.0))).collect();
            let pairs: Vec<f64> = (0..count.saturating_sub(1)).map(|pair| {
                let right = values[pair + 1] - values[pair] - (settled(pair + 1) - settled(pair));
                let left = prior_scores[pair + 1] - prior_scores[pair];
                inside.iter().map(|(between, computed)| {
                    let share = (between - previous) / (time - previous);
                    (computed[pair + 1] - computed[pair] - left - share * (right - left)).abs()
                }).fold(0.0_f64, f64::max)
            }).collect();
            output.errors.push(band);
            output.segment_errors.push(own);
            output.pair_bands.push(pairs);
        }
        output.nodes.push(time);
        output.scores.push(values.to_vec());
        output.value_errors.push(errors.to_vec());
        output.settlements.push(inputs.lots.iter().map(|&lots| {
            if time == 0.0 { inputs.terminal_funding(lots) } else { settled_at(time, lots) }
        }).collect());
        inside.clear();
        segment.iter_mut().for_each(|error| *error = 0.0);
        Ok(())
    };
    work.charge(count)?;
    history.push(inputs, origin, &values, &errors, &errors, origin - reach_back);
    if low == origin {
        publish(&mut output, &mut inside, &mut segment, origin, &values, &errors, work)?;
    }
    let mut previous_time = origin;
    let mut previous_values;
    // The step of the whole-cycle times: from half the shortest mean cycle
    // (the mass that reads inside the step then contracts, `error_bounds`),
    // doubled while the step's own residual (its interpolation and its
    // predictor) stays a quarter below what the gate resolves over the span
    // at that rate, or below the residual the step does not change; halved
    // when above it, down to the step the solve's work and time afford.
    let mut step = if quotes { 0.5 * shortest } else { spacing };
    let (mut whole_steps, mut step_time) = (0usize, std::time::Duration::ZERO);
    let mut last_reads: Vec<Option<WindowRead>> = Vec::new();
    let mut last_masses: Vec<Option<Evaluated>> = Vec::new();
    let mut last_whole = false;
    // The step before the last halving and its normalized residual. A
    // smaller absolute residual is not useful if the step's own allowance
    // shrinks by the same factor.
    let mut halved: Option<(f64, f64)> = None;
    // A step taken because halving no longer paid or reached the time
    // resolution floor: the next one crosses what stopped it (a jump or kink
    // a shorter step does not resolve) at its own length, its residual in its
    // error, rather than approaching it with vanishing steps.
    let mut crossing = false;
    // A band's recursion stops where its band is narrow enough, not known
    // ahead: its span is estimated as W·2^k (W one read window), the least
    // such at or above the time elapsed plus one window, only growing
    // (`resolved`).
    let band_window = (window.seconds + post_last).max(f64::MIN_POSITIVE);
    let mut band_span = band_window;
    // The band's narrowest width at its last mark, one read window apart
    // (the band's stop when it no longer narrows).
    let mut band_mark: Option<(f64, f64)> = None;
    // A step just doubled: the step before it and its amplification; and
    // the longest step that did not amplify the errors more per second.
    let mut grown: Option<(f64, f64)> = None;
    let mut ceiling = f64::INFINITY;
    // A ceiling holds while what set it can be read: one read window (and
    // the Post's last delay) past the time it was set. A step that did not
    // certify, or amplified more per second, did so for what its reads held
    // then (a jump the window keeps, such as a settlement's cash at the
    // start); past the window no read holds it, and the step may grow again.
    let mut ceiling_until = f64::INFINITY;
    // The band requested (`Band`): the narrowest so far; the last whole
    // step's chained cycles (`error_bounds`' z) and largest tail residual.
    let mut best: Option<Band> = None;
    let (mut chained, mut tail_residual) = (1.0_f64, 0.0_f64);
    while previous_time < now {
        if previous_time >= ceiling_until {
            ceiling = f64::INFINITY;
            ceiling_until = f64::INFINITY;
        }
        let stop = if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) { Some("time budget".to_owned()) } else { None };
        if let Some(reason) = stop {
            // The values past here are not computed: no bound on them
            // follows from the ones computed, so they are not published
            // (#660 review: a stop before the first node read).
            return Err(format!("Unknown: calendar recursion stopped ({reason}) at {previous_time:.0} s left, before {now:.0} s: later values not computed; computed {} times",
                output.times).into());
        }
        let next_mandatory = mandatory[mandatory.partition_point(|&time| time <= previous_time)];
        let cut = quotes && (every_cut || (near_end && previous_time < last_node));
        // The step the solve affords: the whole-cycle times left at the
        // measured time of one, within the deadline.
        let afforded = match (deadline, whole_steps) {
            (Some(deadline), taken) if taken > 0 => {
                let each = step_time.as_secs_f64() / taken as f64;
                let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
                if each > 0.0 { (now - previous_time) * each / left.max(f64::MIN_POSITIVE) } else { 0.0 }
            }
            _ => 0.0,
        };
        if !cut && quotes {
            step = step.max(afforded);
        }
        let wanted = if cut || !quotes { spacing } else { step };
        let time = if previous_time + wanted >= next_mandatory || next_mandatory - (previous_time + wanted) <= 1e-9 * wanted { next_mandatory } else { previous_time + wanted };
        let taken = time - previous_time;
        progress.set((time, taken, output.times));
        let settled = |at: usize| settled_at(time, inputs.lots[at]);
        let mut next = vec![0.0; count];
        let mut next_errors = vec![0.0; count];
        let mut intervals = vec![0.0; count];
        // A state that waits keeps its inventory and accrues its holding
        // reward exactly; a settlement here is paid on it.
        for at in 0..count {
            if held[at].is_none() {
                next[at] = values[at] + inputs.holding[at] * taken + settled(at);
                next_errors[at] = errors[at];
                intervals[at] = errors[at];
            }
        }
        let mut retry = false;
        if cut {
            // The cycles cut at their nodes (`quote_value`).
            let width = widest.saturating_sub(1);
            let search = (usize::BITS - history.times.len().leading_zeros()) as usize + 1;
            work.charge(count.saturating_mul(nodes.len().max(1).saturating_mul(width.saturating_mul(2 * search).max(1))
                .saturating_add(inputs.funding.len())))?;
            work.charge(reach_work)?;
            let deviation_ranges = history.reach_deviation_ranges(&reaches);
            let amplitudes: Vec<f64> = (0..count)
                .map(|to| amplitude(inputs, &nodes, to, taken, holding_bound, gain_bound, deviation_ranges[to])).collect();
            for &at in &quoting {
                let CalendarAction::Quote(cycle, _) = &inputs.actions[at] else { continue };
                let (low, high) = reaches[at].iter().fold(
                    (f64::INFINITY, f64::NEG_INFINITY),
                    |(low, high), &to| (low.min(lows[to]), high.max(highs[to])),
                );
                let range = Interval::point(high).sub(Interval::point(low))?.upper;
                let (value, error) = quote_value(
                    inputs, cycle, time_laws[at].as_ref().ok_or("calendar lost the truncated time law")?,
                    at, time, previous_time, &values, &errors, &history, &nodes, node_below(time),
                    last_read, left_over, holding_bound, range, &index_of,
                    &|to, step| amplitude(inputs, &nodes, to, step, holding_bound, gain_bound, deviation_ranges[to]),
                    work,
                )?;
                next[at] = value;
                next_errors[at] = error;
                // Between this time and the last the value is read on its
                // chord: within the two errors, the distance of the two
                // deviations and the step's amplitude (`History::read`).
                let elapsed = Interval::point(time).sub(Interval::point(previous_time))?;
                let change = Interval::point(value)
                    .sub(Interval::point(values[at]))?
                    .sub(elapsed.scale(inputs.gain[at])?)?;
                let swing = change.lower.abs().max(change.upper.abs());
                intervals[at] = Interval::point(error.max(errors[at]))
                    .add(Interval::point(swing))?
                    .add(Interval::point(amplitudes[at]))?
                    .upper;
            }
            last_whole = false;
        } else if quotes {
            let began = std::time::Instant::now();
            // Read the known history and use the gain line as the
            // initial current-step chord for the implicit correction.
            let floor_time = inputs.start.as_ref().map_or(0.0, |start| start.below[0].0);
            let span = (window.seconds + post_last).min(time - floor_time);
            let knots = history.times.len() + 3;
            work.charge(count.saturating_mul(4 * knots))?;
            // The settlements inside the window: (their time left, cash).
            let recent: Vec<_> = inputs.funding.iter()
                .filter(|(at, _)| time - span < *at && *at <= time && *at > 0.0).collect();
            let settled_inside: Vec<_> = recent.iter().map(|(at, cash)| (time - *at, cash)).collect();
            let points_of = |to: usize, front: f64| -> (Vec<(f64, f64)>, f64) {
                // The window's knots by age, a settlement between a knot and
                // `time` carried on the state's inventory.
                let carried = |when: f64| recent.iter().filter(|(at, _)| when < *at)
                    .map(|(_, cash)| cash.at(inputs.lots[to])).sum::<f64>();
                let mut points: Vec<(f64, f64)> = Vec::with_capacity(knots);
                points.push((0.0, deviation(to, time, front)));
                let low_end = time - span;
                let mut error = 0.0_f64;
                let from = history.times.partition_point(|&kept| kept <= low_end);
                for index in (from..history.times.len()).rev() {
                    let kept = history.times[index];
                    points.push((time - kept, deviation(to, kept, history.values[index][to] + carried(kept))));
                    error = error.max(history.intervals[index][to]);
                }
                if span > 0.0 && points.last().is_none_or(|&(age, _)| age < span) {
                    // The window's far end: on the chord of the two kept
                    // times around it, or below the start on the start's
                    // line (within its bound there).
                    let below = from.checked_sub(1).map(|index| (history.times[index], history.values[index][to]));
                    let above = history.times.get(from).map(|&kept| (kept, history.values[from][to]));
                    let end = match (below, above, inputs.start.as_ref()) {
                        (Some((under, low_value)), Some((over, high_value)), _) => {
                            let share = (low_end - under) / (over - under);
                            Some(low_value + carried(under) + share * (high_value + carried(over) - low_value - carried(under)))
                        }
                        (_, _, Some(start)) if low_end < start.time => {
                            let (value, read_error) = start.read(inputs.gain, to, low_end.max(start.below[0].0))
                                .unwrap_or((inputs.gain[to] * low_end + start.line[to], f64::INFINITY));
                            error = error.max(read_error);
                            Some(value + carried(low_end))
                        }
                        _ => None,
                    };
                    if let Some(end) = end {
                        points.push((span, deviation(to, low_end, end)));
                    }
                }
                (points, error)
            };
            // Each state's error bound below this time by age
            // (`ErrorRead`), and how far its bounds ever stood above those
            // the window holds (what the cycle's tail may read).
            let low_end = time - span;
            let from = history.times.partition_point(|&kept| kept <= low_end);
            let mut excess = vec![0.0_f64; count];
            let error_reads: Vec<Option<ErrorRead>> = (0..count).map(|to| (needed[to] && held[to].is_some()).then(|| {
                let mut pieces: Vec<(f64, f64, f64)> = Vec::with_capacity(history.times.len() + 1);
                let mut top = 0.0_f64;
                for index in (from..history.times.len()).rev() {
                    let (kept, before) = (history.times[index], index.checked_sub(1).map(|before| history.times[before]));
                    let far = before.map_or(span, |before| (time - before).min(span));
                    // The oldest kept time with nothing below it is the
                    // start: its stretch is the start's line, within its
                    // bound at the window's far end.
                    let bound = match (before, inputs.start.as_ref()) {
                        (None, Some(start)) => start.read(inputs.gain, to, low_end.max(start.below[0].0)).map_or(f64::INFINITY, |(_, error)| error)
                            .max(history.errors[index][to]),
                        _ => history.intervals[index][to],
                    };
                    top = top.max(bound);
                    pieces.push((time - kept, far, bound));
                }
                excess[to] = (ever[to] - top).max(0.0);
                ErrorRead::of(taken, &pieces)
            })).collect();
            for to in 0..count {
                if held[to].is_none() {
                    excess[to] = (ever[to] - errors[to]).max(0.0);
                }
            }
            let cash_range = cash_bound * 2.0;
            let ranges: Vec<f64> = reaches.iter().map(|reach| {
                let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &to| (low.min(deviation_lows[to]), high.max(deviation_highs[to])));
                (high - low).max(0.0) + cash_range
            }).collect();
            // The predicted step: each quote on its line's slope g from its
            // last value (the deviation d held). Not on its last divided
            // difference: with δ the values' error and W the weight of a
            // step's value on the fronts it reads (the reference-block
            // witness supplies a positive norm for its own correction), the
            // difference predictor gives δ_{n+1} = W (2 δ_n − δ_{n−1}), whose
            // factor r solves r² − 2λr + λ = 0 for each eigenvalue λ of W:
            // |r| > 1 for λ < 0 (λ = −½: r = −1.37), and the inventory
            // chain's W has such λ (a walk q ↔ q ± 1), so short steps
            // diverged. On the line, δ_{n+1} = W δ_n: |r| = |λ| < 1 at every
            // step. The gain line also leaves the past-history reads
            // independent of the current step's endpoint correction.
            let fronts: Vec<f64> = (0..count).map(|at| if held[at].is_some() {
                values[at] + inputs.gain[at] * taken + settled(at)
            } else {
                next[at]
            }).collect();
            let mut windows: Vec<Option<(Vec<(f64, f64)>, f64)>> = (0..count).map(|to| needed[to].then(|| points_of(to, fronts[to]))).collect();
            let reads: Vec<Option<WindowRead>> = windows.iter().enumerate()
                .map(|(to, window)| window.as_ref().map(|(points, error)| WindowRead::of(points, inputs.gain[to], *error, taken))).collect();
            // The same windows of d̂ = V̂ − L (gain and bias taken off).
            let deviation_reads: Vec<Option<WindowRead>> = windows.iter().enumerate().map(|(to, window)| window.as_ref().map(|(points, error)| {
                let shifted: Vec<(f64, f64)> = points.iter().map(|&(age, deviated)| (age, deviated - inputs.bias[to])).collect();
                WindowRead::of(&shifted, 0.0, *error, taken)
            })).collect();
            let deviation_ranges: Vec<f64> = reaches.iter().map(|reach| {
                let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY),
                    |(low, high), &to| (low.min(deviation_lows[to] - inputs.bias[to]), high.max(deviation_highs[to] - inputs.bias[to])));
                (high - low).max(0.0) + cash_range
            }).collect();
            let mut evaluated: Vec<Option<Evaluated>> = (0..count).map(|_| None).collect();
            let mut transients = vec![0.0_f64; count];
            for &at in &quoting {
                let cycle = held[at].as_ref().ok_or("calendar lost a quote's cycle")?;
                let older = reaches[at].iter().map(|&to| excess[to]).fold(0.0_f64, f64::max);
                evaluated[at] = Some(evaluate_cycle(
                    inputs, cycle, at, time, &reads, &settled_inside, ranges[at] + older, slope_bound, Against::Nothing, work,
                )?);
                let deviation_cycle = held_deviation[at].as_ref().ok_or("calendar lost a quote's cycle")?;
                let mut transient = evaluate_cycle(
                    &deviation_inputs, deviation_cycle, at, time, &deviation_reads, &settled_inside, deviation_ranges[at] + older,
                    deviation_slope_bound, Against::Nothing, work,
                )?;
                transient.sources[CANCEL_MONEY] = 0.0;
                transients[at] = Interval::sum(transient.sources.into_iter().map(Interval::point))?.upper;
            }
            // Build a nonnegative reference block over the quote states.
            // Its accepted-entry proportions choose a correction, while the
            // M-matrix check below certifies the full row-ramp envelope over
            // every reachable quote successor, without assuming that the
            // first-review time and ending inventory are independent.
            reserve_solver_items::<Option<CycleStepWeights>>(work, count)?;
            reserve_solver_items::<f64>(work, count.saturating_mul(count).saturating_mul(2)
                .saturating_add(count.saturating_mul(8)))?;
            let block_square = count.saturating_mul(count);
            let block_cube = block_square.saturating_mul(count);
            work.charge(block_cube.saturating_div(3)
                .saturating_add(block_square.saturating_mul(8)).max(1))?;
            let mut block = vec![0.0_f64; count.saturating_mul(count)];
            let mut right = vec![0.0_f64; count];
            let mut solution = vec![0.0; count];
            let mut local_weights = vec![None; count];
            let mut changes = vec![Interval::point(0.0); count];
            let mut block_valid = true;
            for &at in &quoting {
                let cycle = held[at].as_ref().ok_or("calendar lost a quote's cycle")?;
                let result = evaluated[at].as_mut().ok_or("calendar lost a quote evaluation")?;
                let outcome_entries = cycle.cycle.rows.len().saturating_mul(cycle.targets.len());
                work.charge(
                    cycle
                        .targets
                        .len()
                        .saturating_mul(3)
                        .saturating_add(outcome_entries)
                        .saturating_add(cycle.cycle.rows.len()),
                )?;
                let CalendarAction::Quote(_, allocation) = &inputs.actions[at] else {
                    return Err("calendar lost a quote allocation".into());
                };
                let weights = cycle.cycle.current_step_weights(allocation, taken, work)?;
                let row = &mut block[at * count..(at + 1) * count];
                let rejection = weights.rejected_ramp.midpoint();
                row[at] += rejection;
                let base_change = result.value - fronts[at];
                for (row_index, cycle_row) in cycle.cycle.rows.iter().enumerate() {
                    let row_ramp = weights.accepted_ramp_by_row[row_index];
                    let row_end_mass = cycle_row.ended.iter().sum::<f64>();
                    if row_ramp == 0.0 || row_end_mass == 0.0 {
                        continue;
                    }
                    for (k, &mass) in cycle_row.ended.iter().enumerate() {
                        if mass == 0.0 {
                            continue;
                        }
                        let to = cycle.targets[k].ok_or("Unknown: a cycle's accepted fills leave the calendar lattice")?;
                        if held[to].is_none() {
                            continue;
                        }
                        let coefficient = row_ramp * mass / row_end_mass;
                        row[to] += coefficient;
                    }
                }
                right[at] = base_change;
                local_weights[at] = Some(weights);
            }
            for at in 0..count {
                let row = &block[at * count..(at + 1) * count];
                if row.iter().any(|coefficient| !coefficient.is_finite() || *coefficient < 0.0) {
                    block_valid = false;
                }
            }
            // For a nonnegative B, I − B is a nonsingular M-matrix when a
            // positive witness w satisfies (I − B)w > 0. Solve the
            // represented system (I − B)w = 1, then verify that inequality
            // with outward intervals. This also covers coupled blocks whose
            // individual row sums reach or exceed one.
            let mut m_matrix = false;
            let mut system = Vec::new();
            let mut pivots = Vec::new();
            if block_valid {
                reserve_solver_items::<f64>(work, count)?;
                reserve_solver_items::<usize>(work, count)?;
                system.resize(count.saturating_mul(count), 0.0);
                pivots.reserve(count);
                for row in 0..count {
                    for column in 0..count {
                        system[row * count + column] =
                            f64::from(u8::from(row == column)) - block[row * count + column];
                    }
                }
                for column in 0..count {
                    let pivot = (column..count)
                        .max_by(|&left, &right| {
                            system[left * count + column]
                                .abs()
                                .total_cmp(&system[right * count + column].abs())
                        })
                        .ok_or("empty current-step Volterra block")?;
                    let diagonal = system[pivot * count + column];
                    if !diagonal.is_finite() || diagonal == 0.0 {
                        block_valid = false;
                        break;
                    }
                    pivots.push(pivot);
                    if pivot != column {
                        for entry in 0..count {
                            system.swap(column * count + entry, pivot * count + entry);
                        }
                    }
                    let diagonal = system[column * count + column];
                    for row in column + 1..count {
                        let multiplier = system[row * count + column] / diagonal;
                        system[row * count + column] = multiplier;
                        for entry in column + 1..count {
                            system[row * count + entry] -= multiplier
                                * system[column * count + entry];
                        }
                    }
                }
                block_valid &= system.iter().all(|value| value.is_finite());
            }
            if block_valid {
                let triangular_solve = |values: &mut [f64]| -> bool {
                    for (column, &pivot) in pivots.iter().enumerate() {
                        if pivot != column {
                            values.swap(column, pivot);
                        }
                    }
                    for row in 0..count {
                        for column in 0..row {
                            values[row] -= system[row * count + column] * values[column];
                        }
                    }
                    for row in (0..count).rev() {
                        for column in row + 1..count {
                            values[row] -= system[row * count + column] * values[column];
                        }
                        values[row] /= system[row * count + row];
                    }
                    values.iter().all(|value| value.is_finite())
                };
                let largest_successor_count = quoting.iter().filter_map(|&at| held[at].as_ref())
                    .map(|cycle| cycle.targets.len()).max().unwrap_or(0);
                reserve_solver_items::<(f64, f64)>(work, largest_successor_count)?;
                let mut successors = Vec::with_capacity(largest_successor_count);
                let mut certify_witness = |witness: &[f64]| -> Result<bool> {
                    if witness.len() != count
                        || witness.iter().any(|weight| !weight.is_finite() || *weight <= 0.0)
                    {
                        return Ok(false);
                    }
                    for at in 0..count {
                        let Some(cycle) = held[at].as_ref() else {
                            continue;
                        };
                        let weights = local_weights[at]
                            .as_ref()
                            .ok_or("calendar lost a quote's implicit weights")?;
                        let mut product = weights.rejected_ramp
                            .mul(Interval::point(witness[at]))?;
                        if weights.accepted_ramp_by_successor_by_row.len() != cycle.cycle.rows.len()
                            || weights.accepted_ramp_by_row.len() != cycle.cycle.rows.len()
                            || weights.accepted_ramp_by_successor_by_row.iter()
                                .any(|caps| caps.len() != cycle.targets.len())
                        {
                            return Err("calendar allocation-conditioned ramp bounds differ from cycle successors".into());
                        }
                        for (row_index, &row_ramp) in weights.accepted_ramp_by_row.iter().enumerate() {
                            let caps = weights.accepted_ramp_by_successor_by_row.get(row_index)
                                .ok_or("calendar lost allocation-conditioned successor ramp bounds")?;
                            successors.clear();
                            for (successor, target) in cycle.targets.iter().enumerate() {
                                let Some(to) = *target else { continue };
                                let cap = caps[successor];
                                if held[to].is_some() && cap > 0.0 {
                                    successors.push((witness[to], cap));
                                }
                            }
                            successors.sort_by(|left, right| right.0.total_cmp(&left.0));
                            let mut remaining = row_ramp;
                            let mut row_product = Interval::point(0.0);
                            for &(successor_weight, cap) in successors.iter() {
                                let allocated = remaining.min(cap);
                                if allocated == 0.0 {
                                    continue;
                                }
                                row_product = row_product.add(
                                    Interval::point(allocated)
                                        .mul(Interval::point(successor_weight))?,
                                )?;
                                remaining = (remaining - allocated).max(0.0);
                            }
                            product = product.add(row_product)?;
                        }
                        if Interval::point(witness[at]).sub(product)?.lower <= 0.0 {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                };
                let witness_work = quoting.iter().filter_map(|&at| held[at].as_ref())
                    .fold(count.max(1), |total, cycle| {
                        let successors = cycle.targets.len();
                        let levels = usize::BITS as usize
                            - successors.max(1).saturating_sub(1).leading_zeros() as usize;
                        total
                            .saturating_add(successors.saturating_mul(cycle.cycle.rows.len())
                                .saturating_mul(levels.saturating_add(3)))
                            .saturating_add(cycle.cycle.rows.len())
                    });
                work.charge(witness_work)?;
                let mut witness = vec![1.0_f64; count];
                m_matrix = certify_witness(&witness)?;
                if !m_matrix {
                    work.charge(witness_work)?;
                    m_matrix = triangular_solve(&mut witness)
                        && certify_witness(&witness)?;
                }
                if m_matrix {
                    solution.copy_from_slice(&right);
                    m_matrix = triangular_solve(&mut solution);
                }
            }
            if !m_matrix {
                let time_resolution = 4.0 * f64::EPSILON * time;
                if taken <= time_resolution || taken <= 2.0 * afforded.max(f64::MIN_POSITIVE) {
                    return Err(format!("Unknown: current-step Volterra block has no strict M-matrix certificate at {time:.6} s left, step {taken:.3e} s").into());
                }
                step = 0.5 * taken;
                ceiling = ceiling.min(step);
                ceiling_until = time + band_window;
                retry = true;
                continue;
            }
            let mut base_values = vec![0.0; count];
            for &at in &quoting {
                let result = evaluated[at].as_mut().ok_or("calendar lost a quote evaluation")?;
                base_values[at] = result.value;
                result.value = fronts[at] + solution[at];
                changes[at] = Interval::point(result.value).sub(Interval::point(fronts[at]))?;
            }
            let magnitude = |value: Interval| value.lower.abs().max(value.upper.abs());
            let mut defect = vec![0.0_f64; count];
            let mut chord_defect = vec![0.0_f64; count];
            for &at in &quoting {
                let (Some(cycle), Some(result)) = (held[at].as_ref(), evaluated[at].as_mut()) else { continue };
                let weights = local_weights[at].as_ref().ok_or("calendar lost a quote's implicit weights")?;
                let rejection = weights.rejected_ramp;
                let widened = weights.widened_rejected_ramp;
                // Reprice the endpoint against every accepted successor
                // distribution allowed by the row- and successor-specific
                // ramp bounds. The candidate block's coefficients do not
                // enter this residual enclosure.
                let accepted_read = accepted_ramp_read_bounds(
                    weights,
                    &cycle.targets,
                    &held,
                    &changes,
                    work,
                )?;
                let base_residual = Interval::point(base_values[at])
                    .sub(Interval::point(result.value))?
                    .add(accepted_read)?;
                let endpoint_residual = |weight: Interval| -> Result<f64> {
                    Ok(magnitude(base_residual.add(weight.mul(changes[at])?)?))
                };
                let numerical = endpoint_residual(rejection)?;
                defect[at] = numerical;
                let extra = Interval::point(endpoint_residual(widened)?)
                    .sub(Interval::point(numerical))?.max(Interval::point(0.0));

                // On the step, the gap between a shifted ramp and
                // its endpoint chord is at most both its endpoint
                // exposure and its complement. Apply this directly
                // to the correction without dividing by the step a
                // second time to price a slope change.
                let complement = Interval::point(cycle.law.rejected)
                    .sub(Interval::point(rejection.lower))?.upper;
                let gap = rejection.upper.min(complement);
                chord_defect[at] = Interval::point(magnitude(accepted_read)).add(
                    Interval::point(gap).scale(magnitude(changes[at]))?
                )?.upper;
                let wide_complement = Interval::point(cycle.law.rejected)
                    .sub(Interval::point(widened.lower))?.upper;
                let gap_extra = Interval::point(widened.upper.min(wide_complement))
                    .sub(Interval::point(gap))?.max(Interval::point(0.0));
                result.statistical = Interval::point(result.statistical)
                    .add(extra.max(Interval::point(0.0)))?
                    .add(gap_extra.scale(magnitude(changes[at]))?)?.upper;
            }
            // The error system of the step (`error_bounds`).
            let lost_seconds = window.seconds * window.mass + window.beyond_seconds;
            let mut rows: Vec<Vec<ErrorEdge>> = vec![Vec::new(); count];
            let mut rest = vec![0.0_f64; count];
            let mut rho = vec![0.0_f64; count];
            let (mut moving, mut standing) = (0.0_f64, 0.0_f64);
            for &at in &quoting {
                let (Some(cycle), Some(result)) = (held[at].as_ref(), evaluated[at].as_mut()) else { continue };
                // Inside the step the published value is its chord; the
                // renewal equation's residual there vanishes at both ends
                // and its slope varies by the kinks of the values read, each
                // by the mass that ends at the ages that bring it into the
                // step: within a quarter of the step times the largest kink
                // times the most kinks one such stretch of ages holds
                // (`WindowRead::kink`).
                let mut kinks = 0.0;
                for (k, &mass) in result.masses.iter().enumerate() {
                    if mass <= 0.0 {
                        continue;
                    }
                    let to = cycle.targets[k].ok_or("Unknown: a cycle's fills leave the calendar lattice")?;
                    let read = reads[to].as_ref().ok_or("calendar lost a state's read window")?;
                    kinks += mass * read.kink;
                    // Its ends inside the window have a mean age between
                    // its own less the tail's seconds and its own.
                    let high = result.means[k].min(read.span);
                    // E[σ; σ > W] ≤ W·P(σ > W) + ∫_W^T tail + ∫_T^∞ tail
                    // (`CycleWindow::beyond_last`); without a bound on the
                    // last part, the ends' mean age has none below.
                    let low = match window.beyond_last {
                        Some(last) => ((result.means[k] * mass - lost_seconds - last) / mass).clamp(0.0, high),
                        None if window.unresolved > 0.0 => 0.0,
                        None => ((result.means[k] * mass - lost_seconds) / mass).clamp(0.0, high),
                    };
                    let (known, weight) = error_reads[to].as_ref().map_or(((0.0, 0.0), 1.0), |read| (read.known(low), read.weight(low)));
                    rows[at].push(ErrorEdge { to, mass, low, high, known, weight });
                }
                // The lightest successors, while their mass together is a
                // rounding of the row's, read the largest bound of any
                // state instead of their own.
                rows[at].sort_by(|left, right| right.mass.total_cmp(&left.mass));
                while rows[at].last().is_some_and(|edge| rest[at] + edge.mass <= f64::EPSILON.sqrt()) {
                    rest[at] += rows[at].pop().map_or(0.0, |edge| edge.mass);
                }
                result.sources[INTERPOLATION] = Interval::point(taken).scale(0.25)?
                    .scale(kinks)?.add(Interval::point(chord_defect[at]))?.upper;
                result.sources[PREDICTOR] = defect[at];
                // The error system carries R[d̂] only (`CalendarOutput::
                // residuals`): the deviation's own evaluation, with the
                // step's interpolation and predictor (both of d̂: L has no
                // kink and is predicted exactly).
                let local = Interval::point(result.sources[INTERPOLATION])
                    .add(Interval::point(result.sources[PREDICTOR]))?;
                rho[at] = Interval::point(transients[at]).add(local)?.upper;
                moving = moving.max(local.upper);
                standing = standing.max(transients[at]);
            }
            let mut solved = bound.clone();
            for at in 0..count {
                if held[at].is_none() {
                    solved[at] = errors[at];
                }
            }
            // Some mean-age hulls give an entire unit of sensitivity
            // to the current step. Where the physical CDF proves this
            // cannot happen, use its two inside masses in the same
            // positive system. Keep the history envelope over all
            // reachable successors, including reads past the window.
            reserve_solver_items::<Option<StepErrorRead<'_>>>(work, count)?;
            let mut step_reads = vec![None; count];
            for &at in &quoting {
                let Some(weights) = local_weights[at].as_ref() else { continue };
                let Some(cycle) = held[at].as_ref() else { continue };
                let mut sensitivity = Interval::point(rest[at]);
                work.charge(rows[at].len().saturating_add(cycle.targets.len()))?;
                for edge in &rows[at] {
                    if held[edge.to].is_some() {
                        sensitivity = sensitivity.add(Interval::point(edge.mass).scale(edge.weight)?)?;
                    }
                }
                let inside = Interval::point(weights.accepted_inside)
                    .add(Interval::point(weights.rejected_inside))?;
                if sensitivity.upper >= 1.0 && inside.upper < 1.0 {
                    let past = cycle.targets.iter().flatten()
                        .map(|&to| ever[to].max(errors[to])
                            .max(error_reads[to].as_ref().map_or(0.0, |read| read.top)))
                        .fold(0.0_f64, f64::max);
                    if past.is_finite() {
                        step_reads[at] = Some(StepErrorRead {
                            past,
                            accepted: weights.accepted_inside,
                            rejected: weights.rejected_inside,
                            targets: &cycle.targets,
                        });
                    }
                }
            }
            let mut trial = steps.clone();
            let amplified = error_bounds(
                &quoting, &rows, &rest, &rho, &error_reads, &mut solved, &mut trial, &step_reads, work,
            )?;
            // A doubled step must not amplify the errors more than twice as
            // much per step (the same per second): else the step before it
            // stands as the ceiling.
            if let Some((before, amplification)) = grown.take()
                && amplified.is_none_or(|now| now > 2.0 * amplification)
            {
                ceiling = before;
                ceiling_until = time + band_window;
                step = before;
                continue;
            }
            let certified = amplified.is_some();
            // The step's own residual against what the gate resolves over
            // the span the recursion runs, at this rate, or the residual the
            // step leaves alone. The publication's recursion runs to `now`:
            // each step may leave resolution·Δ/(4·(now − origin)), a quarter
            // of the resolution in all. A band's runs to where its band is
            // narrow enough, not known ahead: over the level k of its span
            // estimate S_k = W·2^k each step may leave resolution·Δ/(4·S_k)
            // · W/S_k; the level covers at most S_k/2 seconds, so it leaves
            // at most resolution·2^{−k}/8, and every level together at most
            // a quarter of the resolution, wherever the band stops.
            let resolved = if inputs.band.is_some() {
                while (time - origin) + band_window > band_span {
                    band_span *= 2.0;
                }
                inputs.resolution * taken / (4.0 * band_span) * (band_window / band_span)
            } else {
                inputs.resolution * taken / (4.0 * (now - origin))
            };
            let target = resolved.max(0.5 * standing);
            let ratio = moving / target.max(f64::MIN_POSITIVE);
            // Halving must pay: after a halving the normalized residual must
            // fall by at least half. The allowance itself shrinks with the
            // step, so a first-order residual that shrinks at the same rate
            // does not justify finer steps. A kink the window keeps, or a
            // residual at the floor of interpolation or rounding, likewise
            // does not pay. It is never halved below
            // the rounding of the values themselves, where the values a
            // shorter step resolves are rounding and a shorter explicit
            // step is unstable, not more accurate. A step
            // not halved further is taken with its residual in its error.
            let rounding = 64.0 * f64::EPSILON * quoting.iter().map(|&at| values[at].abs()).fold(0.0_f64, f64::max);
            let pays = halved.is_none_or(|(_, before)| ratio <= 0.5 * before) && moving > rounding;
            let time_resolution = 4.0 * f64::EPSILON * time;
            let at_time_resolution = taken <= time_resolution;
            let can_halve = taken > afforded.max(f64::MIN_POSITIVE) * 2.0 && !at_time_resolution;
            if !certified && can_halve {
                step = 0.5 * taken;
                ceiling = ceiling.min(step);
                ceiling_until = time + band_window;
                retry = true;
            } else if certified && ratio > 1.0 && !crossing && (!pays || at_time_resolution) && let Some((before, _)) = halved {
                // Retry the last step size that was already certified. The
                // smaller step did not improve its normalized residual, so
                // retain that residual in the error and cross the unresolved
                // feature at the previously useful scale.
                step = before;
                crossing = true;
                retry = true;
            } else if certified && ratio > 1.0 && can_halve && pays && !crossing {
                halved = Some((taken, ratio));
                step = 0.5 * taken;
                retry = true;
            } else if !certified {
                return Err(format!("Unknown: calendar recursion stopped (could not enclose the error on a {taken:.3} s step with a positive upper solution) at {previous_time:.0} s left, before {now:.0} s: later values not computed; computed {} times",
                    output.times).into());
            } else {
                if quoting.iter().any(|&at| evaluated[at].as_ref().is_some_and(|result| !result.value.is_finite()) || !solved[at].is_finite()) {
                    return Err(format!("Unknown: calendar recursion stopped (values not finite at {time:.3} s left, step {taken:.3e} s): later values not computed").into());
                }
                steps = trial;
                // Taken above its target because halving stopped paying: the
                // next step crosses on; any step taken within its target
                // ends the crossing.
                crossing = ratio > 1.0 && (crossing || halved.is_some());
                if crossing
                    && next_mandatory > time
                    && funding_read_edges
                        .binary_search_by(|edge| edge.total_cmp(&next_mandatory))
                        .is_ok()
                {
                    // Cross the read-window kink at its known location.
                    step = next_mandatory - time;
                }
                if halved.take().is_none() && ratio < 0.25 && taken >= 0.999 * step && 2.0 * step <= ceiling {
                    grown = amplified.map(|amplification| (step, amplification));
                    step = (2.0 * step).min(0.5 * window.seconds);
                }
                for &at in &quoting {
                    let Some(result) = &evaluated[at] else { continue };
                    next[at] = result.value;
                    next_errors[at] = solved[at];
                    intervals[at] = solved[at];
                    for (total, part) in output.sources.iter_mut().zip(&result.sources) {
                        *total += part;
                    }
                    output.statistical = (output.statistical.0.max(result.statistical), output.statistical.1 + result.statistical);
                }
                output.evaluations += quoting.len();
                chained = amplified.unwrap_or(1.0);
                // The band's drift past its window (`Band::tail`): every
                // cycle's whole residual of the deviation, R[d̂] with the
                // step's interpolation and predictor (the non-homogeneous
                // part of d's equation; R[L]'s is the far part,
                // `CalendarOutput::residuals`), not only the tail past the
                // read window.
                tail_residual = quoting.iter().map(|&at| rho[at]).fold(0.0_f64, f64::max);
                bound = solved;
                // The Waiting comparison and later steps read the solved
                // publication. Reuse the already assembled history knots.
                let mut published_reads = reads;
                for &to in &quoting {
                    let (Some((points, error)), Some(result)) = (windows[to].as_mut(), evaluated[to].as_ref()) else { continue };
                    work.charge(points.len().saturating_mul(4))?;
                    points[0].1 = deviation(to, time, result.value);
                    published_reads[to] = Some(WindowRead::of(points, inputs.gain[to], *error, taken));
                }
                for (to, read) in published_reads.iter().enumerate() {
                    let Some(read) = read else { continue };
                    slope_bound = slope_bound.max(read.slopes.0.abs()).max(read.slopes.1.abs());
                    deviation_slope_bound = deviation_slope_bound
                        .max((read.slopes.0 - inputs.gain[to]).abs())
                        .max((read.slopes.1 - inputs.gain[to]).abs());
                }
                last_reads = published_reads;
                last_masses = evaluated;
                last_whole = true;
                whole_steps += 1;
                step_time += began.elapsed();
            }
        }
        if retry {
            continue;
        }
        if !next.iter().chain(&next_errors).all(|value| value.is_finite()) {
            return Err("Unknown: calendar values are not finite".into());
        }
        for at in 0..count {
            lows[at] = lows[at].min(next[at]);
            highs[at] = highs[at].max(next[at]);
            let deviated = deviation(at, time, next[at]);
            deviation_lows[at] = deviation_lows[at].min(deviated);
            deviation_highs[at] = deviation_highs[at].max(deviated);
            segment[at] = segment[at].max(intervals[at]);
            ever[at] = ever[at].max(intervals[at]);
        }
        previous_values = std::mem::replace(&mut values, next);
        errors = next_errors;
        output.times += 1;
        work.charge(count)?;
        reserve_solver_items::<f64>(work, (history.times.len() + 1).saturating_mul(3 * count).saturating_add(inside.len().saturating_mul(count)))?;
        history.push(inputs, time, &values, &errors, &intervals, time - reach_back);
        if let Some(request) = &inputs.band && last_whole && time - (window.seconds + post_last) >= origin {
            // The band of d over the read window that ends here (`Band`):
            // the recursion stops where the widest is within the width
            // requested, or where no later one can be narrower than the
            // narrowest so far (twice the least error bound of a quoting
            // state on the window, which the later windows' are not below).
            work.charge(history.times.len().saturating_mul(count))?;
            if let Some(bands) = history.band(inputs, request.groups, count, time - (window.seconds + post_last)) {
                let of = |at: usize| bands[request.groups[at].unwrap_or(count)];
                // Judged on the states with a set of their own (a state
                // that can reach several classes has every state's band).
                let own = request.groups.iter().any(Option::is_some);
                let (mut width, mut amplitude, mut floor) = (0.0_f64, 0.0_f64, 0.0_f64);
                for at in (0..count).filter(|&at| !own || request.groups[at].is_some()) {
                    let band = of(at);
                    width = width.max(band[1] - band[0]);
                    amplitude = amplitude.max(band[3] - band[2]);
                    if band[4].is_finite() {
                        floor = floor.max(2.0 * band[4]);
                    }
                }
                if best.as_ref().is_none_or(|best| width < best.width) {
                    best = Some(Band {
                        time, middle: (0..count).map(|at| 0.5 * (of(at)[0] + of(at)[1])).collect(),
                        half: (0..count).map(|at| 0.5 * (of(at)[1] - of(at)[0])).collect(),
                        tail: match request.kind {
                            BandKind::Transient => tail_residual,
                            // Φ = K Φ: only the mass a cycle reads beyond its
                            // read window (and the part with no end read)
                            // reads values outside the band, anywhere in
                            // the range Φ took since the settlement, within
                            // its errors.
                            BandKind::UnitResponse => (window.mass + window.unresolved) * (
                                deviation_highs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                                    - deviation_lows.iter().copied().fold(f64::INFINITY, f64::min)
                                    + 2.0 * ever.iter().copied().fold(0.0_f64, f64::max)),
                        } * chained / taken, resolved: width <= request.width, width, amplitude,
                        steps: whole_steps,
                    });
                }
                if width <= request.width || best.as_ref().is_some_and(|best| floor >= best.width) {
                    break;
                }
                // The band no longer narrowing: one read window W after the
                // last mark, the narrowest band must have fallen by at least
                // half of the narrowest at the mark (the test a halved step
                // must meet to pay, `pays`: the first order of what it
                // resolves); else the recursion stops there and the band it
                // has is published, not resolved (its width is what it is;
                // `Band::resolved`).
                let narrowest = best.as_ref().map_or(f64::INFINITY, |best| best.width);
                match band_mark {
                    None => band_mark = Some((time, narrowest)),
                    Some((marked, width_then)) if time - marked >= band_window => {
                        if !(narrowest <= 0.5 * width_then) {
                            break;
                        }
                        band_mark = Some((time, narrowest));
                    }
                    Some(_) => {}
                }
            }
        }
        if time >= low {
            // Published: the read window's start, the clock, every
            // settlement, the cut cycles' times, and otherwise the times
            // the published spacing apart; the others bound the band.
            let due = output.nodes.last().is_none_or(|&last| time - last >= spacing);
            if time == low || time == now || inputs.funding.iter().any(|(at, _)| *at == time) || cut || due {
                publish(&mut output, &mut inside, &mut segment, time, &values, &errors, work)?;
            } else {
                inside.push((time, values.clone()));
            }
        } else {
            segment.iter_mut().for_each(|error| *error = 0.0);
        }
        if time == now {
            let span = time - previous_time;
            output.at_now = values.clone();
            output.slope = (0..count).map(|at| if span > 0.0 { (values[at] - previous_values[at]) / span } else { inputs.gain[at] }).collect();
        }
        previous_time = time;
    }
    output.whole_seconds = step_time.as_secs_f64();
    output.residuals = line_residuals(inputs, now, work)?;
    if inputs.band.is_some() {
        output.band = best;
        return Ok(output);
    }
    if output.at_now.len() != count || output.nodes.len() < 2 {
        return Err("calendar values lack the current time".into());
    }
    if output.scores.iter().chain(&output.value_errors).chain(&output.errors).flatten().any(|value| !value.is_finite()) {
        return Err("Unknown: calendar values are not finite".into());
    }
    // Each quote's advantage at the clock over waiting at its state through
    // the same clock (`CalendarOutput::advantages`), where its cycle was
    // read whole.
    if last_whole {
        let ranges: Vec<f64> = reaches.iter().map(|reach| {
            let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &to| (low.min(deviation_lows[to]), high.max(deviation_highs[to])));
            (high - low).max(0.0) + cash_bound * 2.0
        }).collect();
        let floor_time = inputs.start.as_ref().map_or(0.0, |start| start.below[0].0);
        let span = (window.seconds + post_last).min(now - floor_time);
        let settled_inside: Vec<_> = inputs.funding.iter()
            .filter(|(at, _)| now - span < *at && *at <= now && *at > 0.0).map(|(at, cash)| (now - *at, cash)).collect();
        for &at in &quoting {
            let (Some(cycle), Some(own)) = (held[at].as_ref(), last_masses[at].as_ref()) else { continue };
            let compared = evaluate_cycle(inputs, cycle, at, now, &last_reads, &settled_inside, ranges[at], slope_bound, Against::Waiting, work)?;
            // Both sides read the same published values: the mass that
            // leaves the state reads its successor's error and the state's
            // own at the same time; the mass that stays compares nothing.
            let read: f64 = compared.masses.iter().zip(&cycle.targets)
                .filter_map(|(mass, to)| to.filter(|&to| to != at).map(|to| {
                    let over = |state: usize| errors[state].max(last_reads[state].as_ref().map_or(0.0, |read| read.error));
                    mass * (over(to) + over(at))
                })).sum();
            output.advantages[at] = Some((compared.value, compared.sources.iter().sum::<f64>() + read + own.sources[PREDICTOR]));
        }
    }
    Ok(output)
}

/// The value of a quoting state `at` at `time` left and its error, from its
/// cycle truncated at the node cells below `time` (`node` = the number of
/// nodes at or below it).
#[allow(clippy::too_many_arguments)]
fn quote_value(
    inputs: &CalendarInputs<'_>, cycle: &ReferenceCycle, law: &CycleTimeLaw,
    at: usize, time: f64, previous_time: f64,
    values: &[f64], errors: &[f64], history: &History, nodes: &[f64], node: usize, last_read: usize, left_over: f64,
    holding_bound: f64, value_range: f64, index_of: &dyn Fn(i64) -> Option<usize>,
    amplitude: &dyn Fn(usize, f64) -> f64, work: &mut dyn SolverWork,
) -> Result<(f64, f64)> {
    let q = inputs.lots[at];
    let side = i64::from(cycle.side);
    let width = law.width;
    let target = |k: usize| -> Result<usize> {
        index_of(q + side * k as i64).ok_or_else(|| "Unknown: a cycle's fills leave the calendar lattice".into())
    };
    // The value of state `to` at `when` left and its error: the history, or
    // the current time's previous value inside the step being computed.
    let read = |to: usize, when: f64, left_limit: bool| -> (f64, f64) {
        if when == 0.0 {
            return (inputs.terminal_value_at_zero(to), 0.0);
        }
        if when > previous_time || (when == previous_time && !left_limit) {
            // Inside the step being computed: the previous time's deviation
            // on the affine line, within the step's amplitude.
            let step = time - previous_time;
            return (values[to] + inputs.gain[to] * (when - previous_time), errors[to] + amplitude(to, step));
        }
        history.read(inputs, to, when, left_limit, amplitude)
            .or_else(|| inputs.start.as_ref().and_then(|start| start.read(inputs.gain, to, when)))
            .unwrap_or((values[to], errors[to] + value_range))
    };
    let mut value = 0.0;
    let mut error = Interval::point(0.0);
    let mut add_error = |bound| -> Result<()> {
        error = error.add(Interval::point(bound))?;
        Ok(())
    };
    // The node at or below the elapsed time `time` (the cycle started at
    // `time` left): its truncation, and the cell up to the next node.
    let below = node.checked_sub(1);
    let truncation = below.map(|h| &cycle.truncated[h]);
    // Reward to min(σ, time) and the ends inside each node cell.
    if let Some(cut) = truncation {
        value += inputs.cycle_reward(cut.profit, cut.requests, cut.capital_seconds)?;
        // An inventory the cycle neither ends at nor passes may lie outside
        // the lattice (an order whose largest fill leaves it): only the
        // successors with mass or holding are read.
        for k in (0..width).filter(|&k| cut.holding[k] != 0.0) {
            value += inputs.holding[target(k)?] * cut.holding[k];
        }
        add_error(cut.error.money)?;
        for (weight, bound) in [
            (inputs.request_weight.abs(), cut.error.requests),
            (inputs.capital_weight.abs(), cut.error.capital_seconds),
            (holding_bound, cut.error.seconds),
            (value_range, cut.error.mass_without_reads),
        ] {
            add_error(Interval::point(bound).scale(weight)?.upper)?;
        }
    } else {
        // Before the first node only the Post has happened.
        value += inputs.cycle_reward(0.0, 1.0, 0.0)?;
    }
    // E[min(σ, v)] = Σ_k holding_k(v) and the running mass at v, per node
    // (the start: 0 and 1).
    let minimum = |h: Option<usize>| h.map_or(0.0, |h| cycle.truncated[h].holding.iter().sum::<f64>());
    let running = |h: Option<usize>| h.map_or(1.0, |h| cycle.truncated[h].running.iter().sum::<f64>());
    // Only adjacent cells are needed for summation by parts. Keep the
    // payment ranges of those cells and reuse their buffers.
    let cells = node.min(last_read + 1);
    let payment_width = if cells > 1 { width } else { 0 };
    reserve_solver_items::<Option<Interval>>(work, payment_width.saturating_mul(2))?;
    let mut previous_payments = vec![None::<Interval>; payment_width];
    let mut cell_payments = vec![None::<Interval>; payment_width];
    for h in 0..cells {
        let lower = if h == 0 { None } else { Some(&cycle.truncated[h - 1]) };
        let cut = &cycle.truncated[h];
        let (cell_start, cell_end) = (if h == 0 { 0.0 } else { nodes[h - 1] }, nodes[h]);
        // The ends inside the cell (#407 P0 A): successor k's mass p_k and
        // its first moment m_k = E[σ; σ ∈ cell, F = k] are a measure on the
        // cell, the moments' sum known, M = ΔE[σ; σ ≤ v] with
        // E[σ; σ ≤ v] = E[min(σ, v)] − v·R(v) (within the truncation's
        // seconds and mass errors), each m_k only within p_k·[c_{h−1}, c_h]:
        // no successor is given the row's common mean time. Each read V_k
        // is the chord of its deviation d = V − g t over the cell's read
        // interval plus the residual off that chord (`cell_reads`): on the
        // chord V_k(t − s) = A_k − β_k s, so ∫ V_k K_k(ds) = p_k A_k − β_k m_k
        // exactly, and Σ_k β_k m_k ranges over the moments the measure
        // allows (`moment_range`); the residual, each p_k within its least
        // and largest, and the reads' own errors are the rest.
        let ended_by = |h: Option<usize>, v: f64| minimum(h) - v * running(h);
        let moment = ended_by(Some(h), cell_end) - ended_by(h.checked_sub(1), cell_start);
        let mass_error = |node: &CycleTruncation| node.error.mass_without_reads + node.running_error;
        let moment_error = cut.error.seconds + cell_end * mass_error(cut)
            + lower.map_or(0.0, |lower| lower.error.seconds + cell_start * mass_error(lower))
            + law.moment_placement(h)
            + h.checked_sub(1).map_or(0.0, |prior| law.moment_placement(prior));
        let mut slopes = Vec::with_capacity(width);
        let mut weighted_moment = 0.0;
        cell_payments.fill(None);
        let read_low = calendar_time_difference(time, cell_end)?.lower.max(0.0);
        let read_high = calendar_time_difference(time, cell_start)?.upper.max(0.0);
        for k in 0..width {
            let (mass, moment) = law.cell(h, k);
            let uncertain = law.mass_error(h, k) > 0.0
                || h.checked_sub(1).is_some_and(|prior| law.mass_error(prior, k) > 0.0);
            if mass <= 0.0 && !uncertain {
                continue;
            }
            let to = target(k)?;
            let reads = cell_reads(
                history, inputs.gain[to], read_low, read_high, time, &inputs.funding,
                &|when, left_limit| read(to, when, left_limit),
            );
            work.charge(reads.points.saturating_mul(inputs.funding.len().saturating_add(1)))?;
            if uncertain && cells > 1 {
                let chord = Interval::new(cell_start, cell_end)?.scale(reads.slope)?;
                let payment = Interval::point(reads.intercept).sub(chord)?
                    .add(Interval::new(reads.residual.0, reads.residual.1)?)?
                    .add(Interval::new(-reads.error, reads.error)?)?;
                cell_payments[k] = Some(payment);
                if let Some(prior) = h.checked_sub(1) {
                    let half = law.mass_error(prior, k);
                    if half > 0.0 {
                        let previous = previous_payments[k].ok_or("calendar lost an adjacent uncertain cycle cell")?;
                        let joined = previous.hull(payment);
                        let span = Interval::point(joined.upper).sub(Interval::point(joined.lower))?;
                        add_error(span.scale(half)?.upper)?;
                    }
                }
            }
            if mass > 0.0 {
                value += mass * (reads.intercept + 0.5 * (reads.residual.0 + reads.residual.1));
                add_error(mass * (0.5 * (reads.residual.1 - reads.residual.0) + reads.error))?;
                slopes.push((reads.slope, mass));
                weighted_moment += reads.slope * moment;
            }
        }
        std::mem::swap(&mut previous_payments, &mut cell_payments);
        let (least, largest) = moment_range(&slopes, cell_start, cell_end, (moment - moment_error, moment + moment_error));
        // The central read uses the published successor's moment. Until
        // every integration error has an enclosure, retain the feasible
        // range of all moment allocations for the error about that read.
        value -= weighted_moment;
        add_error((weighted_moment - least).abs().max((largest - weighted_moment).abs()))?;
    }
    // The last cumulative read shifts mass between completed cycles and
    // still-running orders. Their payments include different obligations.
    if let Some(last) = cells.checked_sub(1) {
        let cut = &cycle.truncated[last];
        let flight = per_order(cut, inputs.request_weight, inputs.capital_weight, holding_bound);
        let span = Interval::point(value_range).add(Interval::point(flight))?;
        for k in 0..width {
            let half = law.mass_error(last, k);
            if half > 0.0 {
                add_error(span.scale(half)?.upper)?;
            }
        }
    }
    // Ends past the last node read (or the last the queue stage computed):
    // their mass at the largest value range, and the flights of the orders
    // still running there (#660 review N3).
    if nodes.get(last_read).is_some_and(|&last| time > last) {
        add_error(left_over * (value_range + per_order(&cycle.truncated[last_read], inputs.request_weight, inputs.capital_weight, holding_bound)))?;
    }
    // Still running at `time` (the elapsed time since the Post): closed at
    // the authorization end through the terminal flight, then G.
    if let Some(cut) = truncation {
        let mut terminal_value = inputs.cycle_reward(
            cut.terminal_profit, cut.terminal_requests, cut.terminal_capital_seconds,
        )?;
        for k in (0..width).filter(|&k| cut.terminal[k] != 0.0 || cut.terminal_holding[k] != 0.0) {
            let to = target(k)?;
            terminal_value += cut.terminal[k] * inputs.terminal[to] + inputs.holding[to] * cut.terminal_holding[k];
        }
        value += terminal_value;
        // The cell from the node below to `time` (none when `time` is that
        // node).
        if let (Some(h), Some(next)) = (below, cycle.truncated.get(node))
            && nodes[h] < time
        {
            let bound = cell_bound(&cycle.truncated[h], next, inputs.request_weight, inputs.capital_weight, holding_bound);
            add_error(bound.reward + bound.terminal + (bound.ended + bound.running) * value_range)?;
        }
    } else if let Some(first) = cycle.truncated.first() {
        // Before the first node: the whole first cell is unresolved.
        let start = CycleTruncation {
            seconds: 0.0, running: { let mut running = vec![0.0; width]; if width > 0 { running[0] = 1.0; } running }, unanswered_rejection: 0.0,
            ended: vec![0.0; width], ended_seconds: vec![0.0; width], profit: 0.0, requests: 1.0, capital_seconds: 0.0, holding: vec![0.0; width],
            terminal: vec![0.0; width], terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
            terminal_holding: vec![0.0; width], filled_lots: 0.0, price_moves: 0.0, recede_moves: 0.0,
            terminal_filled_lots: 0.0, terminal_price_moves: 0.0, error: Default::default(),
            // Nothing has ended at zero elapsed time: exact.
            ended_error: vec![0.0; width], running_error: 0.0,
            // The flight's per-order bounds hold at every node alike.
            terminal_order_money: first.terminal_order_money, terminal_order_seconds: first.terminal_order_seconds,
            terminal_order_capital_seconds: first.terminal_order_capital_seconds,
        };
        let bound = cell_bound(&start, first, inputs.request_weight, inputs.capital_weight, holding_bound);
        value += inputs.terminal[at];
        add_error(bound.reward + bound.terminal + (bound.ended + bound.running + 1.0) * value_range)?;
    }
    // Funding settled while the cycle runs, whether or not `time` has
    // reached the first node (#663 012cc792: a settlement before the first
    // node was not booked): on the inventory held at the settlement (the
    // ends before it carry it in their own values).
    for (settlement, cash) in &inputs.funding {
        let settlement = *settlement;
        if !(0.0 <= settlement && settlement <= time) {
            continue;
        }
        // A settled cycle reads this cash in its successor, including
        // at the operating endpoint. A cycle still running at that endpoint
        // reads disposal cash directly, so book its pre-disposal Funding here.
        work.charge(width.saturating_mul(3))?;
        let elapsed = calendar_time_difference(time, settlement)?;
        // Compare conservatively with the lower end. If the enclosed
        // difference straddles a node, the following cell bound accounts
        // for either side of that endpoint.
        let held_at = nodes.partition_point(|&node| node <= elapsed.lower).checked_sub(1);
        let held = held_at.map(|h| &cycle.truncated[h]);
        let running: &[f64] = held.map_or(&[][..], |held| &held.running);
        let origin = cash.at(q);
        let base = if held.is_none() { origin } else { 0.0 };
        let step = cash.max_step(q, side, width);
        let largest = (0..width).map(|k| cash.at(q + side * k as i64).abs()).fold(0.0, f64::max);
        value += base + running.iter().enumerate().map(|(k, mass)| mass * cash.at(q + side * k as i64)).sum::<f64>();
        if held.is_none() && elapsed.upper > 0.0
            && let Some(first) = cycle.truncated.first()
        {
            // Before the first node the initial inventory is booked; the
            // inventory may have moved by the lots filled by the first node,
            // or left the cycle with its ended mass and the law's own error.
            let ended = first.ended.iter().sum::<f64>();
            add_error(step * first.filled_lots + largest * (ended + 2.0 * (first.error.mass_without_reads + first.running_error)))?;
        }
        let mass_error = |cut: &CycleTruncation| cut.error.mass_without_reads + cut.running_error;
        if let Some(h) = held_at {
            let current = &cycle.truncated[h];
            add_error(largest * mass_error(current))?;
            if elapsed.upper > nodes[h] {
                if let Some(next) = cycle.truncated.get(h + 1) {
                    let bound = cell_bound(current, next, 0.0, 0.0, 0.0);
                    add_error(largest * (2.0 * bound.running + mass_error(next)))?;
                } else {
                    add_error(2.0 * largest * running.iter().sum::<f64>())?;
                }
            }
        }
        // The settlement up to `funding_window` earlier: the lots filled
        // between the node at or below u − w and the first at or above u
        // may or may not be held at it (every lot the order has past the
        // last node).
        if inputs.funding_window > 0.0 {
            let filled = |h: Option<usize>| h.map_or(0.0, |h| cycle.truncated[h].filled_lots);
            let earliest_time = calendar_time_difference(elapsed.lower, inputs.funding_window)?;
            let earliest = nodes.partition_point(|&node| node <= earliest_time.lower).checked_sub(1);
            let latest = nodes.partition_point(|&node| node < elapsed.upper);
            let moved = if latest < cycle.truncated.len() { filled(Some(latest)) - filled(earliest) } else { (width - 1) as f64 };
            add_error(step * moved.max(0.0))?;
            // A cycle may also have ended between the two settlement
            // times, moving cash between this term and the successor read.
            let ended = |h: Option<usize>| h.map_or(0.0, |h| cycle.truncated[h].ended.iter().sum::<f64>());
            let departed = if latest < cycle.truncated.len() {
                let cut = &cycle.truncated[latest];
                (ended(Some(latest)) - ended(earliest)).max(0.0) + mass_error(cut)
                    + earliest.map_or(0.0, |h| mass_error(&cycle.truncated[h]))
            } else {
                (1.0 - ended(earliest)).max(0.0)
                    + earliest.map_or(0.0, |h| mass_error(&cycle.truncated[h]))
            };
            add_error(largest * departed.min(1.0))?;
        }
    }
    Ok((value, error.upper))
}

/// Enclose the accepted-branch correction from the allocation-conditioned
/// successor ramp caps. Each row may place at most its ramp mass among the
/// successors, with each successor limited by its own cap. Zero mass is
/// allowed because the ramp is an upper bound, not an identified total.
fn accepted_ramp_read_bounds(
    weights: &CycleStepWeights,
    targets: &[Option<usize>],
    held: &[Option<CycleAt<'_>>],
    changes: &[Interval],
    work: &mut dyn SolverWork,
) -> Result<Interval> {
    if weights.accepted_ramp_by_row.len() != weights.accepted_ramp_by_successor_by_row.len()
        || weights.accepted_ramp_by_row.iter().any(|ramp| !ramp.is_finite() || *ramp < 0.0)
        || weights.accepted_ramp_by_successor_by_row.iter().any(|caps| {
            caps.len() != targets.len()
                || caps.iter().any(|cap| !cap.is_finite() || *cap < 0.0)
        })
        || changes.len() != held.len()
        || targets.iter().flatten().any(|&to| to >= held.len())
    {
        return Err("calendar has invalid allocation-conditioned successor ramp bounds".into());
    }

    let successor_count = weights.accepted_ramp_by_successor_by_row
        .iter().fold(0_usize, |count, caps| count.saturating_add(caps.len()));
    let sort_levels = |length: usize| {
        usize::BITS as usize - length.max(1).saturating_sub(1).leading_zeros() as usize
    };
    let sorting_work = weights.accepted_ramp_by_successor_by_row.iter()
        .fold(0_usize, |work, caps| {
            work.saturating_add(
                caps.len().saturating_mul(sort_levels(caps.len())).saturating_mul(2),
            )
        });
    work.charge(successor_count.saturating_add(sorting_work))?;
    reserve_solver_items::<(f64, f64, f64)>(work, targets.len())?;
    let mut successors = Vec::with_capacity(targets.len());
    let (mut lower, mut upper) = (Interval::point(0.0), Interval::point(0.0));

    for (row_ramp, caps) in weights.accepted_ramp_by_row.iter()
        .zip(&weights.accepted_ramp_by_successor_by_row)
    {
        successors.clear();
        for (&target, &cap) in targets.iter().zip(caps) {
            let Some(to) = target else { continue };
            let change = if held[to].is_some() { changes[to] } else { Interval::point(0.0) };
            if cap > 0.0 {
                successors.push((change.lower, change.upper, cap));
            }
        }

        successors.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut remaining = *row_ramp;
        for &(least, _, cap) in &successors {
            if least >= 0.0 || remaining == 0.0 {
                break;
            }
            let mass = remaining.min(cap);
            lower = lower.add(Interval::point(mass).mul(Interval::point(least))?)?;
            remaining = (remaining - mass).max(0.0);
        }

        successors.sort_unstable_by(|left, right| right.1.total_cmp(&left.1));
        remaining = *row_ramp;
        for &(_, greatest, cap) in &successors {
            if greatest <= 0.0 || remaining == 0.0 {
                break;
            }
            let mass = remaining.min(cap);
            upper = upper.add(Interval::point(mass).mul(Interval::point(greatest))?)?;
            remaining = (remaining - mass).max(0.0);
        }
    }
    Interval::new(lower.lower, upper.upper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::inventory::solver_resource_exhausted;
    use super::super::kernel::{
        CycleRow, FirstReviewMeasure, FirstReviewTimeLaw, FlightSlack, PostDelay,
        QueueTimeRow, RejectionLaw,
    };

    /// No whole cycle is read in a test near the operating end.
    const NO_WINDOW: CycleWindow = CycleWindow { seconds: 1.0, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() };

    /// Every row accepted, nothing rejected.
    fn accepted() -> CycleAllocation {
        CycleAllocation { accepted: vec![1.0], rejected: 0.0, rejected_seconds: 0.0 }
    }

    /// A cycle of one accepted row with the given ends (mass, E[σ; end]) by
    /// lots filled and seconds at each inventory, no reward, no rejection
    /// and no command delay; `truncated` its nodes.
    fn cycle_of(ended: &[(f64, f64)], holding: &[f64], truncated: Vec<CycleTruncation>) -> ReferenceCycle {
        let first_end = ended.iter()
            .filter(|(mass, _)| *mass > 0.0)
            .map(|(mass, seconds)| seconds / mass)
            .fold(f64::INFINITY, f64::min)
            .min(1.0);
        ReferenceCycle {
            side: 1,
            first_review_time: FirstReviewTimeLaw {
                rate: 0.0,
                excitation: Vec::new(),
                decays: Vec::new(),
                normalization: 1.0,
                rows: vec![FirstReviewMeasure {
                    probability: 1.0,
                    support_upper_seconds: first_end,
                    time_row: QueueTimeRow {
                        lower_seconds: 0.0,
                        baseline: 1.0 / first_end,
                        coefficients: Vec::new(),
                        change_ticks: 0.0,
                        carried_ticks: 0.0,
                        atom: 0.0,
                    },
                }],
            },
            receipt_thinning: 0.0,
            receipt_resolution: 0.0,
            split_fee_width: 0.0,
            rows: vec![CycleRow {
                probability: 1.0, ended: ended.iter().map(|end| end.0).collect(), ended_seconds: ended.iter().map(|end| end.1).collect(),
                holding: holding.to_vec(), profit: 0.0, requests: 0.0, capital_seconds: 0.0,
                flight: FlightSlack::default(), flight_fills: vec![0.0; ended.len()],
                thinned: FlightSlack::default(), thinned_fills: vec![0.0; ended.len()],
                unanswered: 0.0,
            }],
            rejection: RejectionLaw {
                share: super::super::interval::Interval::point(0.0), clock: Vec::new(), tail: (0.0, 0.0, None),
                fixed: true, margin: 0.0,
            },
            review_seconds: 1.0,
            post: PostDelay { seconds: (0.0, 0.0), widened: 0.0, last: 0.0, never: 0.0 },
            unanswered: 0.0, cancel_resolution: 0.0,
            truncated,
        }
    }

    /// #660 review: a recursion its deadline stops before any calendar time
    /// is computed must not extend the reference line with no error. One
    /// state with zero terminal value whose reference gain is 1 per second
    /// (a cycle that pays 1 only after a deterministic 1 s completion): its
    /// exact value at 0.5 s left is 0, and an affine extension would publish
    /// 0.5 with the zero range of the values computed (the terminal one).
    #[test]
    fn a_stopped_recursion_publishes_nothing() {
        let inputs = CalendarInputs {
            lots: vec![0], actions: vec![CalendarAction::Wait], holding: &[0.0], terminal: &[0.0], funding: Vec::new(), funding_window: 0.0,
            request_weight: 0.0, capital_weight: 0.0, gain: &[1.0], bias: &[0.0], step_seconds: 0.25, window: NO_WINDOW,
            resolution: 1e-4, start: None, band: None,
        };
        let mut work: usize = 1 << 30;
        let stopped = calendar_values(&inputs, 1.0, 0.5, 0.5, Some(std::time::Instant::now()), &mut work);
        assert!(stopped.is_err_and(|reason| reason.starts_with("Unknown: calendar recursion stopped")));
    }

    /// A cycle that rests 0.5 s (no fill) and then ends at its start
    /// inventory, paying 1 at its end (#663 fixtures).
    fn cycle() -> ReferenceCycle {
        // A one-lot order (width two: nothing filled, one lot filled): it
        // ends at 1 s, half unfilled and half with its lot filled (the
        // filled end at the next inventory up, `side` 1).
        let node = |seconds: f64, running: f64, ended: [f64; 2], filled: f64, profit: f64| CycleTruncation {
            seconds, running: vec![running, 0.0], unanswered_rejection: 0.0, ended: ended.to_vec(), profit, requests: 0.0,
            ended_seconds: ended.iter().map(|mass| seconds * mass).collect(),
            capital_seconds: 0.0, holding: vec![seconds, 0.0], terminal: vec![running, 0.0],
            terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
            terminal_holding: vec![0.0; 2], filled_lots: filled, price_moves: 0.0, recede_moves: 0.0,
            terminal_filled_lots: 0.0, terminal_price_moves: 0.0, terminal_order_money: 0.0,
            terminal_order_seconds: 0.0, terminal_order_capital_seconds: 0.0,
            ended_error: vec![0.0; 2], running_error: 0.0,
            error: super::super::kernel::TruncationError::default(),
        };
        // The whole cycle: it ends at 1 s, paid 1 there.
        let mut cycle = cycle_of(&[(0.5, 0.5), (0.5, 0.5)], &[1.0, 0.0],
            vec![node(0.5, 1.0, [0.0, 0.0], 0.0, 0.0), node(1.0, 0.0, [0.5, 0.5], 0.5, 1.0)]);
        cycle.rows[0].profit = 1.0;
        cycle
    }

    /// #663 012cc792: a settlement before the cycle's first node is paid
    /// on the inventory held (one lot, cash 1).
    #[test]
    fn funding_before_the_first_node_is_booked() {
        let (cycle, allocation) = (cycle(), accepted());
        // The quote at one lot, its filled end at two lots (a state that
        // waits). At 0.25 s left the settlement there is at the cycle's
        // start (elapsed 0, before its first node at 0.5 s): paid on the one
        // lot held, 1; the state at two lots waits and is paid on its two.
        let inputs = CalendarInputs {
            lots: vec![1, 2], actions: vec![CalendarAction::Quote(&cycle, &allocation), CalendarAction::Wait],
            holding: &[0.0, 0.0], terminal: &[0.0, 0.0],
            funding: vec![(0.25, FundingCash::Linear(1.0))], funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0, gain: &[1.0, 0.0], bias: &[0.0, 0.0],
            step_seconds: 0.5, window: NO_WINDOW, resolution: 1e-4, start: None, band: None,
        };
        let mut work: usize = 1 << 20;
        let values = calendar_values(&inputs, 1.0, 0.25, 0.0, None, &mut work).unwrap();
        assert_eq!(values.at_now, [1.0, 2.0]);
    }

    /// A settlement that can happen up to `funding_window` before its latest
    /// time is paid on the inventory held then (final design §8): the lots
    /// filled inside the window may or may not be paid for. The quote at
    /// one lot (its filled end at two, waiting), a settlement at 0.1 s left
    /// with cash 1 per long lot, read at 1 s left: 0.9 s into the cycle, or
    /// with a 0.2 s window as early as 0.7 s. Between the node at or below
    /// 0.7 s (0.5 s, nothing filled) and the first at or above 0.9 s (1 s,
    /// half a lot filled) half a lot may move. The bound also accounts
    /// for all cycle mass potentially switching from the running cash
    /// term to the successor read, at up to two units of cash per path.
    #[test]
    fn the_settlements_window_prices_the_fills_inside_it() {
        let (cycle, allocation) = (cycle(), accepted());
        let inputs = |window: f64| CalendarInputs {
            lots: vec![1, 2], actions: vec![CalendarAction::Quote(&cycle, &allocation), CalendarAction::Wait],
            holding: &[0.0, 0.0], terminal: &[0.0, 0.0],
            funding: vec![(0.1, FundingCash::Linear(1.0))], funding_window: window, request_weight: 0.0, capital_weight: 0.0, gain: &[1.0, 0.0], bias: &[0.0, 0.0],
            step_seconds: 0.5, window: NO_WINDOW, resolution: 1e-4, start: None, band: None,
        };
        let mut work: usize = 1 << 20;
        let exact = calendar_values(&inputs(0.0), 1.0, 1.0, 0.0, None, &mut work).unwrap();
        let windowed = calendar_values(&inputs(0.2), 1.0, 1.0, 0.0, None, &mut work).unwrap();
        let last = |output: &CalendarOutput| output.value_errors.last().unwrap()[0];
        assert!((last(&windowed) - last(&exact) - (0.5 + 2.0)).abs() < 1e-12, "{} {}", last(&windowed), last(&exact));
        assert_eq!(windowed.at_now, exact.at_now);
    }

    /// With no local residual the error system has a certificate and the
    /// errors stay where the step's reads put them: a quote back at itself
    /// with mass 0.95 read at the mean age 1 s (the step 0.5 s, its earlier
    /// bounds zero to 10 s: the read is x on the chord to (10, 0), weight
    /// w = 1 − 0.5/9.5).
    #[test]
    fn a_zero_residual_keeps_a_certificate_and_a_zero_error() {
        let read = super::ErrorRead::of(0.5, &[(0.5, 10.0, 0.0)]);
        let weight = read.weight(1.0);
        assert!((weight - (1.0 - 0.5 / 9.5)).abs() < 1e-15);
        let edge = super::ErrorEdge { to: 0, mass: 0.95, low: 1.0, high: 1.0, known: read.known(1.0), weight };
        let reads = vec![Some(read)];
        let (mut bound, mut steps) = (vec![0.0], vec![1.0]);
        let mut work: usize = 1 << 20;
        let amplified = super::error_bounds(&[0], &[vec![edge]], &[0.0], &[0.0], &reads, &mut bound, &mut steps, &[], &mut work).unwrap();
        assert!(amplified.is_some_and(|z| z.is_finite() && z >= 1.0), "{amplified:?}");
        assert!(bound[0] >= 0.0 && bound[0] <= 1e-300, "{}", bound[0]);
        // A residual of 1e-12 keeps the same certificate and a bound of its
        // order: x = 1e-12 + 0.95 w x.
        let (mut bound, mut steps) = (vec![0.0], vec![1.0]);
        let amplified = super::error_bounds(&[0], &[vec![edge]], &[0.0], &[1.0e-12], &reads, &mut bound, &mut steps, &[], &mut work).unwrap();
        assert!(amplified.is_some());
        assert!(bound[0] >= 1.0e-12 && bound[0] <= 1.0e-12 / (1.0 - 0.95 * weight) * (1.0 + 1e-9), "{}", bound[0]);
    }

    /// #659 106ce6d1 / #663 27c19db5: the truncation's request error is
    /// priced at the request weight.
    #[test]
    fn the_truncations_request_error_is_priced() {
        let cycle = cycle();
        let mut uncertain = cycle.clone();
        uncertain.truncated[0].error.requests = 1.0;
        let allocation = accepted();
        // The quote at zero lots, its filled end at one lot (a state that
        // waits).
        let inputs = |cycle| CalendarInputs {
            lots: vec![0, 1], actions: vec![CalendarAction::Quote(cycle, &allocation), CalendarAction::Wait],
            holding: &[0.0, 0.0], terminal: &[0.0, 0.0],
            funding: Vec::new(), funding_window: 0.0, request_weight: 3.0, capital_weight: 0.0, gain: &[1.0, 0.0], bias: &[0.0, 0.0],
            step_seconds: 0.5, window: NO_WINDOW, resolution: 1e-4, start: None, band: None,
        };
        let mut work: usize = 1 << 20;
        let baseline = calendar_values(&inputs(&cycle), 1.0, 0.5, 0.0, None, &mut work).unwrap();
        let bounded = calendar_values(&inputs(&uncertain), 1.0, 0.5, 0.0, None, &mut work).unwrap();
        let last = |output: &CalendarOutput| output.value_errors.last().unwrap()[0];
        assert_eq!(last(&bounded) - last(&baseline), 3.0);
    }

    /// The quote of lots 0 (holding 1 per second) whose cycle ends, each
    /// with probability ½, at 1 s back at 0 lots or at 3 s one lot filled
    /// (lots 1, waiting at 30 per second), or with the two durations
    /// swapped (`swapped`): both have mean duration 2 s, and differ in
    /// value as the two successors' slopes differ. Truncated at `nodes`.
    fn two_clock_cycle(nodes: &[f64], swapped: bool) -> ReferenceCycle {
        let (back, filled) = if swapped { (3.0, 1.0) } else { (1.0, 3.0) };
        let truncated = nodes.iter().map(|&v| {
            let ended = vec![if back <= v { 0.5 } else { 0.0 }, if filled <= v { 0.5 } else { 0.0 }];
            let running = 1.0 - ended[0] - ended[1];
            CycleTruncation {
                seconds: v, running: vec![running, 0.0], unanswered_rejection: 0.0, ended: ended.clone(), profit: 0.0,
                ended_seconds: vec![ended[0] * back, ended[1] * filled],
                requests: 0.0, capital_seconds: 0.0, holding: vec![0.5 * back.min(v) + 0.5 * filled.min(v), 0.0],
                terminal: vec![running, 0.0], terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
                terminal_holding: vec![0.0; 2], filled_lots: ended[1], price_moves: 0.0, recede_moves: 0.0,
                terminal_filled_lots: 0.0, terminal_price_moves: 0.0, terminal_order_money: 0.0,
                terminal_order_seconds: 0.0, terminal_order_capital_seconds: 0.0,
                ended_error: vec![0.0; 2], running_error: 0.0,
                error: super::super::kernel::TruncationError::default(),
            }
        }).collect();
        cycle_of(&[(0.5, 0.5 * back), (0.5, 0.5 * filled)], &[0.5 * back + 0.5 * filled, 0.0], truncated)
    }

    /// The exact value of `two_clock_cycle` at `t` left (terminal values 0):
    /// V₀(t) = E[min(σ, t)] + E[1{σ ≤ t} V_F(t − σ)], V₁(t) = 30 t, by its
    /// recursion over the whole seconds (V₀ is linear between them).
    fn two_clock_exact(t: f64, swapped: bool) -> f64 {
        let (back, filled) = if swapped { (3.0, 1.0) } else { (1.0, 3.0) };
        fn value(t: f64, back: f64, filled: f64) -> f64 {
            let mut total = 0.5 * back.min(t) + 0.5 * filled.min(t);
            if back <= t {
                total += 0.5 * value(t - back, back, filled);
            }
            if filled <= t {
                total += 0.5 * 30.0 * (t - filled);
            }
            total
        }
        value(t, back, filled)
    }

    fn two_clock_inputs<'a>(cycle: &'a ReferenceCycle, allocation: &'a CycleAllocation) -> CalendarInputs<'a> {
        CalendarInputs {
            lots: vec![0, 1], actions: vec![CalendarAction::Quote(cycle, allocation), CalendarAction::Wait], holding: &[1.0, 30.0],
            terminal: &[0.0, 0.0], funding: Vec::new(), funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
            gain: &[30.0, 30.0], bias: &[0.0, 0.0], step_seconds: 0.25, window: NO_WINDOW, resolution: 1e-4, start: None, band: None,
        }
    }

    /// #407 P0 A, the conditional-duration counterexample: two successors
    /// of equal mass ending at 1 s and 3 s, or swapped, both with mean 2 s.
    /// A cell that holds both ends cannot tell them apart, so the published
    /// band covers both exact values (each successor's duration is not the
    /// common mean); nodes at the two durations resolve them, and the band
    /// still covers the exact value (here by the recursion over the whole
    /// seconds), narrower.
    #[test]
    fn each_successor_keeps_its_own_duration() {
        let mut work: usize = 1 << 24;
        // The clock lies within the cycles' nodes of the operating end:
        // every time is read cut at them.
        let now = 6.0;
        let allocation = accepted();
        for swapped in [false, true] {
            let exact = two_clock_exact(now, swapped);
            let other = two_clock_exact(now, !swapped);
            assert!((exact - other).abs() > 1.0, "the counterexample's two values differ: {exact} {other}");
            let coarse = two_clock_cycle(&[now], swapped);
            let output = calendar_values(&two_clock_inputs(&coarse, &allocation), now, now, 0.0, None, &mut work).unwrap();
            let (value, coarse_error) = (output.at_now[0], output.value_errors.last().unwrap()[0]);
            assert!((value - exact).abs() <= coarse_error && (value - other).abs() <= coarse_error,
                "one cell: {value} ± {coarse_error} covers {exact} and {other}");
            let fine = two_clock_cycle(&[1.0, 3.0, now], swapped);
            let output = calendar_values(&two_clock_inputs(&fine, &allocation), now, now, 0.0, None, &mut work).unwrap();
            let (value, error) = (output.at_now[0], output.value_errors.last().unwrap()[0]);
            assert!((value - exact).abs() <= error, "resolved: {value} ± {error} covers {exact}");
            assert!(error < coarse_error, "resolved: {error} below one cell's {coarse_error}");
        }
    }

    /// `moment_range`: one slope is exact at the known total moment; two
    /// slopes range over the allocations of that total.
    #[test]
    fn the_moments_range_over_their_allocations() {
        let (least, largest) = moment_range(&[(2.0, 1.0)], 1.0, 3.0, (2.0, 2.0));
        assert_eq!((least, largest), (4.0, 4.0));
        // m₁ + m₂ = 2, each within ½·[1, 3]: m₁ ∈ [½, 3/2].
        let (least, largest) = moment_range(&[(1.0, 0.5), (3.0, 0.5)], 1.0, 3.0, (2.0, 2.0));
        assert_eq!((least, largest), (1.5 * 1.0 + 0.5 * 3.0, 0.5 * 1.0 + 1.5 * 3.0));
    }

    /// #407 P0 A: a state that waits for ever is its line exactly on both
    /// sides of a settlement, so a recursion started there carries no
    /// transient to it, while a state whose value there is only bounded
    /// keeps that bound. Two Wait states from a settlement at 10 s (cash 2
    /// per long lot, paid in the start values): lots 1 exact, lots 2 within
    /// 0.5 there.
    #[test]
    fn a_state_that_waits_for_ever_starts_exact() {
        let inputs = CalendarInputs {
            lots: vec![1, 2], actions: vec![CalendarAction::Wait, CalendarAction::Wait], holding: &[3.0, 5.0],
            terminal: &[0.0, 0.0], funding: vec![(10.0, FundingCash::Linear(2.0))], funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
            gain: &[3.0, 5.0], bias: &[0.0, 0.0], step_seconds: 1.0, window: NO_WINDOW, resolution: 1e-4,
            start: Some(CalendarStart {
                time: 10.0, values: vec![32.0, 54.0], errors: vec![0.0, 0.5], line: vec![0.0, 0.0],
                below: vec![(0.0, 0.5), (10.0, 0.5)], exact: vec![true, false], lacking: vec![false, false], hull: 0.5,
            }), band: None,
        };
        let mut work: usize = 1 << 20;
        let output = calendar_values(&inputs, 20.0, 14.0, 12.0, None, &mut work).unwrap();
        assert_eq!(output.at_now, [32.0 + 3.0 * 4.0, 54.0 + 5.0 * 4.0]);
        assert!(output.value_errors.iter().all(|errors| errors[0] == 0.0 && errors[1] == 0.5));
        assert!(output.errors.iter().all(|segment| segment[0] == 0.0 && segment[1] == 0.5));
        let start = inputs.start.as_ref().unwrap();
        assert_eq!(start.read(inputs.gain, 0, 4.0), Some((12.0, 0.0)));
        assert_eq!(start.read(inputs.gain, 1, 4.0), Some((20.0, 0.5)));
    }

    /// #663 ffb88ef6: the calendar times are charged before they are built.
    #[test]
    fn the_grid_is_charged_before_it_is_built() {
        let inputs = CalendarInputs {
            lots: vec![0], actions: vec![CalendarAction::Wait], holding: &[0.0], terminal: &[0.0], funding: Vec::new(), funding_window: 0.0,
            request_weight: 0.0, capital_weight: 0.0, gain: &[0.0], bias: &[0.0], step_seconds: 0.5, window: NO_WINDOW,
            resolution: 1e-4, start: None, band: None,
        };
        let mut work: usize = 10;
        let result = calendar_values(&inputs, 1e12, 1e12, 0.0, None, &mut work);
        assert!(matches!(result, Err(reason) if solver_resource_exhausted(&reason)));
    }

    /// `WindowRead`: a mass of mean age 1 on the convex knots (0, 0),
    /// (1, 1), (2, 4) reads between the function there (all of it at its
    /// mean) and the chord of the window's ends (half at each).
    #[test]
    fn a_mean_age_reads_within_the_hulls() {
        let read = WindowRead::of(&[(0.0, 0.0), (1.0, 1.0), (2.0, 4.0)], 0.0, 0.0, 1.0);
        assert_eq!(read.read(1.0), (1.5, 0.5));
        assert_eq!(read.read(0.0), (0.0, 0.0));
        assert_eq!(read.read(2.0), (4.0, 0.0));
        // Slopes per second left: the time left falls as the age grows.
        assert_eq!(read.slopes, (-3.0, -1.0));
    }

    /// `ErrorRead`: bounds that grow steadily with the time left (9, 8, 7
    /// over the three steps before a step at 10) are read at the mean age:
    /// a mass of mean age 3 reads 8, whatever the law of its ages.
    #[test]
    fn a_steady_growth_is_read_at_the_mean_age() {
        let read = ErrorRead::of(1.0, &[(1.0, 2.0, 9.0), (2.0, 3.0, 8.0), (3.0, 4.0, 7.0)]);
        let edge = |low: f64, high: f64| ErrorEdge { to: 0, mass: 1.0, low, high, known: read.known(low), weight: read.weight(low) };
        let x = 10.0;
        let bound = edge(3.0, 3.0).read(Some(&read), x, &read.tangents(x));
        assert!((bound - 8.0).abs() <= 1e-12, "{bound}");
        // Inside the step's own stretch: the step's bound itself.
        let inside = edge(0.5, 0.5).read(Some(&read), x, &read.tangents(x));
        assert!((inside - 10.0).abs() <= 1e-12, "{inside}");
        // A step below the bounds before it reads no less than they are.
        let low = edge(3.0, 3.0).read(Some(&read), 1.0, &read.tangents(1.0));
        assert!(low >= 8.0 - 1e-12, "{low}");
        assert!(read.weight(3.0) > 0.0 && read.weight(3.0) < 1.0);
    }

    /// With every local residual zero the whole-cycle recursion keeps its
    /// certificate and runs to its clock: a quote at 0 lots whose cycle
    /// ends after 1 s, half back at itself unfilled and half one lot filled
    /// (a state that waits); no reward or holding, so g = b = 0 and V = 0.
    /// From a settlement at 10 s to 200 s left the errors stay zero and
    /// the step is never halved towards the rounding (#683 follow-up: it
    /// was halved to 1e-11 s, where the explicit step diverged).
    #[test]
    fn a_zero_residual_recursion_runs_to_its_clock() {
        let allocation = accepted();
        let cycle = cycle_of(&[(0.5, 0.5), (0.5, 0.5)], &[1.0, 0.0], Vec::new());
        let inputs = CalendarInputs {
            lots: vec![0, 1], actions: vec![CalendarAction::Quote(&cycle, &allocation), CalendarAction::Wait],
            holding: &[0.0, 0.0], terminal: &[0.0, 0.0], funding: Vec::new(), funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
            gain: &[0.0, 0.0], bias: &[0.0, 0.0], step_seconds: 1.0,
            window: CycleWindow { seconds: 4.0, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() }, resolution: 1e-4,
            start: Some(CalendarStart {
                time: 10.0, values: vec![0.0, 0.0], errors: vec![0.0; 2], line: vec![0.0, 0.0],
                below: vec![(0.0, 0.0), (10.0, 0.0)], exact: vec![false, true], lacking: vec![false; 2], hull: 0.0,
            }), band: None,
        };
        let mut work: usize = 1 << 26;
        let output = calendar_values(&inputs, 300.0, 200.0, 190.0, None, &mut work).unwrap();
        assert!(output.at_now.iter().all(|value| value.abs() <= 1e-12), "{:?}", output.at_now);
        assert!(output.value_errors.iter().flatten().all(|error| error.is_finite() && *error <= 1e-12), "{:?}", output.value_errors.last());
        // At most one step per rounding of the time left would be 1e13;
        // the steps stay at the scale of the cycles.
        assert!(output.times <= 2_000, "{} steps", output.times);
    }

    /// #407 P0 A, the conditional-duration counterexample read whole: a
    /// quote at 0 lots whose cycle ends, each with probability ½, one lot
    /// filled (a state that waits at 10 per second) or two (one that waits
    /// at 30 per second), after 1 s and 3 s or after 3 s and 1 s: the same
    /// mean duration, 2 s, and V₀(t) = 2 h₀ + ½·10 (t − d₁) + ½·30 (t − d₂)
    /// differs by 20. Started at a settlement (no authorization end inside
    /// a cycle), each successor is read by its own first moment: exactly.

    /// The extremal principle for a unit response only (`BandKind`): a
    /// quote at one lot ends after 1 s, half unfilled back at itself, half
    /// with its lot filled at two lots, where the state waits for ever.
    /// The response to a cash c per lot at 10 s left is Φ = (c, 2c) there;
    /// past its band's time the true Φ (the recursion without a band, on
    /// the same inputs) stays inside the band, with no tail (no mass past
    /// the read window). A value with its line whose cycle pays 1 a second
    /// back at itself under a line of gain 0 (R[L] = 1 per cycle) leaves
    /// its band by about that per second: what the band of a value with its
    /// line keeps per second and a unit response does not.
    #[test]
    fn a_unit_response_stays_in_its_band_and_a_line_does_not() {
        let c = 0.5;
        let mut quiet = cycle();
        quiet.rows[0].profit = 0.0;
        let allocation = accepted();
        let groups = [None, None];
        let window = CycleWindow { seconds: 2.0, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() };
        let zeros = [0.0, 0.0];
        let start = |values: Vec<f64>| Some(CalendarStart {
            time: 10.0, values, errors: vec![0.0; 2], line: vec![0.0; 2], below: vec![(-30.0, 0.0)], exact: vec![true; 2],
            lacking: vec![false; 2], hull: 0.0,
        });
        let unit = |band: Option<BandRequest<'_>>| -> CalendarOutput {
            let inputs = CalendarInputs {
                lots: vec![1, 2], actions: vec![CalendarAction::Quote(&quiet, &allocation), CalendarAction::Wait],
                holding: &zeros, terminal: &zeros, funding: vec![(10.0, FundingCash::Linear(c))], funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
                gain: &zeros, bias: &zeros, step_seconds: 1.0, window: window.clone(), resolution: 1e-4,
                start: start(vec![c, 2.0 * c]), band,
            };
            // A count of work units, not a clock: the same on any machine.
            let budget: usize = 1 << 30;
            let mut work = budget;
            let banded = inputs.band.is_some();
            let output = calendar_values(&inputs, 40.0, 40.0, 40.0, None, &mut work)
                .unwrap_or_else(|reason| panic!("unit response (band {banded}): {reason} after {} work units", budget - work));
            eprintln!("unit response (band {banded}): {} times, {} work units", output.times, budget - work);
            output
        };
        let band = unit(Some(BandRequest { groups: &groups, width: 1e-12, kind: BandKind::UnitResponse })).band.unwrap();
        assert_eq!(band.tail, 0.0);
        let later = unit(None);
        for at in 0..2 {
            assert!((later.at_now[at] - band.middle[at]).abs() <= band.half[at] + 1e-12,
                "Φ {} against {} ± {}", later.at_now[at], band.middle[at], band.half[at]);
        }
        // A unit response with anything but its cash in it is refused.
        let inputs = CalendarInputs {
            lots: vec![1, 2], actions: vec![CalendarAction::Quote(&quiet, &allocation), CalendarAction::Wait],
            holding: &[1.0, 0.0], terminal: &zeros, funding: vec![(10.0, FundingCash::Linear(c))], funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
            gain: &zeros, bias: &zeros, step_seconds: 1.0, window: window.clone(), resolution: 1e-4,
            start: start(vec![c, 2.0 * c]), band: Some(BandRequest { groups: &groups, width: 1e-12, kind: BandKind::UnitResponse }),
        };
        let mut work: usize = 1 << 26;
        assert!(calendar_values(&inputs, 40.0, 40.0, 40.0, None, &mut work).is_err());
        // A value with its line: a cycle that pays 1 and ends back at
        // itself after 1 s, under the line of gain 0.
        let mut paying = cycle_of(&[(1.0, 1.0), (0.0, 0.0)], &[1.0, 0.0], Vec::new());
        paying.rows[0].profit = 1.0;
        let line = |band: Option<BandRequest<'_>>| -> CalendarOutput {
            let inputs = CalendarInputs {
                lots: vec![1, 2], actions: vec![CalendarAction::Quote(&paying, &allocation), CalendarAction::Wait],
                holding: &zeros, terminal: &zeros, funding: Vec::new(), funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
                gain: &zeros, bias: &zeros, step_seconds: 1.0, window: window.clone(), resolution: 1e-4,
                start: start(vec![0.0, 0.0]), band,
            };
            let budget: usize = 1 << 30;
            let mut work = budget;
            let banded = inputs.band.is_some();
            let output = calendar_values(&inputs, 40.0, 40.0, 40.0, None, &mut work)
                .unwrap_or_else(|reason| panic!("line (band {banded}): {reason} after {} work units", budget - work));
            eprintln!("line (band {banded}): {} times, {} work units", output.times, budget - work);
            output
        };
        let drifting = line(Some(BandRequest { groups: &groups, width: 1e-12, kind: BandKind::Transient })).band.unwrap();
        let later = line(None);
        let elapsed = 40.0 - drifting.time;
        assert!(later.at_now[0] > drifting.middle[0] + drifting.half[0] + drifting.tail * elapsed + 0.5 * elapsed,
            "d {} against {} ± {} + {} per second", later.at_now[0], drifting.middle[0], drifting.half[0], drifting.tail);
    }

    /// #691 review B1: the kernel publishes E[s_P; accepted] only, whatever
    /// its dependence on the cycle's end and fills. Two successors, 0.9
    /// unfilled at a flat value and 0.1 filled at a value falling c per
    /// second of age, E[s_P] = 0.05 s: with every delay on the filled ends
    /// the shift is −0.05 c, independent of them −0.005 c; the Post's delay
    /// must enclose both. With the resolution's widening the numerical part
    /// is unchanged and the widening is statistical only.
    fn post_delay_shift(post: PostDelay) -> (f64, f64, f64) {
        let c = 2.0;
        let mut cycle = cycle_of(&[(0.9, 0.9), (0.1, 0.1)], &[1.0, 0.0], Vec::new());
        cycle.post = post;
        let allocation = accepted();
        let inputs = CalendarInputs {
            lots: vec![0, 1], actions: vec![CalendarAction::Quote(&cycle, &allocation), CalendarAction::Wait],
            holding: &[0.0, 0.0], terminal: &[0.0, 0.0], funding: Vec::new(), funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
            gain: &[0.0, 0.0], bias: &[0.0, 0.0], step_seconds: 1.0,
            window: CycleWindow { seconds: 4.0, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() },
            resolution: 1e-4, start: None, band: None,
        };
        let index_of = |lots: i64| usize::try_from(lots).ok().filter(|&at| at < 2);
        let held = CycleAt::of(&inputs, &cycle, &allocation, 0, &index_of).unwrap();
        let reads = vec![
            Some(WindowRead::of(&[(0.0, 0.0), (5.0, 0.0)], 0.0, 0.0, 1.0)),
            Some(WindowRead::of(&[(0.0, 0.0), (5.0, -5.0 * c)], 0.0, 0.0, 1.0)),
        ];
        let mut work: usize = 1 << 20;
        let result = evaluate_cycle(&inputs, &held, 0, 10.0, &reads, &[], 0.0, 0.0, Against::Nothing, &mut work).unwrap();
        (result.value, result.sources[POST_DELAY], result.statistical)
    }

    #[test]
    fn the_posts_delay_holds_whatever_its_dependence() {
        let c = 2.0;
        let (without, none, _) = post_delay_shift(PostDelay { seconds: (0.0, 0.0), widened: 0.0, last: 0.0, never: 0.0 });
        assert!(none.abs() <= 1e-15, "{none}");
        // The last delay 0.6 s: every delay on the filled ends (0.5 s each)
        // is a law the kernel's bounds allow. By hand: the value moves by
        // the reference's point, 0.1 × (−0.05 c) = −0.005 c, within
        // max(0.1 × 0.45 c, 0) = 0.045 c; widened by 0.02 the filled ends'
        // range reaches 0.6 s, statistical 0.1 × 0.6 c − 0.005 c − 0.045 c.
        let post = PostDelay { seconds: (0.05, 0.05), widened: 0.0, last: 0.6, never: 0.0 };
        let (with, error, statistical) = post_delay_shift(post);
        let shift = with - without;
        for truth in [-0.05 * c, -0.005 * c] {
            assert!((shift - truth).abs() <= error + 1e-12, "shift {shift} ± {error} against {truth}");
        }
        assert!(statistical.abs() <= 1e-15, "{statistical}");
        // The resolution's widening: the same numerical part, the rest
        // statistical, and the value at the same point.
        let (widened, widened_error, widened_statistical) = post_delay_shift(PostDelay { widened: 0.02, ..post });
        assert!((widened - with).abs() <= 1e-12 && (widened_error - error).abs() <= 1e-12, "{widened} {widened_error}");
        assert!((widened_statistical - 0.01 * c).abs() <= 1e-12, "{widened_statistical}");
        assert!((error - 0.045 * c).abs() <= 1e-12 && (shift + 0.005 * c).abs() <= 1e-12, "{shift} {error}");
    }

    /// #691 review B2: a short window leaves the tail at its span less the
    /// Post's last delay, the nearest tail point at or below it (the tail
    /// only falls), and one at most below the first point.
    #[test]
    fn a_short_window_leaves_the_tail_at_its_span() {
        let window = CycleWindow {
            seconds: 4.0, mass: 0.05, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0),
            tails: vec![(1.0, 0.5), (2.0, 0.2), (4.0, 0.05)],
        };
        assert_eq!(window.tail_at(0.5), 1.0);
        assert_eq!(window.tail_at(1.0), 0.5);
        assert_eq!(window.tail_at(3.0), 0.2);
        assert_eq!(window.tail_at(10.0), 0.05);
    }

    #[test]
    fn each_successor_is_read_by_its_own_moment() {
        let mut work: usize = 1 << 24;
        let allocation = accepted();
        let mut value = |one: f64, two: f64| -> (f64, f64) {
            let cycle = cycle_of(&[(0.0, 0.0), (0.5, 0.5 * one), (0.5, 0.5 * two)], &[2.0, 0.0, 0.0], Vec::new());
            let constant = 2.0 * 1.0 - 5.0 * one - 15.0 * two;
            let inputs = CalendarInputs {
                lots: vec![0, 1, 2], actions: vec![CalendarAction::Quote(&cycle, &allocation), CalendarAction::Wait, CalendarAction::Wait],
                holding: &[1.0, 10.0, 30.0], terminal: &[0.0; 3], funding: Vec::new(), funding_window: 0.0, request_weight: 0.0, capital_weight: 0.0,
                gain: &[20.0, 10.0, 30.0], bias: &[0.0; 3], step_seconds: 1.0,
                window: CycleWindow { seconds: 4.0, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() }, resolution: 1e-4,
                start: Some(CalendarStart {
                    time: 10.0, values: vec![200.0 + constant, 100.0, 300.0], errors: vec![0.0; 3], line: vec![constant, 0.0, 0.0],
                    below: vec![(0.0, 0.0), (10.0, 0.0)], exact: vec![false, true, true], lacking: vec![false; 3], hull: 0.0,
                }), band: None,
            };
            let output = calendar_values(&inputs, 20.0, 16.0, 12.0, None, &mut work).unwrap();
            assert!((output.at_now[0] - (320.0 + constant)).abs() <= 1e-9, "{} against {}", output.at_now[0], 320.0 + constant);
            (output.at_now[0], output.value_errors.last().unwrap()[0])
        };
        let ((first, first_error), (swapped, swapped_error)) = (value(1.0, 3.0), value(3.0, 1.0));
        assert!((swapped - first - 20.0).abs() <= 1e-9, "{first} {swapped}");
        assert!(first_error <= 1e-9 && swapped_error <= 1e-9, "{first_error} {swapped_error}");
    }
}
