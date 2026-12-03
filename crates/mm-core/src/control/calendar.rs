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
//! - a value read between two calendar times is interpolated, within the
//!   range of its two neighbours, their errors and the step's amplitude
//!   (`amplitude`: how far a fresh cycle can move V within one step);
//! - every value read carries the error published with it;
//! - the truncation law's own error (`TruncationError`) at every node read;
//! - past the cycles' last node read, the running mass left times the
//!   largest value range.
//! Far from a boundary the values are affine in time (the cycles have ended
//! and every value is a convex combination of earlier ones): a segment
//! whose deviation from g t + b has a range within binary64 precision over
//! the longest lag read is extended on that line, the range its error. At
//! the solve's deadline the same extension is taken from where the
//! recursion stands, its range the published error.

use super::inventory::{SolverWork, reserve_solver_items, solver_resource_exhausted};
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
/// - `terminal`: the change of the terminal flight's own reward, the
///   running mass that moves times the per-order bound of a flight
///   (its fills' money, one Cancel, its margin and its holding).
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
    // The terminal flight of an order still running at any time of the cell
    // earns at most `terminal_order_money` from its fills, pays at most one
    // Cancel, `terminal_order_capital_seconds` of margin and
    // `terminal_order_seconds` of holding (`kernel::CycleTruncation`, each an
    // upper bound from that order's state over the whole cell). Only the
    // running mass that moves inside the cell changes which flights there
    // are and from which state (#660 review B3).
    let per_order = low.terminal_order_money + request_weight.abs() + capital_weight.abs() * low.terminal_order_capital_seconds
        + holding * low.terminal_order_seconds;
    let terminal = running * per_order;
    CellBound { ended, running, reward, terminal }
}

/// The history of computed calendar times kept for the reads of later
/// ones: times increasing, each state's value and own error.
struct History {
    times: std::collections::VecDeque<f64>,
    values: std::collections::VecDeque<Vec<f64>>,
    errors: std::collections::VecDeque<Vec<f64>>,
}

impl History {
    /// The value of state `at` at `time` and its error: interpolated between
    /// the two calendar times around it, its error their larger error, the
    /// distance between their values, and `amplitude(at, step)`, the bound
    /// on how far V moves beyond its two ends inside one step
    /// (`Amplitude`). None before the kept history.
    fn read(&self, at: usize, time: f64, amplitude: &dyn Fn(usize, f64) -> f64) -> Option<(f64, f64)> {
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
        let (left, right) = (self.values[low][at], self.values[high][at]);
        Some((left + share * (right - left),
            self.errors[low][at].max(self.errors[high][at]) + (right - left).abs() + amplitude(at, step)))
    }
}

/// How far a state's value V(t′) can move beyond the range of its values at
/// the two calendar times t_i < t′ < t_{i+1} around it, the step Δt = t_{i+1} − t_i
/// (#660 review B4): a state that waits is linear in time (zero); a quoting
/// state's value starts a fresh cycle at t′, which within Δt of elapsed time
/// earns at most its holding reward, pays at most its requests, and moves
/// (ends or fills) with at most the mass `ended + filled_lots` of its
/// truncation at the first node at or above Δt; a moved mass reads a value
/// anywhere in the range computed so far.
fn amplitude(
    inputs: &CalendarInputs<'_>, nodes: &[f64], at: usize, step: f64, holding_bound: f64, value_range: f64,
) -> f64 {
    match &inputs.actions[at] {
        CalendarAction::Wait => 0.0,
        CalendarAction::Quote(cycle) => {
            let index = nodes.partition_point(|&node| node < step);
            let Some(node) = cycle.truncated.get(index).or(cycle.truncated.last()) else { return value_range };
            let moved = node.ended.iter().sum::<f64>() + node.filled_lots;
            holding_bound * step + inputs.request_weight.abs() * node.requests + value_range * moved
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
    let holding_bound = inputs.holding.iter().fold(0.0_f64, |largest, rate| largest.max(rate.abs()));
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
    // precision: the ends after it are counted at the largest value range
    // (`left_over`).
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
    let mut history = History { times: Default::default(), values: Default::default(), errors: Default::default() };
    // The published part: from the last time at or below `low`.
    let from = times.partition_point(|&time| time <= low).saturating_sub(1);
    let at_now = times.iter().position(|&time| time == now).ok_or("calendar lacks the current time")?;
    let mut output = CalendarOutput {
        nodes: Vec::new(), scores: Vec::new(), errors: Vec::new(), settlements: Vec::new(), value_errors: Vec::new(),
        at_now: Vec::new(), slope: Vec::new(), stopped: None, times: 0, extended: 0, completed: 1.0,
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
    let mut deviation_low = vec![f64::INFINITY; count];
    let mut deviation_high = vec![f64::NEG_INFINITY; count];
    let mut segment_start = 0.0;
    // The range of every value computed so far: a read before the kept
    // history is within it.
    let (mut floor, mut ceiling) = values.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &value| (low.min(value), high.max(value)));
    let span = (inputs.lots[count - 1] - inputs.lots[0]).unsigned_abs() as f64;
    for (index, &time) in times.iter().enumerate() {
        if index > 0 {
            if boundaries.iter().any(|&end| end == previous_time) {
                segment_start = previous_time;
                (deviation_low, deviation_high) = (vec![f64::INFINITY; count], vec![f64::NEG_INFINITY; count]);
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
            let tracked = deviation_low.iter().zip(&deviation_high).all(|(low, high)| low <= high);
            let range = if tracked {
                deviation_low.iter().zip(&deviation_high).map(|(low, high)| (high - low) / 2.0).fold(0.0_f64, f64::max)
            } else { f64::INFINITY };
            let carried = errors.iter().copied().fold(0.0_f64, f64::max);
            let scale = values.iter().fold(0.0_f64, |scale, value| scale.max(value.abs()));
            let middle = |low: &[f64], high: &[f64]| -> Vec<f64> {
                (0..count).map(|at| (low[at] + high[at]) / 2.0).collect()
            };
            if let Some(reason) = out {
                // From here the values follow g t + b + the deviation's
                // middle, within its range over the segment so far (or, not
                // yet tracked, the deviation now and the largest value
                // range); a later settlement is paid on an inventory anywhere
                // in the lattice.
                let (deviation, bound) = if tracked {
                    (middle(&deviation_low, &deviation_high), range + carried)
                } else {
                    ((0..count).map(|at| values[at] - inputs.gain[at] * previous_time - inputs.bias[at]).collect(),
                        carried + (ceiling - floor))
                };
                output.stopped.get_or_insert_with(|| format!(
                    "{reason} at {previous_time:.0} s left: later calendar times extended on the affine line within {bound:.3e}"));
                extension = Some((deviation, bound, false));
            } else if extension.is_none() && tracked && range <= f64::EPSILON * scale {
                // Settled: every cycle read has ended within the segment, so
                // each value is a convex combination of earlier ones and the
                // deviation's range can only shrink (`calendar_values`).
                extension = Some((middle(&deviation_low, &deviation_high), range + carried, true));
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
                            &|to, step| amplitude(inputs, &nodes, to, step, holding_bound, ceiling - floor),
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
                    for at in 0..count {
                        let deviation = values[at] - inputs.gain[at] * time - inputs.bias[at];
                        deviation_low[at] = deviation_low[at].min(deviation);
                        deviation_high[at] = deviation_high[at].max(deviation);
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
        history.times.push_back(time);
        history.values.push_back(values.clone());
        history.errors.push_back(errors.clone());
        while history.times.len() > kept {
            history.times.pop_front();
            history.values.pop_front();
            history.errors.pop_front();
        }
        if index >= from && index <= at_now {
            if let (Some(prior), Some(&previous)) = (output.value_errors.last(), output.nodes.last()) {
                // Inside the segment V stays within the hull of its two node
                // values, their errors, and the step's amplitude (`amplitude`).
                let step = time - previous;
                let segment = (0..count).map(|at| errors[at].max(prior[at])
                    + amplitude(inputs, &nodes, at, step, holding_bound, ceiling - floor)).fold(0.0_f64, f64::max);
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
            // Inside the step being computed: the previous time's value on
            // its affine line, within the step's own movement.
            let step = time - previous_time;
            return (values[to] + inputs.gain[to] * (when - previous_time),
                errors[to] + (inputs.gain[to] * step).abs() + amplitude(to, step));
        }
        history.read(to, when, amplitude).unwrap_or((values[to], errors[to] + value_range))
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
    // Ends past the last node read: their mass at the largest value range.
    if node > last_read + 1 {
        error += left_over * value_range;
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
