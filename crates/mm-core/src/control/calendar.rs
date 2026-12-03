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
//! Far from a boundary the values are affine in time (the cycles have ended
//! and every value is a convex combination of earlier ones). The deviation
//! is tracked over consecutive windows of the longest lag read: once a
//! whole window's range is no wider than the window before it and within
//! the ranking precision (`CalendarInputs::resolution`), the segment
//! is extended on g t + b + the window's middle deviation, its error the
//! window's half range, the window's largest value error, and the drift of
//! the two windows' mean deviations carried to the extension's end. At the
//! solve's deadline the extension is taken from where the recursion stands,
//! within the largest value range.

use super::inventory::{SolverWork, reserve_solver_items, solver_resource_exhausted};
use super::kernel::{CycleTruncation, ReferenceCycle};
use crate::Result;
use serde::{Deserialize, Serialize};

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
    /// The ranking precision (USDC): a segment's deviation is taken as
    /// contracted once a whole window's range is within it
    /// (`BoundaryWindow`).
    pub resolution: f64,
}

pub(crate) struct CalendarOutput {
    /// The published times, increasing, from below the read window to `now`.
    pub nodes: Vec<f64>,
    /// Scores at each node (after a settlement there).
    pub scores: Vec<Vec<f64>>,
    /// Per published segment, the bound on every state's value inside it
    /// beyond the hull of its two node scores, its node values' own errors
    /// included.
    pub errors: Vec<f64>,
    /// Funding cash per long lot settled at each published node.
    pub settlements: Vec<f64>,
    /// Per published node, each state's own value error.
    pub value_errors: Vec<Vec<f64>>,
    /// V and ∂V/∂t at `now`, a node.
    pub at_now: Vec<f64>,
    pub slope: Vec<f64>,
    /// Set when a segment was extended at the deadline or the resources.
    pub stopped: Option<String>,
    /// Calendar times computed, extended, and the largest error published.
    pub times: usize,
    pub extended: usize,
    /// The share of the calendar times the recursion itself computed among
    /// those it had to (an extension at the deadline or the resources
    /// counts as not computed; one because a segment settled counts as
    /// computed).
    pub completed: f64,
    /// Per boundary (the operating end, each settlement) whose transient
    /// contracted before `now`: how long after it the deviation's window
    /// range fell within the ranking precision, and the evidence.
    pub windows: Vec<BoundaryWindow>,
}

/// The transient after one boundary of the calendar, as measured by the
/// recursion (#660, R3 §10: V = g t + b + the transient, contracting at the
/// policy's mixing speed): a whole lag window ending `seconds` after the
/// boundary had every state's deviation d = V − g t − b within
/// `half_range` of its middle, no wider than the window before, whose mean
/// deviations differ from it by `drift` per second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryWindow {
    /// The boundary, in seconds before the operating end (0: the end).
    pub boundary: f64,
    pub seconds: f64,
    pub half_range: f64,
    pub drift: f64,
    /// The largest value error recorded in the window.
    pub error: f64,
}

impl BoundaryWindow {
    /// The bound on a state's deviation from its middle at `elapsed`
    /// seconds after the boundary, at least `seconds`: the window's half
    /// range and value error, and the drift carried there.
    pub fn bound(&self, elapsed: f64) -> f64 {
        self.half_range + self.error + self.drift * (elapsed - self.seconds).max(0.0)
    }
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
    /// Per kept time, the least and largest deviation d = V − g t − b over
    /// the states (`deviation_range`).
    deviations: std::collections::VecDeque<(f64, f64)>,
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

    /// Keep `time` with its values and errors, and its deviations' bounds;
    /// past `kept` times the oldest leaves.
    fn push(&mut self, inputs: &CalendarInputs<'_>, time: f64, values: &[f64], errors: &[f64], kept: usize) {
        let bounds = values.iter().enumerate().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (at, value)| {
            let deviation = value - inputs.gain[at] * time - inputs.bias[at];
            (low.min(deviation), high.max(deviation))
        });
        self.times.push_back(time);
        self.values.push_back(values.to_vec());
        self.errors.push_back(errors.to_vec());
        self.deviations.push_back(bounds);
        while self.times.len() > kept {
            self.times.pop_front();
            self.values.pop_front();
            self.errors.pop_front();
            self.deviations.pop_front();
        }
    }

    /// The range of every state's deviation d = V − g t − b over the kept
    /// times: the window a cycle started now reads.
    fn deviation_range(&self) -> f64 {
        let (low, high) = self.deviations.iter().fold((f64::INFINITY, f64::NEG_INFINITY),
            |(low, high), &(least, largest)| (low.min(least), high.max(largest)));
        if low <= high { high - low } else { 0.0 }
    }
}

/// The deviation d = V − g t − b tracked over one window of the longest
/// lag (#660 review N2): every value in a later window is a convex
/// combination of values one lag back, so once a whole window's range is
/// no wider than the window before it, the deviation stays within the
/// window's range, its values' errors, and the drift of the windows' mean
/// deviations (a gain of the review law off the recursion's own growth).
struct Window {
    start: f64,
    low: Vec<f64>,
    high: Vec<f64>,
    sum: Vec<f64>,
    samples: usize,
    /// The largest value error recorded.
    error: f64,
    /// Per second, the largest change of a state's mean deviation from the
    /// window before.
    drift: Option<f64>,
}

impl Window {
    fn new(start: f64, count: usize) -> Self {
        Self { start, low: vec![f64::INFINITY; count], high: vec![f64::NEG_INFINITY; count], sum: vec![0.0; count],
            samples: 0, error: 0.0, drift: None }
    }

    fn record(&mut self, inputs: &CalendarInputs<'_>, time: f64, values: &[f64], errors: &[f64]) {
        for (at, value) in values.iter().enumerate() {
            let deviation = value - inputs.gain[at] * time - inputs.bias[at];
            self.low[at] = self.low[at].min(deviation);
            self.high[at] = self.high[at].max(deviation);
            self.sum[at] += deviation;
        }
        self.samples += 1;
        self.error = errors.iter().fold(self.error, |largest, &error| largest.max(error));
    }

    /// The widest range of a state's deviation.
    fn width(&self) -> f64 {
        self.low.iter().zip(&self.high).map(|(low, high)| high - low).fold(0.0_f64, f64::max)
    }

    fn middle(&self) -> Vec<f64> {
        self.low.iter().zip(&self.high).map(|(low, high)| (low + high) / 2.0).collect()
    }

    fn drift_from(&self, before: &Window, lag: f64) -> f64 {
        let mean = |window: &Window, at: usize| window.sum[at] / window.samples.max(1) as f64;
        (0..self.sum.len()).map(|at| (mean(self, at) - mean(before, at)).abs()).fold(0.0_f64, f64::max) / lag
    }
}

/// How far a state's deviation d(t′) = V(t′) − g t′ − b can move beyond the
/// range of its deviations at the two calendar times t_i < t′ < t_{i+1}
/// around it, the step Δt = t_{i+1} − t_i (#660 review N1): a state that
/// waits is linear in time (zero); a quoting state's value starts a fresh
/// cycle at t′, which within Δt of elapsed time earns at most its holding
/// reward, pays at most its requests, and moves (ends or fills) with at
/// most the mass `ended + filled_lots` of its truncation at the first node
/// at or above Δt; a moved mass reads a deviation anywhere in the read
/// window's range (`deviation_range`), shifted by at most the largest
/// |g|·Δt, and changes its terminal flight by at most one flight's bound.
#[allow(clippy::too_many_arguments)]
fn amplitude(
    inputs: &CalendarInputs<'_>, nodes: &[f64], at: usize, step: f64, holding_bound: f64, gain_bound: f64,
    deviation_range: f64, value_range: f64,
) -> f64 {
    match &inputs.actions[at] {
        CalendarAction::Wait => 0.0,
        CalendarAction::Quote(cycle) => {
            let index = nodes.partition_point(|&node| node < step);
            let Some(node) = cycle.truncated.get(index).or(cycle.truncated.last()) else { return value_range };
            let moved = node.ended.iter().sum::<f64>() + node.filled_lots;
            holding_bound * step + inputs.request_weight.abs() * node.requests
                + moved * (deviation_range + gain_bound * step
                    + per_order(node, inputs.request_weight, inputs.capital_weight, holding_bound))
        }
    }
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
        || !(inputs.resolution.is_finite() && inputs.resolution > 0.0)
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
    let mut times: Vec<f64> = vec![0.0];
    let mut start = 0.0;
    for &end in &boundaries {
        let steps = ((end - start) / inputs.step_seconds).ceil().max(1.0);
        let step = (end - start) / steps;
        let mut segment: Vec<f64> = (1..steps as u64).map(|k| start + k as f64 * step).collect();
        segment.push(end);
        if start == 0.0 {
            segment.extend(nodes.iter().copied().filter(|&node| node < end));
        }
        segment.extend([now, low].into_iter().filter(|&time| start < time && time <= end));
        segment.sort_unstable_by(f64::total_cmp);
        segment.dedup();
        times.extend(segment);
        start = end;
    }
    work.charge(times.len())?;
    reserve_solver_items::<f64>(work, times.len())?;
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
        match reserve_solver_items::<f64>(work, kept.saturating_mul(count).saturating_mul(2)) {
            Ok(()) => break,
            Err(reason) if solver_resource_exhausted(&reason) && kept > 2 => kept = (kept / 2).max(2),
            Err(reason) => return Err(reason),
        }
    }
    let mut history = History {
        times: Default::default(), values: Default::default(), errors: Default::default(), deviations: Default::default(),
    };
    // The published part: from the last time at or below `low`.
    let from = times.partition_point(|&time| time <= low).saturating_sub(1);
    let at_now = times.iter().position(|&time| time == now).ok_or("calendar lacks the current time")?;
    let mut output = CalendarOutput {
        nodes: Vec::new(), scores: Vec::new(), errors: Vec::new(), settlements: Vec::new(), value_errors: Vec::new(),
        at_now: Vec::new(), slope: Vec::new(), stopped: None, times: 0, extended: 0, completed: 1.0, windows: Vec::new(),
    };
    let settled_at = |time: f64| inputs.funding.iter().filter(|&&(at, _)| at == time).map(|&(_, cash)| cash).sum::<f64>();
    // t = 0: the terminal disposal, with a settlement at the operating end.
    let end_cash = inputs.funding.iter().filter(|&&(at, _)| at <= 0.0).map(|&(_, cash)| cash).sum::<f64>();
    let mut values: Vec<f64> = (0..count).map(|at| inputs.terminal[at] + end_cash * inputs.lots[at] as f64).collect();
    let mut errors = vec![0.0; count];
    // The node index of each cycle cell below an elapsed time.
    let node_below = |elapsed: f64| nodes.partition_point(|&node| node <= elapsed);
    let mut previous_time = 0.0;
    // An affine extension in force: each state's deviation from g t + b
    // and the bound on every value it gives. One taken at the deadline or
    // the resources lasts to `now`; one taken because the segment settled
    // lasts to the segment's end (`until_boundary`).
    let mut extension: Option<(Vec<f64>, f64, bool)> = None;
    // The deviation tracked over consecutive windows of the longest lag
    // inside a segment, from one lag after its start (#660 review N2).
    let mut window: Option<Window> = None;
    let mut last_window: Option<Window> = None;
    let mut segment_start = 0.0;
    // The range of every value computed so far: a read before the kept
    // history is within it.
    let (mut floor, mut ceiling) = values.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &value| (low.min(value), high.max(value)));
    let span = (inputs.lots[count - 1] - inputs.lots[0]).unsigned_abs() as f64;
    for (index, &time) in times.iter().enumerate() {
        if index > 0 {
            if boundaries.iter().any(|&end| end == previous_time) {
                segment_start = previous_time;
                (window, last_window) = (None, None);
                // A segment's own extension ends at its settlement: the
                // settlement is paid on the inventory held then.
                if extension.as_ref().is_some_and(|(_, _, until_boundary)| *until_boundary) {
                    extension = None;
                }
            }
            let out = if extension.is_some() {
                None
            } else if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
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
                // From here the values follow g t + b + the deviation now,
                // within the largest value range (nothing shows the deviation
                // has stopped moving) and, where two whole windows were
                // compared, their drift carried to `now`; a later settlement
                // is paid on an inventory anywhere in the lattice.
                let carried = errors.iter().copied().fold(0.0_f64, f64::max);
                let drift = last_window.as_ref().and_then(|window| window.drift).unwrap_or(0.0);
                let bound = carried + (ceiling - floor) + drift * (now - previous_time);
                let deviation = (0..count).map(|at| values[at] - inputs.gain[at] * previous_time - inputs.bias[at]).collect();
                output.stopped.get_or_insert_with(|| format!(
                    "{reason} at {previous_time:.0} s left: later calendar times extended on the affine line within {bound:.3e}"));
                extension = Some((deviation, bound, false));
            }
            if let Some((deviation, bound, until_boundary)) = &mut extension {
                let settled = settled_at(time);
                for at in 0..count {
                    values[at] = inputs.gain[at] * time + inputs.bias[at] + deviation[at];
                    errors[at] = *bound;
                }
                if settled != 0.0 {
                    // The settlement is paid on the inventory held at it.
                    // A segment's own extension ends here: every state is a
                    // no-order state at its own inventory, so it pays on
                    // that inventory exactly, and the recursion resumes from
                    // these values. Past the deadline the inventory then
                    // held may be anywhere in the lattice.
                    for at in 0..count {
                        deviation[at] += settled * inputs.lots[at] as f64;
                        values[at] += settled * inputs.lots[at] as f64;
                    }
                    if !*until_boundary {
                        *bound += settled.abs() * span;
                        for error in &mut errors {
                            *error = *bound;
                        }
                    }
                }
                output.extended += 1;
                if !*until_boundary {
                    output.completed += 1.0;
                }
            } else {
                // The read window's deviation range (`amplitude`).
                work.charge(history.times.len())?;
                let deviation_range = history.deviation_range();
                let mut next = vec![0.0; count];
                let mut next_errors = vec![0.0; count];
                for at in 0..count {
                    let (value, error) = match &inputs.actions[at] {
                        CalendarAction::Wait => {
                            let value = values[at] + inputs.holding[at] * (time - previous_time);
                            (value, errors[at])
                        }
                        CalendarAction::Quote(cycle) => quote_value(
                            inputs, cycle, at, time, previous_time, &values, &errors, &history, &nodes, node_below(time),
                            last_read, left_over, holding_bound, ceiling - floor, &index_of,
                            &|to, step| amplitude(inputs, &nodes, to, step, holding_bound, gain_bound, deviation_range, ceiling - floor),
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
                if time - segment_start >= lag {
                    // Track the deviation; at a whole window's end, extend
                    // the segment when its range is no wider than the window
                    // before it (`Window`).
                    let current = window.get_or_insert_with(|| Window::new(time, count));
                    current.record(inputs, time, &values, &errors);
                    if time - current.start >= lag {
                        let mut closed = window.take().ok_or("calendar window lost")?;
                        if let Some(before) = &last_window {
                            closed.drift = Some(closed.drift_from(before, lag));
                            if closed.width() <= before.width() && closed.width() <= inputs.resolution {
                                let end = boundaries.iter().copied().find(|&end| end >= time).unwrap_or(horizon).min(now);
                                let measured = BoundaryWindow {
                                    boundary: segment_start, seconds: time - segment_start, half_range: closed.width() / 2.0,
                                    drift: closed.drift.unwrap_or(0.0), error: closed.error,
                                };
                                extension = Some((closed.middle(), measured.bound(end - segment_start), true));
                                output.windows.push(measured);
                            }
                        }
                        last_window = Some(closed);
                    }
                }
            }
            for &value in &values {
                floor = floor.min(value);
                ceiling = ceiling.max(value);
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
                let deviation_range = history.deviation_range();
                let segment = (0..count).map(|at| {
                    let left = prior_scores[at] - inputs.gain[at] * previous;
                    let right = values[at] - settled * inputs.lots[at] as f64 - inputs.gain[at] * time;
                    errors[at].max(prior[at]) + (right - left).abs()
                        + amplitude(inputs, &nodes, at, step, holding_bound, gain_bound, deviation_range, ceiling - floor)
                }).fold(0.0_f64, f64::max);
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
    // `completed` counted 1 plus every time extended at the deadline.
    let cut = output.completed - 1.0;
    output.completed = if output.times > 0 { 1.0 - cut / output.times as f64 } else { 1.0 };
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
    holding_bound: f64, value_range: f64, index_of: &dyn Fn(i64) -> Option<usize>,
    amplitude: &dyn Fn(usize, f64) -> f64,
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
        history.read(inputs, to, when, amplitude).unwrap_or((values[to], errors[to] + value_range))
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
        error += cut.error.money + inputs.capital_weight.abs() * cut.error.capital_seconds
            + holding_bound * cut.error.seconds + value_range * cut.error.mass;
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
        // The ends inside the cell at their conditional mean time
        // E[σ | σ ∈ cell] = ΔE[σ; σ ≤ v] / mass, E[σ; σ ≤ v] = E[min(σ, v)] − v·R(v)
        // (#660 review B1): read there, the affine part g·σ of every value
        // is booked exactly; what is left is each value's movement off its
        // affine line over the cell, and the spread of the gains read.
        let ended_by = |h: Option<usize>, v: f64| minimum(h) - v * running(h);
        let mean = ((ended_by(Some(h), cell_end) - ended_by(h.checked_sub(1), cell_start)) / total).clamp(cell_start, cell_end);
        let gain_mean = masses.iter().enumerate().map(|(k, mass)| target(k).map(|to| mass * inputs.gain[to]))
            .sum::<Result<f64>>()? / total;
        for (k, &mass) in masses.iter().enumerate() {
            if mass <= 0.0 {
                continue;
            }
            let to = target(k)?;
            let (read_value, read_error) = read(to, (time - mean).max(0.0));
            let (early, early_error) = read(to, (time - cell_start).max(0.0));
            let (late, late_error) = read(to, (time - cell_end).max(0.0));
            let off_line = |value: f64, when: f64| value - inputs.gain[to] * when;
            let movement = (off_line(early, (time - cell_start).max(0.0)) - off_line(late, (time - cell_end).max(0.0))).abs()
                .max((off_line(read_value, (time - mean).max(0.0)) - off_line(late, (time - cell_end).max(0.0))).abs());
            value += mass * read_value;
            error += mass * (read_error.max(early_error).max(late_error) + movement
                + (inputs.gain[to] - gain_mean).abs() * (cell_end - cell_start));
        }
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
        // Funding settled while the cycle runs: on the inventory held at the
        // settlement (the ends before it carry it in their own values).
        for &(settlement, cash) in &inputs.funding {
            if !(0.0 < settlement && settlement <= time) {
                continue;
            }
            let elapsed = time - settlement;
            let held = nodes.partition_point(|&node| node <= elapsed).checked_sub(1).map(|h| &cycle.truncated[h]);
            let running: &[f64] = held.map_or(&[][..], |held| &held.running);
            let base: f64 = if held.is_none() { q as f64 } else { 0.0 };
            value += cash * (base + running.iter().enumerate().map(|(k, mass)| mass * (q + side * k as i64) as f64).sum::<f64>());
            if let Some(h) = held.and(nodes.partition_point(|&node| node <= elapsed).checked_sub(1)) {
                if let Some(next) = cycle.truncated.get(h + 1) {
                    let bound = cell_bound(&cycle.truncated[h], next, 0.0, 0.0, 0.0);
                    error += cash.abs() * bound.running * (q.unsigned_abs() as f64 + width as f64);
                }
            }
        }
        value += terminal_value;
        // The cell from the node below to `time`.
        if let (Some(h), Some(next)) = (below, cycle.truncated.get(node)) {
            let bound = cell_bound(&cycle.truncated[h], next, inputs.request_weight, inputs.capital_weight, holding_bound);
            error += bound.reward + bound.terminal + (bound.ended + bound.running) * value_range;
        }
    } else if let Some(first) = cycle.truncated.first() {
        // Before the first node: the whole first cell is unresolved.
        let start = CycleTruncation {
            seconds: 0.0, running: { let mut running = vec![0.0; width]; if width > 0 { running[0] = 1.0; } running },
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
        error += bound.reward + bound.terminal + (bound.ended + bound.running + 1.0) * value_range;
    }
    Ok((value, error))
}
