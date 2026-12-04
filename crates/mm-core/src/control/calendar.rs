//! Finite-horizon values of a fixed reference policy by the renewal
//! equation of its cycles (#407 K6, final design §10):
//!
//!   V(t, q) = E[r_{0, min(σ, t)} + 1{σ ≤ t} V(t − σ, q + sF) + 1{σ > t} G(z_t)]
//!
//! t the time left, σ the time the quote's cycle ends (the true no-order
//! state), F its lots filled, G the authorized disposal after the terminal
//! Cancel flight. Every quantity is read from the cycle truncated at the
//! calendar nodes of its queue service law (`kernel::CycleTruncation`); no
//! sojourn law is assumed. A state that waits keeps its inventory: its
//! value accrues its holding reward exactly.
//!
//! Errors are published, each an upper bound (`CalendarOutput::errors`):
//! - a cycle read at an elapsed time e between two truncation nodes is read
//!   at the node below, and the change over the cell is bounded by the
//!   increments of monotone quantities (`cell_bound`);
//! - the ends inside a node cell (c_{h−1}, c_h] are read at their
//!   conditional mean time (from E[min(σ, v)] and the running mass at the
//!   two nodes), so the affine part g·σ of every value is booked exactly;
//!   they cost their mass times each value's movement off its affine line
//!   over the cell and the spread of the gains read;
//! - a value read between two calendar times is interpolated on its
//!   deviation d = V − g t − b from the affine line (exact for the affine
//!   part), within the range of the two neighbours' deviations, their
//!   errors and the step's amplitude (`amplitude`: how far a fresh cycle
//!   can move d within one step);
//! - every value read carries the error published with it;
//! - the truncation law's own error (`TruncationError`) at every node read;
//! - past the cycles' last node (read, or computed before the budget
//!   stopped the queue stage), the running mass left times the largest
//!   value range and one flight's per-order bound.
//! Every calendar time up to the clock is computed: nothing is extrapolated
//! from the values computed (no bound on the renewal residual follows from
//! them). A recursion its deadline or the solver's resources stop publishes
//! nothing (Unknown); far from every boundary the values are the long-run
//! reference within the embedded chain's transient bound instead
//! (`control::transient`).

use super::inventory::{SolverWork, reserve_solver_buffers, reserve_solver_items, solver_resource_exhausted};
use super::kernel::{CycleTruncation, ReferenceCycle};
use crate::Result;

/// One state of the published policy as the calendar reads it.
pub(crate) enum CalendarAction<'a> {
    /// No order: the inventory is kept and accrues `holding` per second.
    Wait,
    /// The quote's cycle, with its truncations at the calendar nodes.
    Quote(&'a ReferenceCycle),
}

pub(crate) struct CalendarInputs<'a> {
    /// The inventory of each state, consecutive lots.
    pub lots: Vec<i64>,
    pub actions: Vec<CalendarAction<'a>>,
    /// Holding reward per second of each inventory (its Wait law).
    pub holding: &'a [f64],
    /// Point score of the terminal disposal of each state.
    pub terminal: &'a [f64],
    /// (remaining seconds, cash per long lot) of each settlement.
    pub funding: Vec<(f64, f64)>,
    /// ν_r and ν_c.
    pub request_weight: f64,
    pub capital_weight: f64,
    /// Gain and bias of the same policy (`smdp::evaluate`).
    pub gain: &'a [f64],
    pub bias: &'a [f64],
    /// Each state's mean time between inventory changes: the step of the
    /// calendar times is the shortest.
    pub step_seconds: f64,
    /// Where the recursion starts: the operating end (None), or a
    /// settlement below the read window with each state's value there (the
    /// settlement paid) and its error (`transient`: the previous segment's
    /// transient bound carried to it). A read below the start is the
    /// previous segment's line within its transient bound there
    /// (`CalendarStart::below`); below its own boundary, within the range
    /// of the values computed (`History::read`).
    pub start: Option<CalendarStart>,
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
    /// The published times, increasing, from below the read window to `now`.
    pub nodes: Vec<f64>,
    /// Scores at each node (after a settlement there).
    pub scores: Vec<Vec<f64>>,
    /// Per published segment and state, the bound on the state's value
    /// inside it beyond the hull of its two node scores, its node values'
    /// own errors included.
    pub errors: Vec<Vec<f64>>,
    /// Funding cash per long lot settled at each published node.
    pub settlements: Vec<f64>,
    /// Per published node, each state's own value error.
    pub value_errors: Vec<Vec<f64>>,
    /// V and ∂V/∂t at `now`, a node.
    pub at_now: Vec<f64>,
    pub slope: Vec<f64>,
    /// Calendar times computed.
    pub times: usize,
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
    node.terminal_order_money + request_weight.abs() + capital_weight.abs() * node.terminal_order_capital_seconds
        + holding * node.terminal_order_seconds
}

/// The history of computed calendar times kept for the reads of later
/// ones: times increasing, each state's value and own error.
struct History {
    times: std::collections::VecDeque<f64>,
    values: std::collections::VecDeque<Vec<f64>>,
    errors: std::collections::VecDeque<Vec<f64>>,
    /// Per state, its least and largest deviation over the kept times
    /// (`reach_deviation_ranges`), and of its value (`reach_value_ranges`).
    /// `first` is the sequence of the oldest kept time.
    deviation_extremes: Extremes,
    value_extremes: Extremes,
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
    /// the window, within `all`.
    fn reach_ranges(&self, reaches: &[Vec<usize>], all: f64) -> Vec<f64> {
        reaches.iter().map(|reach| {
            let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &to| (
                self.lows.get(to).and_then(|queue| queue.front()).map_or(low, |&(_, least)| low.min(least)),
                self.highs.get(to).and_then(|queue| queue.front()).map_or(high, |&(_, largest)| high.max(largest)),
            ));
            if low <= high { (high - low).min(all) } else { all }
        }).collect()
    }
}

impl History {
    /// The value of state `at` at `time` and its error: its deviation
    /// d = V − g t − b interpolated between the two calendar times around
    /// it (the affine part read exactly), its error their larger error, the
    /// distance between their deviations, and `amplitude(at, step)`, the
    /// bound on how far d moves beyond its two ends inside one step
    /// (`amplitude`). None before the kept history.
    fn read(&self, inputs: &CalendarInputs<'_>, at: usize, time: f64, amplitude: &dyn Fn(usize, f64) -> f64) -> Option<(f64, f64)> {
        let index = self.times.partition_point(|&kept| kept < time);
        if index < self.times.len() && self.times[index] == time {
            return Some((self.values[index][at], self.errors[index][at]));
        }
        if index == 0 || index == self.times.len() {
            return None;
        }
        let (low, high) = (index - 1, index);
        let step = self.times[high] - self.times[low];
        let share = (time - self.times[low]) / step;
        let deviation = |row: usize| self.values[row][at] - inputs.gain[at] * self.times[row] - inputs.bias[at];
        let (left, right) = (deviation(low), deviation(high));
        Some((inputs.gain[at] * time + inputs.bias[at] + left + share * (right - left),
            self.errors[low][at].max(self.errors[high][at]) + (right - left).abs() + amplitude(at, step)))
    }

    /// Keep `time` with its values and errors, and each state's extremes;
    /// past `kept` times the oldest leaves.
    fn push(&mut self, inputs: &CalendarInputs<'_>, time: f64, values: &[f64], errors: &[f64], kept: usize) {
        let sequence = self.first + self.times.len() as u64;
        self.deviation_extremes.push(sequence, values.iter().enumerate().map(|(at, value)| value - inputs.gain[at] * time - inputs.bias[at]));
        self.value_extremes.push(sequence, values.iter().copied());
        self.times.push_back(time);
        self.values.push_back(values.to_vec());
        self.errors.push_back(errors.to_vec());
        while self.times.len() > kept {
            self.times.pop_front();
            self.values.pop_front();
            self.errors.pop_front();
            self.deviation_extremes.pop(self.first);
            self.value_extremes.pop(self.first);
            self.first += 1;
        }
    }

    /// Per state, the range of the deviations of the states `reaches[at]`
    /// over the kept times: the window a cycle of `at` started now reads
    /// (`amplitude`). No range over every state stands in for it (#407 P0 A).
    fn reach_deviation_ranges(&self, reaches: &[Vec<usize>]) -> Vec<f64> {
        self.deviation_extremes.reach_ranges(reaches, f64::INFINITY)
    }

    /// Per state, the range of the values of the states `reaches[at]` over
    /// the kept times, within `all`.
    fn reach_value_ranges(&self, reaches: &[Vec<usize>], all: &[f64]) -> Vec<f64> {
        self.value_extremes.reach_ranges(reaches, f64::INFINITY).into_iter().zip(all).map(|(window, &all)| window.min(all)).collect()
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
        CalendarAction::Quote(cycle) => {
            let index = nodes.partition_point(|&node| node < step);
            let Some(node) = cycle.truncated.get(index).or(cycle.truncated.last()) else { return f64::INFINITY };
            let moved = node.ended.iter().sum::<f64>() + node.filled_lots;
            holding_bound * step + inputs.request_weight.abs() * node.requests
                + moved * (deviation_range + gain_bound * step
                    + per_order(node, inputs.request_weight, inputs.capital_weight, holding_bound))
        }
    }
}

/// The reads of one state's value over one interval [low, high] of time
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

fn cell_reads(history: &History, gain: f64, low: f64, high: f64, time: f64, read: &dyn Fn(f64) -> (f64, f64)) -> CellReads {
    let mut points = vec![low];
    points.extend(history.knots_within(low, high));
    if high > low {
        points.push(high);
    }
    let deviation = |when: f64, value: f64| value - gain * when;
    let (first, first_error) = read(low);
    let (last, last_error) = read(high);
    let (left, right) = (deviation(low, first), deviation(high, last));
    let chord_slope = if high > low { (right - left) / (high - low) } else { 0.0 };
    let mut residual = (0.0_f64, 0.0_f64);
    let mut error = first_error.max(last_error);
    for (index, &when) in points.iter().enumerate() {
        let (value, read_error) = read(when);
        let off = deviation(when, value) - left - chord_slope * (when - low);
        residual = (residual.0.min(off), residual.1.max(off));
        error = error.max(read_error);
        if let Some(&next) = points.get(index + 1) {
            error = error.max(read(0.5 * (when + next)).1);
        }
    }
    CellReads {
        intercept: gain * time + left + chord_slope * (time - low), slope: gain + chord_slope, residual, error,
        points: 2 * points.len() + 2,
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

/// The calendar values of the policy (`CalendarInputs`) over [0, horizon],
/// published from the last calendar time at or below `low` to `now`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn calendar_values(
    inputs: &CalendarInputs<'_>, horizon: f64, now: f64, low: f64,
    deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
) -> Result<CalendarOutput> {
    let count = inputs.lots.len();
    if count == 0 || inputs.actions.len() != count || inputs.holding.len() != count || inputs.terminal.len() != count
        || inputs.gain.len() != count || inputs.bias.len() != count
        || !(horizon.is_finite() && horizon > 0.0 && now > 0.0 && now <= horizon && 0.0 <= low && low <= now)
        || !(inputs.step_seconds.is_finite() && inputs.step_seconds > 0.0)
    {
        return Err("invalid calendar inputs".into());
    }
    let first = inputs.lots[0];
    let index_of = |lots: i64| usize::try_from(lots - first).ok().filter(|&at| at < count);
    // The nodes every cycle is truncated at (one queue service law).
    let nodes: Vec<f64> = inputs.actions.iter().find_map(|action| match action {
        CalendarAction::Quote(cycle) => Some(cycle.truncated.iter().map(|node| node.seconds).collect()),
        CalendarAction::Wait => None,
    }).unwrap_or_default();
    for action in &inputs.actions {
        if let CalendarAction::Quote(cycle) = action
            && (cycle.truncated.len() != nodes.len() || cycle.truncated.iter().zip(&nodes).any(|(node, &seconds)| node.seconds != seconds))
        {
            return Err("Unknown: a published quote's cycle has no truncation on the calendar nodes".into());
        }
    }
    if nodes.is_empty() && inputs.actions.iter().any(|action| matches!(action, CalendarAction::Quote(_))) {
        // The queue stage stopped before its first node (#660 review N3).
        return Err("Unknown: a published quote's cycle has no calendar node (the queue stage stopped before the first)".into());
    }
    let holding_bound = inputs.holding.iter().fold(0.0_f64, |largest, rate| largest.max(rate.abs()));
    let gain_bound = inputs.gain.iter().fold(0.0_f64, |largest, gain| largest.max(gain.abs()));
    // The calendar times: from 0, each segment between settlements (and the
    // horizon) at the step, the truncation nodes inside the first segment
    // (where a cycle still running is closed at the authorization end), the
    // clock and the read window's start.
    let mut boundaries: Vec<f64> = inputs.funding.iter().map(|&(time, _)| time)
        .chain([horizon]).filter(|&time| 0.0 < time && time <= horizon).collect();
    boundaries.sort_unstable_by(f64::total_cmp);
    boundaries.dedup();
    let origin = inputs.start.as_ref().map_or(0.0, |start| start.time);
    if inputs.start.as_ref().is_some_and(|start| !(0.0 < start.time && start.time <= low)
        || start.values.len() != count || start.errors.len() != count || start.exact.len() != count
        || start.line.len() != count || start.lacking.len() != count)
    {
        return Err("invalid calendar start".into());
    }
    boundaries.retain(|&time| time > origin);
    let mut times: Vec<f64> = vec![origin];
    let mut start = origin;
    for &end in &boundaries {
        let steps = ((end - start) / inputs.step_seconds).ceil().max(1.0);
        let step = (end - start) / steps;
        // Each segment's times are charged and admitted before they are
        // built (#663 ffb88ef6: a long horizon at a short step).
        let added = (steps as usize).saturating_add(nodes.len()).saturating_add(2);
        work.charge(added)?;
        reserve_solver_items::<f64>(work, times.len().saturating_add(added))?;
        let mut segment: Vec<f64> = (1..steps as u64).map(|k| start + k as f64 * step).collect();
        segment.push(end);
        if start == origin {
            segment.extend(nodes.iter().map(|&node| origin + node).filter(|&node| node < end));
        }
        segment.extend([now, low].into_iter().filter(|&time| start < time && time <= end));
        segment.sort_unstable_by(f64::total_cmp);
        segment.dedup();
        times.extend(segment);
        // No time past the clock is computed.
        if end >= now {
            break;
        }
        start = end;
    }
    // The longest elapsed time a cycle is read at with a kept value: past
    // the node where every cycle's running mass is gone, nothing ends.
    let running_after = |h: usize| inputs.actions.iter().map(|action| match action {
        CalendarAction::Quote(cycle) => cycle.truncated.get(h).map_or(0.0, |node| node.running.iter().sum::<f64>()),
        CalendarAction::Wait => 0.0,
    }).fold(0.0_f64, f64::max);
    // The first node past which every cycle's running mass is within binary64
    // precision, or the last node the queue stage computed: the ends after
    // it are counted at the largest value range and one flight's bound
    // (`left_over`, #660 review N3).
    let last_read = (0..nodes.len()).find(|&h| running_after(h) <= f64::EPSILON).unwrap_or(nodes.len().saturating_sub(1));
    let lag = nodes.get(last_read).copied().unwrap_or(0.0);
    let left_over = if nodes.is_empty() { 0.0 } else { running_after(last_read) };
    // The kept history: the calendar times within the longest lag.
    // Where memory refuses that many, fewer are kept: a read before the kept
    // history is within the range of every value computed so far.
    let mut kept = times.iter().filter(|&&time| time <= lag + inputs.step_seconds).count().max(2);
    loop {
        // Per kept time and state: its value, its error and, at most, an
        // entry of each of its four extreme queues.
        match reserve_solver_items::<f64>(work, kept.saturating_mul(count).saturating_mul(10)) {
            Ok(()) => break,
            Err(reason) if solver_resource_exhausted(&reason) && kept > 2 => kept = (kept / 2).max(2),
            Err(reason) => return Err(reason),
        }
    }
    // The states each quote's fills reach (itself and each fill's
    // inventory, `CycleTruncation::running` by lots filled): a step moves
    // its deviation within theirs (`History::reach_deviation_ranges`).
    let reaches: Vec<Vec<usize>> = (0..count).map(|at| match &inputs.actions[at] {
        CalendarAction::Wait => Ok(vec![at]),
        CalendarAction::Quote(cycle) => {
            let width = cycle.truncated.first().map_or(0, |node| node.running.len());
            std::iter::once(Some(at)).chain((0..width).map(|k| index_of(inputs.lots[at] + i64::from(cycle.side) * k as i64)))
                .map(|to| to.ok_or_else(|| "Unknown: a cycle's fills leave the calendar lattice".into())).collect()
        }
    }).collect::<Result<_>>()?;
    let reach_work = reaches.iter().map(Vec::len).sum::<usize>();
    let mut history = History {
        times: Default::default(), values: Default::default(), errors: Default::default(),
        deviation_extremes: Extremes::default(), value_extremes: Extremes::default(), first: 0,
    };
    // The published part: from the last time at or below `low`.
    let from = times.partition_point(|&time| time <= low).saturating_sub(1);
    let at_now = times.iter().position(|&time| time == now).ok_or("calendar lacks the current time")?;
    // The published buffers are admitted before they grow (#663 ffb88ef6).
    let published = at_now.saturating_sub(from) + 1;
    reserve_solver_buffers(work, &[
        (published, std::mem::size_of::<[f64; 2]>()),
        (published, std::mem::size_of::<[Vec<f64>; 3]>()),
        (published.saturating_mul(count), std::mem::size_of::<[f64; 3]>()),
    ])?;
    let mut output = CalendarOutput {
        nodes: Vec::with_capacity(published), scores: Vec::with_capacity(published),
        errors: Vec::with_capacity(published.saturating_sub(1)), settlements: Vec::with_capacity(published),
        value_errors: Vec::with_capacity(published),
        at_now: Vec::new(), slope: Vec::new(), times: 0,
    };
    let settled_at = |time: f64| inputs.funding.iter().filter(|&&(at, _)| at == time).map(|&(_, cash)| cash).sum::<f64>();
    // t = 0: the terminal disposal, with a settlement at the operating end.
    let end_cash = inputs.funding.iter().filter(|&&(at, _)| at <= 0.0).map(|&(_, cash)| cash).sum::<f64>();
    let (mut values, mut errors): (Vec<f64>, Vec<f64>) = match &inputs.start {
        None => ((0..count).map(|at| inputs.terminal[at] + end_cash * inputs.lots[at] as f64).collect(), vec![0.0; count]),
        Some(start) => (start.values.clone(), start.errors.clone()),
    };
    // The node index of each cycle cell below an elapsed time.
    let node_below = |elapsed: f64| nodes.partition_point(|&node| node <= elapsed);
    let mut previous_time = origin;
    // Per state, the range of its values computed so far: a quote's cycle
    // reads only the states its fills reach, so a mass whose read is not
    // resolved is within the range of those states' values
    // (`reach_range`), not of every state's.
    let (mut lows, mut highs) = (values.clone(), values.clone());

    for (index, &time) in times.iter().enumerate() {
        if index > 0 {
            let out = if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                Some("time budget".to_owned())
            } else {
                let width = inputs.actions.iter().map(|action| match action {
                    CalendarAction::Quote(cycle) => cycle.truncated.first().map_or(0, |node| node.running.len()),
                    CalendarAction::Wait => 0,
                }).max().unwrap_or(0);
                let search = (usize::BITS - kept.leading_zeros()) as usize + 1;
                match work.charge(count.saturating_mul(nodes.len().max(1).saturating_mul(width.saturating_mul(2 * search).max(1))
                    .saturating_add(inputs.funding.len()))) {
                    Ok(()) => None,
                    Err(reason) if solver_resource_exhausted(&reason) => Some(reason),
                    Err(reason) => return Err(reason),
                }
            };
            if let Some(reason) = out {
                // The values past here are not computed: no bound on them
                // follows from the ones computed (the renewal residual can
                // move them by up to the whole value range, as a cycle that
                // pays only at its end does), so they are not published
                // (#660 review: a stop before the first node read).
                return Err(format!("Unknown: calendar recursion stopped ({reason}) at {previous_time:.0} s left, before {now:.0} s: later values not computed; computed {index} of {} times",
                    at_now + 1).into());
            }
            {
                // The read window's deviation range (`amplitude`).
                work.charge(history.times.len())?;
                work.charge(reach_work)?;
                let deviation_ranges = history.reach_deviation_ranges(&reaches);
                let mut next = vec![0.0; count];
                let mut next_errors = vec![0.0; count];
                // Per quote, the range of the values its cycle's reads can
                // take: over every time computed (a read before the kept
                // history, a mass past the last node read), and over the
                // read window, the step being computed included (a mass
                // misplaced inside the cycle's truncation or a cell): the
                // kept times' values, and inside the step the previous
                // value's affine line within its amplitude.
                let step = time - previous_time;
                let ranges: Vec<f64> = reaches.iter().map(|reach| {
                    let (low, high) = reach.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &to| (low.min(lows[to]), high.max(highs[to])));
                    high - low
                }).collect();
                let amplitudes: Vec<f64> = (0..count)
                    .map(|to| amplitude(inputs, &nodes, to, step, holding_bound, gain_bound, deviation_ranges[to])).collect();
                let window_ranges: Vec<f64> = history.reach_value_ranges(&reaches, &ranges).into_iter().zip(&reaches).zip(&ranges)
                    .map(|((window, reach), &all)| (window + gain_bound * step + reach.iter().map(|&to| amplitudes[to]).fold(0.0_f64, f64::max)).min(all))
                    .collect();
                for at in 0..count {
                    let (value, error) = match &inputs.actions[at] {
                        CalendarAction::Wait => {
                            let value = values[at] + inputs.holding[at] * (time - previous_time);
                            (value, errors[at])
                        }
                        CalendarAction::Quote(cycle) => quote_value(
                            inputs, cycle, at, time, previous_time, &values, &errors, &history, &nodes, node_below(time),
                            last_read, left_over, holding_bound, ranges[at], window_ranges[at], &index_of,
                            &|to, step| amplitude(inputs, &nodes, to, step, holding_bound, gain_bound, deviation_ranges[to]),
                            work,
                        )?,
                    };
                    next[at] = value;
                    next_errors[at] = error;
                }
                // A settlement at this time is paid on the inventory held
                // here by a state that waits (a quote's cycle pays it on the
                // inventory its cycle holds then, `quote_value`).
                let settled = settled_at(time);
                if settled != 0.0 {
                    for at in 0..count {
                        if matches!(inputs.actions[at], CalendarAction::Wait) {
                            next[at] += settled * inputs.lots[at] as f64;
                        }
                    }
                }
                values = next;
                errors = next_errors;
            }
            for (at, &value) in values.iter().enumerate() {
                lows[at] = lows[at].min(value);
                highs[at] = highs[at].max(value);
            }
            output.times += 1;
        }
        // Keep this time for later reads, within the longest lag.
        work.charge(count)?;
        history.push(inputs, time, &values, &errors, kept);
        if index >= from && index <= at_now {
            if let (Some(prior), Some(prior_scores), Some(&previous)) = (output.value_errors.last(), output.scores.last(), output.nodes.last()) {
                // Inside the segment V stays within its chord (exact for the
                // affine part), the distance of the two node deviations (the
                // right one at its left limit, before a settlement there),
                // their errors, and the step's amplitude (`amplitude`).
                let step = time - previous;
                let settled = settled_at(time);
                work.charge(reach_work)?;
                let deviation_ranges = history.reach_deviation_ranges(&reaches);
                // Per state: a difference of two states reads each one's
                // own band, not the largest of all (`PointValueStrip`).
                let segment: Vec<f64> = (0..count).map(|at| {
                    let left = prior_scores[at] - inputs.gain[at] * previous;
                    let right = values[at] - settled * inputs.lots[at] as f64 - inputs.gain[at] * time;
                    errors[at].max(prior[at]) + (right - left).abs()
                        + amplitude(inputs, &nodes, at, step, holding_bound, gain_bound, deviation_ranges[at])
                }).collect();
                output.errors.push(segment);
            }
            output.nodes.push(time);
            output.scores.push(values.clone());
            output.value_errors.push(errors.clone());
            output.settlements.push(if time == 0.0 { end_cash } else { settled_at(time) });
        }
        if index == at_now {
            let before = &output.scores[output.scores.len().saturating_sub(2)];
            let span = time - output.nodes[output.nodes.len().saturating_sub(2)];
            output.at_now = values.clone();
            output.slope = (0..count).map(|at| if span > 0.0 { (values[at] - before[at]) / span } else { inputs.gain[at] }).collect();
            break;
        }
        previous_time = time;
    }
    if output.at_now.len() != count || output.nodes.len() < 2 {
        return Err("calendar values lack the current time".into());
    }
    if output.scores.iter().chain(&output.value_errors).flatten().any(|value| !value.is_finite()) {
        return Err("Unknown: calendar values are not finite".into());
    }
    Ok(output)
}

/// The value of a quoting state `at` at `time` left and its error, from its
/// cycle truncated at the node cells below `time` (`node` = the number of
/// nodes at or below it).
#[allow(clippy::too_many_arguments)]
fn quote_value(
    inputs: &CalendarInputs<'_>, cycle: &ReferenceCycle, at: usize, time: f64, previous_time: f64,
    values: &[f64], errors: &[f64], history: &History, nodes: &[f64], node: usize, last_read: usize, left_over: f64,
    holding_bound: f64, value_range: f64, window_range: f64, index_of: &dyn Fn(i64) -> Option<usize>,
    amplitude: &dyn Fn(usize, f64) -> f64, work: &mut dyn SolverWork,
) -> Result<(f64, f64)> {
    let q = inputs.lots[at];
    let side = i64::from(cycle.side);
    let width = cycle.truncated.first().map_or(0, |node| node.running.len());
    let target = |k: usize| -> Result<usize> {
        index_of(q + side * k as i64).ok_or_else(|| "Unknown: a cycle's fills leave the calendar lattice".into())
    };
    // The value of state `to` at `when` left and its error: the history, or
    // the current time's previous value inside the step being computed.
    let read = |to: usize, when: f64| -> (f64, f64) {
        if when >= previous_time {
            // Inside the step being computed: the previous time's deviation
            // on the affine line, within the step's amplitude.
            let step = time - previous_time;
            return (values[to] + inputs.gain[to] * (when - previous_time), errors[to] + amplitude(to, step));
        }
        history.read(inputs, to, when, amplitude)
            .or_else(|| inputs.start.as_ref().and_then(|start| start.read(inputs.gain, to, when)))
            .unwrap_or((values[to], errors[to] + value_range))
    };
    let (mut value, mut error) = (0.0, 0.0);
    // The node at or below the elapsed time `time` (the cycle started at
    // `time` left): its truncation, and the cell up to the next node.
    let below = node.checked_sub(1);
    let truncation = below.map(|h| &cycle.truncated[h]);
    // Reward to min(σ, time) and the ends inside each node cell.
    if let Some(cut) = truncation {
        value += cut.profit - inputs.request_weight * cut.requests - inputs.capital_weight * cut.capital_seconds;
        for k in 0..width {
            value += inputs.holding[target(k)?] * cut.holding[k];
        }
        error += cut.error.money + inputs.request_weight.abs() * cut.error.requests
            + inputs.capital_weight.abs() * cut.error.capital_seconds
            + holding_bound * cut.error.seconds + window_range * cut.error.mass;
    } else {
        // Before the first node only the Post has happened.
        value -= inputs.request_weight;
    }
    // E[min(σ, v)] = Σ_k holding_k(v) and the running mass at v, per node
    // (the start: 0 and 1).
    let minimum = |h: Option<usize>| h.map_or(0.0, |h| cycle.truncated[h].holding.iter().sum::<f64>());
    let running = |h: Option<usize>| h.map_or(1.0, |h| cycle.truncated[h].running.iter().sum::<f64>());
    for h in 0..node.min(last_read + 1) {
        let lower = if h == 0 { None } else { Some(&cycle.truncated[h - 1]) };
        let cut = &cycle.truncated[h];
        let (cell_start, cell_end) = (if h == 0 { 0.0 } else { nodes[h - 1] }, nodes[h]);
        let masses: Vec<f64> = (0..width).map(|k| (cut.ended[k] - lower.map_or(0.0, |lower| lower.ended[k])).max(0.0)).collect();
        let total: f64 = masses.iter().sum();
        if total <= 0.0 {
            continue;
        }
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
        let moment_error = cut.error.seconds + cell_end * cut.error.mass
            + lower.map_or(0.0, |lower| lower.error.seconds + cell_start * lower.error.mass);
        let mut slopes = Vec::with_capacity(width);
        for (k, &mass) in masses.iter().enumerate() {
            if mass <= 0.0 {
                continue;
            }
            let to = target(k)?;
            let reads = cell_reads(history, inputs.gain[to], (time - cell_end).max(0.0), (time - cell_start).max(0.0), time, &|when| read(to, when));
            work.charge(reads.points)?;
            value += mass * (reads.intercept + 0.5 * (reads.residual.0 + reads.residual.1));
            error += mass * (0.5 * (reads.residual.1 - reads.residual.0) + reads.error);
            slopes.push((reads.slope, mass));
        }
        let (least, largest) = moment_range(&slopes, cell_start, cell_end, (moment - moment_error, moment + moment_error));
        value -= 0.5 * (least + largest);
        error += 0.5 * (largest - least);
    }
    // Ends past the last node read (or the last the queue stage computed):
    // their mass at the largest value range, and the flights of the orders
    // still running there (#660 review N3).
    if nodes.get(last_read).is_some_and(|&last| time > last) {
        error += left_over * (value_range + per_order(&cycle.truncated[last_read], inputs.request_weight, inputs.capital_weight, holding_bound));
    }
    // Still running at `time` (the elapsed time since the Post): closed at
    // the authorization end through the terminal flight, then G.
    if let Some(cut) = truncation {
        let mut terminal_value = cut.terminal_profit - inputs.request_weight * cut.terminal_requests
            - inputs.capital_weight * cut.terminal_capital_seconds;
        for k in 0..width {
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
            error += bound.reward + bound.terminal + (bound.ended + bound.running) * window_range;
        }
    } else if let Some(first) = cycle.truncated.first() {
        // Before the first node: the whole first cell is unresolved.
        let start = CycleTruncation {
            seconds: 0.0, running: { let mut running = vec![0.0; width]; if width > 0 { running[0] = 1.0; } running }, unanswered_rejection: 0.0,
            ended: vec![0.0; width], profit: 0.0, requests: 1.0, capital_seconds: 0.0, holding: vec![0.0; width],
            terminal: vec![0.0; width], terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
            terminal_holding: vec![0.0; width], filled_lots: 0.0, price_moves: 0.0, recede_moves: 0.0,
            terminal_filled_lots: 0.0, terminal_price_moves: 0.0, error: Default::default(),
            // The flight's per-order bounds hold at every node alike.
            terminal_order_money: first.terminal_order_money, terminal_order_seconds: first.terminal_order_seconds,
            terminal_order_capital_seconds: first.terminal_order_capital_seconds,
        };
        let bound = cell_bound(&start, first, inputs.request_weight, inputs.capital_weight, holding_bound);
        value += inputs.terminal[at];
        error += bound.reward + bound.terminal + (bound.ended + bound.running + 1.0) * window_range;
    }
    // Funding settled while the cycle runs, whether or not `time` has
    // reached the first node (#663 012cc792: a settlement before the first
    // node was not booked): on the inventory held at the settlement (the
    // ends before it carry it in their own values).
    let span = inputs.lots.first().zip(inputs.lots.last()).map_or(0.0, |(low, high)| high.abs_diff(*low) as f64);
    for &(settlement, cash) in &inputs.funding {
        if !(0.0 < settlement && settlement <= time) {
            continue;
        }
        let elapsed = time - settlement;
        let held_at = nodes.partition_point(|&node| node <= elapsed).checked_sub(1);
        let held = held_at.map(|h| &cycle.truncated[h]);
        let running: &[f64] = held.map_or(&[][..], |held| &held.running);
        let base: f64 = if held.is_none() { q as f64 } else { 0.0 };
        value += cash * (base + running.iter().enumerate().map(|(k, mass)| mass * (q + side * k as i64) as f64).sum::<f64>());
        if held.is_none() && elapsed > 0.0
            && let Some(first) = cycle.truncated.first()
        {
            // Before the first node the initial inventory is booked; the
            // inventory may have moved by the lots filled by the first node,
            // or left the cycle with its ended mass and the law's own error.
            let ended = first.ended.iter().sum::<f64>();
            error += cash.abs() * (first.filled_lots + span * (ended + 2.0 * first.error.mass));
        }
        if let Some(h) = held_at
            && let Some(next) = cycle.truncated.get(h + 1)
        {
            let bound = cell_bound(&cycle.truncated[h], next, 0.0, 0.0, 0.0);
            error += cash.abs() * bound.running * (q.unsigned_abs() as f64 + width as f64);
        }
    }
    Ok((value, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #660 review: a recursion its deadline stops before any calendar time
    /// is computed must not extend the reference line with no error. One
    /// state with zero terminal value whose reference gain is 1 per second
    /// (a cycle that pays 1 only after a deterministic 1 s completion): its
    /// exact value at 0.5 s left is 0, and an affine extension would publish
    /// 0.5 with the zero range of the values computed (the terminal one).
    #[test]
    fn a_stopped_recursion_publishes_nothing() {
        let inputs = CalendarInputs {
            lots: vec![0], actions: vec![CalendarAction::Wait], holding: &[0.0], terminal: &[0.0], funding: Vec::new(),
            request_weight: 0.0, capital_weight: 0.0, gain: &[1.0], bias: &[0.0], step_seconds: 0.25, start: None,
        };
        let mut work: usize = 1 << 30;
        let stopped = calendar_values(&inputs, 1.0, 0.5, 0.5, Some(std::time::Instant::now()), &mut work);
        assert!(stopped.is_err_and(|reason| reason.starts_with("Unknown: calendar recursion stopped")));
    }

    /// A cycle that rests 0.5 s (no fill) and then ends at its start
    /// inventory, paying 1 at its end (#663 fixtures).
    fn cycle() -> ReferenceCycle {
        let node = |seconds: f64, running: f64, ended: f64, profit: f64| CycleTruncation {
            seconds, running: vec![running], unanswered_rejection: 0.0, ended: vec![ended], profit, requests: 0.0,
            capital_seconds: 0.0, holding: vec![seconds], terminal: vec![running],
            terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
            terminal_holding: vec![0.0], filled_lots: 0.0, price_moves: 0.0, recede_moves: 0.0,
            terminal_filled_lots: 0.0, terminal_price_moves: 0.0, terminal_order_money: 0.0,
            terminal_order_seconds: 0.0, terminal_order_capital_seconds: 0.0,
            error: super::super::kernel::TruncationError::default(),
        };
        ReferenceCycle {
            side: 1,
            rows: vec![super::super::kernel::CycleRow {
                probability: 1.0, reach: vec![1.0], rest: vec![1.0], profit: 1.0, requests: 0.0, capital_seconds: 0.0,
            }],
            rejection: super::super::kernel::RejectionLaw {
                share: super::super::interval::Interval::point(0.0), clock: Vec::new(), tail: (0.0, 0.0, None),
                fixed: true, margin: 0.0,
            },
            window_seconds: 1.0,
            truncated: vec![node(0.5, 1.0, 0.0, 0.0), node(1.0, 0.0, 1.0, 1.0)],
        }
    }

    /// #663 012cc792: a settlement before the cycle's first node is paid
    /// on the inventory held (one lot, cash 1).
    #[test]
    fn funding_before_the_first_node_is_booked() {
        let cycle = cycle();
        let inputs = CalendarInputs {
            lots: vec![1], actions: vec![CalendarAction::Quote(&cycle)], holding: &[0.0], terminal: &[0.0],
            funding: vec![(0.25, 1.0)], request_weight: 0.0, capital_weight: 0.0, gain: &[1.0], bias: &[0.0],
            step_seconds: 0.5, start: None,
        };
        let mut work: usize = 1 << 20;
        let values = calendar_values(&inputs, 1.0, 0.25, 0.0, None, &mut work).unwrap();
        assert_eq!(values.at_now, [1.0]);
    }

    /// #659 106ce6d1 / #663 27c19db5: the truncation's request error is
    /// priced at the request weight.
    #[test]
    fn the_truncations_request_error_is_priced() {
        let cycle = cycle();
        let mut uncertain = cycle.clone();
        uncertain.truncated[0].error.requests = 1.0;
        let inputs = |cycle| CalendarInputs {
            lots: vec![0], actions: vec![CalendarAction::Quote(cycle)], holding: &[0.0], terminal: &[0.0],
            funding: Vec::new(), request_weight: 3.0, capital_weight: 0.0, gain: &[1.0], bias: &[0.0],
            step_seconds: 0.5, start: None,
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
                requests: 0.0, capital_seconds: 0.0, holding: vec![0.5 * back.min(v) + 0.5 * filled.min(v), 0.0],
                terminal: vec![running, 0.0], terminal_profit: 0.0, terminal_requests: 0.0, terminal_capital_seconds: 0.0,
                terminal_holding: vec![0.0; 2], filled_lots: ended[1], price_moves: 0.0, recede_moves: 0.0,
                terminal_filled_lots: 0.0, terminal_price_moves: 0.0, terminal_order_money: 0.0,
                terminal_order_seconds: 0.0, terminal_order_capital_seconds: 0.0,
                error: super::super::kernel::TruncationError::default(),
            }
        }).collect();
        ReferenceCycle { truncated, ..cycle() }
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

    fn two_clock_inputs(cycle: &ReferenceCycle) -> CalendarInputs<'_> {
        CalendarInputs {
            lots: vec![0, 1], actions: vec![CalendarAction::Quote(cycle), CalendarAction::Wait], holding: &[1.0, 30.0],
            terminal: &[0.0, 0.0], funding: Vec::new(), request_weight: 0.0, capital_weight: 0.0,
            gain: &[30.0, 30.0], bias: &[0.0, 0.0], step_seconds: 0.25, start: None,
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
        let now = 6.0;
        for swapped in [false, true] {
            let exact = two_clock_exact(now, swapped);
            let other = two_clock_exact(now, !swapped);
            assert!((exact - other).abs() > 1.0, "the counterexample's two values differ: {exact} {other}");
            let coarse = two_clock_cycle(&[4.0], swapped);
            let output = calendar_values(&two_clock_inputs(&coarse), now, now, 0.0, None, &mut work).unwrap();
            let (value, coarse_error) = (output.at_now[0], output.value_errors.last().unwrap()[0]);
            assert!((value - exact).abs() <= coarse_error && (value - other).abs() <= coarse_error,
                "one cell: {value} ± {coarse_error} covers {exact} and {other}");
            let fine = two_clock_cycle(&[1.0, 3.0, 4.0], swapped);
            let output = calendar_values(&two_clock_inputs(&fine), now, now, 0.0, None, &mut work).unwrap();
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
            terminal: &[0.0, 0.0], funding: vec![(10.0, 2.0)], request_weight: 0.0, capital_weight: 0.0,
            gain: &[3.0, 5.0], bias: &[0.0, 0.0], step_seconds: 1.0,
            start: Some(CalendarStart {
                time: 10.0, values: vec![32.0, 54.0], errors: vec![0.0, 0.5], line: vec![0.0, 0.0],
                below: vec![(0.0, 0.5), (10.0, 0.5)], exact: vec![true, false], lacking: vec![false, false], hull: 0.5,
            }),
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
            lots: vec![0], actions: vec![CalendarAction::Wait], holding: &[0.0], terminal: &[0.0], funding: Vec::new(),
            request_weight: 0.0, capital_weight: 0.0, gain: &[0.0], bias: &[0.0], step_seconds: 0.5, start: None,
        };
        let mut work: usize = 10;
        let result = calendar_values(&inputs, 1e12, 1e12, 0.0, None, &mut work);
        assert!(matches!(result, Err(reason) if solver_resource_exhausted(&reason)));
    }
}
