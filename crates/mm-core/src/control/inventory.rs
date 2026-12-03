use super::interval::Interval;
use super::reward::{OperatingConstraints, ValueVector};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Operation limits and host-aware admission for rebuildable solver buffers.
/// Plain work counters remain usable by independent numerical callers.
pub trait SolverWork {
    fn remaining(&self) -> usize;
    fn constrain(&mut self, maximum: usize);
    fn charge(&mut self, amount: usize) -> Result<()>;
    fn reserve(&mut self, additional_bytes: usize) -> Result<()>;
    /// Admit memory only, whatever the time: for work that publishes what
    /// it has when its time ends.
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> { self.reserve(additional_bytes) }
    /// Wall time left before the deadline, when the budget has one.
    fn time_left(&self) -> Option<std::time::Duration> { None }
}

impl SolverWork for usize {
    fn remaining(&self) -> usize { *self }
    fn constrain(&mut self, maximum: usize) { *self = (*self).min(maximum); }
    fn charge(&mut self, amount: usize) -> Result<()> {
        *self = self.checked_sub(amount).ok_or("inventory solver budget exhausted")?;
        Ok(())
    }
    fn reserve(&mut self, _additional_bytes: usize) -> Result<()> { Ok(()) }
}

/// The caller supplies resource observations from the running deployment.
/// Each buffer admission uses current headroom, including live readers holding prior publications.
pub struct ResourceLimitedWork {
    remaining: usize,
    deadline: std::time::Instant,
    check: fn(usize) -> Result<()>,
    /// Charges since the clock was last read: reading it on every unit of
    /// work cost more than the work itself in the live search.
    unclocked: u32,
}

/// Work charges between deadline reads; each charge is at most a few
/// arithmetic operations, so the overshoot is microseconds.
const CHARGES_PER_CLOCK: u32 = 64;

impl ResourceLimitedWork {
    /// Wall time a background solve may spend on a result that is used from
    /// its installation until `until_ns`, both counted from the cut at
    /// `from_ns`: half of that window, so the published result stays usable
    /// at least as long as it took. The one budget of the continuation and
    /// reference solves and of the admission that decides whether to start
    /// them.
    pub fn budget(from_ns: u64, until_ns: u64) -> std::time::Duration {
        std::time::Duration::from_nanos(until_ns.saturating_sub(from_ns) / 2)
    }

    pub fn new(maximum: usize, check: fn(usize) -> Result<()>, started: std::time::Instant, duration: std::time::Duration) -> Result<Self> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        Ok(Self { remaining: maximum, deadline, check, unclocked: 0 })
    }

    pub(super) fn limit_duration(&mut self, started: std::time::Instant, duration: std::time::Duration) -> Result<()> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        self.deadline = self.deadline.min(deadline);
        self.check_time()
    }

    fn check_time(&self) -> Result<()> {
        if std::time::Instant::now() >= self.deadline {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        Ok(())
    }
}

impl SolverWork for ResourceLimitedWork {
    fn time_left(&self) -> Option<std::time::Duration> {
        Some(self.deadline.saturating_duration_since(std::time::Instant::now()))
    }
    fn remaining(&self) -> usize { self.remaining }
    fn constrain(&mut self, maximum: usize) { self.remaining = self.remaining.min(maximum); }
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.unclocked += 1;
        if self.unclocked >= CHARGES_PER_CLOCK {
            self.unclocked = 0;
            self.check_time()?;
        }
        self.remaining.charge(amount)
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> {
        self.check_time()?;
        self.reserve_memory(additional_bytes)?;
        self.check_time()
    }
    fn reserve_memory(&mut self, additional_bytes: usize) -> Result<()> {
        (self.check)(additional_bytes)
            .map_err(|reason| format!("Unknown: inventory solver resource admission stopped: {reason} ({additional_bytes} bytes)"))
    }
}

pub(crate) fn solver_resource_exhausted(reason: &str) -> bool {
    reason == "inventory solver budget exhausted"
        || reason.starts_with("Unknown: inventory solver resource admission stopped:")
}

pub(crate) fn reserve_solver_items<T>(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    reserve_solver_buffers(work, &[(count, std::mem::size_of::<T>())])
}

pub(crate) fn reserve_solver_buffers(work: &mut dyn SolverWork, buffers: &[(usize, usize)]) -> Result<()> {
    let bytes = buffers.iter().try_fold(0usize, |total, &(count, item_bytes)| {
        count.checked_mul(item_bytes).and_then(|bytes| total.checked_add(bytes))
            .ok_or("inventory allocation size overflow")
    })?;
    work.reserve(bytes)
}

/// The point an enclosure holds, when the enclosure is only the outward
/// rounding of a computed point: its width is within sixteen units in the
/// last place of its magnitude (a handful of rounded operations on point
/// inputs). An enclosure wider than that is a range, not a point, and has
/// no point value: its center is never used as one (final design §14).
pub fn rounding_point(value: Interval) -> Option<f64> {
    let magnitude = value.lower.abs().max(value.upper.abs());
    (value.upper - value.lower <= 16.0 * f64::EPSILON * magnitude).then(|| value.lower + (value.upper - value.lower) / 2.0)
}

/// The score of a value vector whose every component is a point
/// (`rounding_point`): profit less the priced path risk and resources.
pub(crate) fn point_score(constraints: &OperatingConstraints, value: &ValueVector) -> Option<f64> {
    let mut score = rounding_point(value.profit)? - constraints.running_risk * rounding_point(value.running_risk)?;
    for (&resource, &price) in value.resources.iter().zip(&constraints.resources) {
        score -= price * rounding_point(resource)?;
    }
    rounding_point(value.maker_notional)?;
    score.is_finite().then_some(score)
}

pub(super) fn validate_solver_settings(
    maximum_work: usize, poisson_tail: f64, tolerance: &ValueVector,
) -> Result<()> {
    tolerance.validate()?;
    if maximum_work == 0
        || !(0.0 < poisson_tail && poisson_tail < 1.0)
        || [tolerance.maker_notional, tolerance.profit, tolerance.running_risk].iter()
            .chain(&tolerance.resources).any(|bound| bound.lower != 0.0 || bound.upper <= 0.0)
    {
        return Err("invalid inventory solver budget or numerical tolerance".into());
    }
    Ok(())
}

/// One reference state (#407 K5): an inventory with no working order and
/// no pending command.
#[derive(Debug, Clone, PartialEq)]
pub struct InventoryState {
    pub(crate) lots: i64,
    /// Expected scored reward and expected seconds of waiting one review
    /// here (`kernel::InventoryReview::wait_law`).
    pub(crate) wait: (f64, f64),
    pub(crate) disposal: ValueVector,
    /// The quote the published reference policy posts from here; None: Wait.
    pub(crate) reference_action: Option<ReferenceQuote>,
}

/// The geometry of a published reference quote: what a later solve can value
/// again under new laws (it is a physical action, not a value).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteGeometry {
    pub side: i8,
    pub price_ticks: i64,
    pub lots: i64,
}

/// A reference quote: a new Post from a no-order inventory.
/// Prices are expressed in venue ticks and quantity in exchange lots.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceQuote {
    /// Inventory coordinate the quote is posted from.
    pub inventory_lots: i64,
    pub side: i8,
    pub price_ticks: i64,
    pub lots: i64,
    /// Total advantage of the quote's cycle over waiting under the final
    /// published inventory values (money, over the cycle; never per second).
    pub advantage: f64,
    /// The quote's regenerative cycle at this inventory (#407 K5).
    pub(crate) cycle: Option<Arc<super::kernel::ReferenceCycle>>,
}

/// A settlement window with a frozen reference jump at its latest endpoint.
/// cash_by_state contains signed money amounts in the policy's state order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryFunding {
    pub earliest_ns: u64,
    pub earliest_remaining_seconds: f64,
    pub settlement_ns: u64,
    pub remaining_seconds: f64,
    pub cash_by_state: Vec<Interval>,
    /// The settlement's cash per long lot under the point law: the point
    /// rate times the committed Official Mark (`reward::funding_cash_point`).
    /// None when the rate evidence is an interval: the reference is then
    /// Unknown, never the enclosure's center.
    #[serde(deserialize_with = "Option::deserialize")]
    pub point_cash_per_long_lot: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalWealthMoments {
    pub mean: Interval,
    pub second: Interval,
    pub support: Interval,
}

impl TerminalWealthMoments {
    pub(super) fn from_bounds(mean: Interval, second: Interval, support: Interval) -> Result<Self> {
        let mean = mean.clamp(support.lower, support.upper)?;
        let squared_support = support.square()?;
        // Jensen supplies the lower bound. On [a,b], x^2 is bounded
        // above by the secant (a+b)x-ab.
        let a = Interval::point(support.lower);
        let b = Interval::point(support.upper);
        let secant = a.add(b)?.mul(mean)?.sub(a.mul(b)?)?;
        let lower = squared_support.lower.max(mean.square()?.lower);
        let upper = squared_support.upper.min(secant.upper);
        let second = second.clamp(lower, upper)
            .map_err(|_| "terminal wealth second moment contradicts its mean or support")?;
        Ok(Self { mean, second, support })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryTerminal {
    pub lots: i64,
    pub disposal: ValueVector,
    /// The point law's value of the same disposal (`terminal.rs`): present
    /// only when the exit law gives every branch a point probability and a
    /// point value at the cut's Official Mark. The reference reads this;
    /// without it the disposal is Unknown, never the enclosure's center.
    #[serde(deserialize_with = "Option::deserialize")]
    pub point: Option<ValueVector>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub wealth: Option<TerminalWealthMoments>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryBoundary {
    pub terminal: Vec<InventoryTerminal>,
    pub poisson_tail_tolerance: f64,
    pub maximum_solver_work: usize,
    /// Upper bound on place, amend, cancel and reduce requests through T,
    /// derived from fixed-window request caps and the time-accounting envelope.
    pub maximum_command_attempts: u128,
    /// Absolute permitted time-envelope excess, in each reward's economic units.
    pub time_value_tolerance: ValueVector,
    /// Complete certified Funding schedule for this operating horizon.
    pub funding: Vec<InventoryFunding>,
}

pub struct InventoryPolicy {
    states: Vec<InventoryState>,
    maximum_solver_work: usize,
    /// Absolute value tolerance of the finite-horizon recursion.
    time_value_tolerance: ValueVector,
    funding: Vec<InventoryFunding>,
    /// The point terminal disposal of each state (`InventoryTerminal::point`).
    terminal_points: Vec<Option<ValueVector>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryValues {
    horizon: f64,
    lots: Vec<i64>,
    nodes: Vec<f64>,
    /// Values exactly at nodes, after any settlement at the current cut.
    points: Vec<Vec<ValueVector>>,
    /// Enclosures on the open intervals between adjacent nodes: the
    /// numerical error of the recursion (chord, affine extension, carried
    /// from earlier segments).
    bands: Vec<Vec<ValueVector>>,
    /// Per node and state, the signed part of the value that is not its
    /// affine limit, V − (g v + b + δ_∞): the only part the exponential
    /// sojourn law shapes (zero at the terminal node, which is exact). A
    /// comparison of two actions reads its spread over the states and
    /// times both read (`PointValueStrip::sojourn_spread`).
    transient: Vec<Vec<f64>>,
}

impl InventoryBoundary {

    pub(crate) fn same_cash_boundary(&self, other: &Self) -> bool {
        self.terminal == other.terminal && self.funding == other.funding
    }

    /// Bind a generated reference policy to the terminal and settlement
    /// evidence for the live lattice. Jump rates and flow come from the
    /// generated states, even when the authorized boundary domain is wider.
    pub(crate) fn on_lattice(
        &self,
        lattice: &std::ops::RangeInclusive<i64>,
        states: Vec<InventoryState>,
        work: &mut dyn SolverWork,
    ) -> Result<InventoryPolicy> {
        self.validate()?;
        work.charge(states.len())?;
        if states.is_empty() || !states.iter().map(|state| state.lots).eq(lattice.clone()) {
            return Err("Unknown: generated states do not cover the live inventory lattice".into());
        }
        let indices = states.iter().map(|state| {
            let index = self.terminal.binary_search_by_key(&state.lots, |boundary| boundary.lots)
                .map_err(|_| "Unknown: authorized terminal disposal does not cover the live inventory lattice")?;
            if self.terminal[index].disposal != state.disposal {
                return Err("generated inventory state changes authorized terminal disposal".into());
            }
            Ok(index)
        }).collect::<Result<Vec<_>>>()?;
        work.charge(indices.len().saturating_mul(self.funding.len()))?;
        let funding = self.funding.iter().map(|settlement| {
            let cash_by_state = indices.iter().map(|&index| {
                settlement.cash_by_state.get(index).copied()
                    .ok_or_else(|| "Unknown: authorized Funding does not cover the live inventory lattice".into())
            }).collect::<Result<Vec<_>>>()?;
            Ok(InventoryFunding {
                earliest_ns: settlement.earliest_ns,
                earliest_remaining_seconds: settlement.earliest_remaining_seconds,
                settlement_ns: settlement.settlement_ns,
                remaining_seconds: settlement.remaining_seconds,
                cash_by_state,
                point_cash_per_long_lot: settlement.point_cash_per_long_lot,
            })
        }).collect::<Result<Vec<_>>>()?;
        let policy = InventoryPolicy {
            states,
            maximum_solver_work: self.maximum_solver_work,
            time_value_tolerance: self.time_value_tolerance.clone(),
            funding,
            terminal_points: indices.iter().map(|&index| self.terminal[index].point.clone()).collect(),
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(super) fn validate(&self) -> Result<()> {
        validate_solver_settings(
            self.maximum_solver_work, self.poisson_tail_tolerance,
            &self.time_value_tolerance,
        )?;
        if self.terminal.is_empty()
            || self.terminal.windows(2).any(|pair| pair[0].lots >= pair[1].lots)
        {
            return Err("invalid inventory boundary evidence".into());
        }
        for state in &self.terminal {
            state.disposal.validate()?;
            if let Some(wealth) = &state.wealth {
                if wealth.mean != state.disposal.profit
                    || *wealth != TerminalWealthMoments::from_bounds(wealth.mean, wealth.second, wealth.support)?
                {
                    return Err("invalid terminal wealth moments".into());
                }
            }
        }
        let mut previous: Option<&InventoryFunding> = None;
        for funding in &self.funding {
            if !funding.remaining_seconds.is_finite() || funding.remaining_seconds < 0.0
                || !funding.earliest_remaining_seconds.is_finite()
                || funding.earliest_remaining_seconds < funding.remaining_seconds
                || funding.earliest_ns > funding.settlement_ns
                || previous.is_some_and(|later| funding.settlement_ns >= later.earliest_ns
                    || funding.remaining_seconds <= later.earliest_remaining_seconds)
                || funding.cash_by_state.len() != self.terminal.len()
            {
                return Err("invalid inventory Funding schedule".into());
            }
            for cash in &funding.cash_by_state { cash.validate()?; }
            previous = Some(funding);
        }
        Ok(())
    }
}

impl InventoryPolicy {
    fn validate(&self) -> Result<()> {
        if self.states.is_empty() || self.states.windows(2).any(|pair| pair[0].lots >= pair[1].lots)
            || self.states.iter().any(|state| !(state.wait.0.is_finite() && state.wait.1.is_finite() && state.wait.1 > 0.0))
        {
            return Err("invalid reference inventory states".into());
        }
        Ok(())
    }

    /// The published reference quote of each inventory, in lattice order.
    pub fn reference_quotes(&self) -> impl Iterator<Item = Option<&ReferenceQuote>> + '_ {
        self.states.iter().map(|state| state.reference_action.as_ref())
    }

    /// The geometry of the published policy, in lattice order (None: Wait).
    pub fn geometry(&self) -> Vec<Option<QuoteGeometry>> {
        self.reference_quotes().map(|quote| quote.map(|quote| QuoteGeometry {
            side: quote.side, price_ticks: quote.price_ticks, lots: quote.lots,
        })).collect()
    }
}

impl InventoryValues {
    pub fn lots(&self) -> &[i64] {
        &self.lots
    }

    pub(super) fn validate(&self, boundary: &InventoryBoundary, horizon: f64) -> Result<()> {
        if self.horizon != horizon || self.nodes.first() != Some(&0.0) || self.nodes.last() != Some(&horizon)
            || self.nodes.iter().any(|time| !time.is_finite())
            || self.nodes.windows(2).any(|pair| pair[0] >= pair[1])
            || self.points.len() != self.nodes.len() || self.bands.len() + 1 != self.nodes.len()
            || self.transient.len() != self.nodes.len()
            || self.transient.iter().any(|node| node.len() != self.lots.len() || node.iter().any(|value| !value.is_finite()))
            || self.lots.is_empty()
            || self.lots.windows(2).any(|pair| pair[0] >= pair[1])
            || boundary.funding.iter().any(|cash| self.nodes.binary_search_by(|time| time.total_cmp(&cash.remaining_seconds)).is_err())
        { return Err("invalid published inventory values".into()); }
        for band in self.points.iter().chain(&self.bands) {
            if band.len() != self.lots.len() { return Err("invalid inventory band width".into()); }
            for value in band { value.validate()?; }
        }
        for (&lots, point) in self.lots.iter().zip(&self.points[0]) {
            let index = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                .map_err(|_| "published inventory exceeds authorized terminal disposal domain")?;
            // The node at t = 0 is the point law's terminal disposal.
            if Some(point) != boundary.terminal[index].point.as_ref() {
                return Err("published inventory changes the point terminal disposal".into());
            }
        }
        Ok(())
    }

    fn covered_indices(&self, inventory: (i64, i64)) -> Result<(usize, usize)> {
        let start = self.lots.binary_search(&inventory.0).map_err(|_| "Unknown: inventory outside reference lattice")?;
        let end = self.lots.binary_search(&inventory.1).map_err(|_| "Unknown: inventory outside reference lattice")?;
        if end < start || i128::from(inventory.1) - i128::from(inventory.0) != (end - start) as i128 {
            return Err("Unknown: successor inventory interval has uncovered lattice points".into());
        }
        Ok((start, end))
    }

    pub fn require_lattice_coverage(&self, lattice: &std::ops::RangeInclusive<i64>) -> Result<()> {
        self.covered_indices((*lattice.start(), *lattice.end())).map(|_| ())
    }

    /// V(target) − V(origin) at one clock, as the enclosure of that
    /// difference over the published points and bands that cover the clock
    /// (a diagnostic read; the live decision reads `point_strip`).
    pub fn same_time_difference(&self, origin: i64, target: i64, remaining_seconds: f64) -> Result<ValueVector> {
        let (origin, _) = self.covered_indices((origin, origin))?;
        let (target, _) = self.covered_indices((target, target))?;
        if !(0.0 <= remaining_seconds && remaining_seconds <= self.horizon) {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        if origin == target {
            return Ok(ValueVector::zero());
        }
        let points = self.nodes.partition_point(|&time| time < remaining_seconds)
            ..self.nodes.partition_point(|&time| time <= remaining_seconds);
        let bands = self.nodes.partition_point(|&time| time <= remaining_seconds).saturating_sub(1)
            ..self.nodes.partition_point(|&time| time < remaining_seconds).min(self.bands.len());
        let mut delta: Option<ValueVector> = None;
        for slice in self.points[points].iter().chain(&self.bands[bands]) {
            let difference = slice[target].sub(&slice[origin])?;
            delta = Some(match delta {
                Some(prior) => prior.hull(&difference)?,
                None => difference,
            });
        }
        delta.ok_or_else(|| "Unknown: same-time inventory jump lacks value coverage".into())
    }

}

impl InventoryValues {
    /// The point value scores of the inventories `lots` at the nodes that
    /// cover remaining times in [earliest, latest], computed once per
    /// decision (#407 K7), for `R_a + Σ P_a(q') V(q', t − τ_a)`. The
    /// finite-horizon publication adds a Funding node's cash before
    /// publishing that node, so the band above it already carries it.
    ///
    /// The strip also carries the error of reading V in this window (#407
    /// K6): for each inventory, the published bound on V's distance from the
    /// chord of each segment (the width of the band beyond its two points),
    /// plus the distance of the window's nodes from the one chord across the
    /// window. V is within that sum of an affine function of time over the
    /// window, so reading it at the mean of a random time in the window
    /// differs from its expectation over that time by at most twice the sum.
    pub(crate) fn point_strip(
        &self, lots: std::ops::RangeInclusive<i64>, earliest: f64, latest: f64,
        constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<PointValueStrip> {
        if !(earliest.is_finite() && latest.is_finite() && 0.0 <= earliest && earliest <= latest && latest <= self.horizon) {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        let (start, end) = self.covered_indices((*lots.start(), *lots.end()))?;
        let first = self.nodes.partition_point(|&time| time <= earliest).saturating_sub(1);
        let last = self.nodes.partition_point(|&time| time < latest).min(self.nodes.len() - 1);
        let width = end - start + 1;
        let count = (last - first + 1).saturating_mul(width);
        work.charge(count.saturating_mul(2))?;
        reserve_solver_items::<f64>(work, count)?;
        let mut scores = Vec::with_capacity(count);
        for node in first..=last {
            for state in start..=end {
                scores.push(constraints.score(&self.points[node][state])?.midpoint());
            }
        }
        let mut error = 0.0_f64;
        for state in start..=end {
            let score = |node: usize| scores[(node - first) * width + (state - start)];
            let segments = (first..last).map(|node| {
                let ends = self.points[node][state].profit.upper.max(self.points[node + 1][state].profit.upper);
                (self.bands[node][state].profit.upper - ends).max(0.0)
            }).fold(0.0, f64::max);
            let chord = (first + 1..last).map(|node| {
                let share = (self.nodes[node] - self.nodes[first]) / (self.nodes[last] - self.nodes[first]);
                (score(node) - score(first) - share * (score(last) - score(first))).abs()
            }).fold(0.0, f64::max);
            error = error.max(2.0 * (segments + chord));
        }
        // The sojourn-shaped part of each state over the window's nodes.
        let sojourn: Vec<(f64, f64)> = (start..=end).map(|state| self.transient[first..=last].iter()
            .map(|node| node[state]).fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), part| (low.min(part), high.max(part))))
            .collect();
        if !error.is_finite() || sojourn.iter().any(|(low, high)| !(low.is_finite() && high.is_finite())) {
            return Err("Unknown: inventory value error is not finite".into());
        }
        Ok(PointValueStrip {
            first_lots: *lots.start(), width, nodes: self.nodes[first..=last].to_vec(), scores, error, sojourn,
        })
    }
}

/// Point value scores of a window of inventories at the nodes that cover a
/// window of remaining times (`InventoryValues::point_strip`), read
/// linearly between adjacent nodes, with the error of such a read.
pub(crate) struct PointValueStrip {
    first_lots: i64,
    width: usize,
    nodes: Vec<f64>,
    scores: Vec<f64>,
    error: f64,
    /// Per state of the strip, the least and largest sojourn-shaped part of
    /// V over its nodes (`InventoryValues::transient`).
    sojourn: Vec<(f64, f64)>,
}

impl PointValueStrip {
    /// Bound on |E V(q, t − τ) − `value`(q, t − E τ)| for any inventory of
    /// the strip and any random time τ inside its window.
    pub(crate) fn error(&self) -> f64 {
        self.error
    }

    /// The spread (largest less smallest) of the published sojourn-shaped
    /// part of V over the inventories `lots` (clipped to the strip) and the
    /// strip's nodes (`InventoryValues::transient`): the inventories two
    /// compared actions read. Declared approximation (#407 K6):
    /// the exponential sojourn law misstates that part by a common share θ,
    /// |θ| ≤ 1, over one window (the timing of the same transitions is
    /// misstated for every state read alike). Two actions read V with
    /// weights that each sum to one, so the difference of their values is
    /// off by θ times the difference of two averages of that part: at most
    /// the spread, half of it per action for each of its weighted reads.
    /// The joint duration kernel of K3 replaces this with the exact law.
    pub(crate) fn sojourn_spread(&self, lots: std::ops::RangeInclusive<i64>) -> f64 {
        let first = usize::try_from(lots.start().saturating_sub(self.first_lots).max(0)).unwrap_or(usize::MAX);
        let last = usize::try_from(lots.end().saturating_sub(self.first_lots)).map_or(0, |last| last.min(self.width - 1));
        let (low, high) = self.sojourn.get(first..=last).unwrap_or(&[]).iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &(least, largest)| (low.min(least), high.max(largest)));
        if low <= high { high - low } else { 0.0 }
    }

    pub(crate) fn value(&self, lots: i64, remaining: f64) -> Result<f64> {
        let state = usize::try_from(i128::from(lots) - i128::from(self.first_lots)).ok()
            .filter(|&state| state < self.width)
            .ok_or("Unknown: inventory outside the decision's value window")?;
        let (&low, &high) = (self.nodes.first().ok_or("empty value strip")?, self.nodes.last().ok_or("empty value strip")?);
        if !(low <= remaining && remaining <= high) {
            return Err("Unknown: remaining time outside the decision's value window".into());
        }
        let score = |node: usize| self.scores[node * self.width + state];
        let node = self.nodes.partition_point(|&time| time <= remaining);
        if self.nodes[node - 1] == remaining {
            return Ok(score(node - 1));
        }
        let (left_time, right_time) = (self.nodes[node - 1], self.nodes[node]);
        let left = score(node - 1);
        Ok(left + (remaining - left_time) / (right_time - left_time) * (score(node) - left))
    }
}

/// The law of future economic command opportunities under the published
/// reference policy (#407 K4/K7, the request-quota continuation of final
/// design §4 and §17 C4): what the live decision's quota value W(n, τ),
/// ∂W/∂τ = λ E[(A − (W(n, τ) − W(n − 1, τ)))⁺], needs as λ and A.
///
/// A closed class of the published policy that sends requests has a
/// long-run request rate and a law of the advantage those requests buy.
/// With π the stationary share of the class's actions that start at each
/// state (`smdp::stationary`), and for a quoting state its cycle's expected
/// requests ρ_i, seconds τ_i and total advantage over waiting through the
/// same time A_i = R_i + P_i b − b_i − h_i τ_i (h_i the Wait reward per
/// second there):
///   rate = Σ π_i ρ_i / Σ π_i τ_i   (Wait states count their seconds),
///   request i's share = π_i ρ_i / Σ π ρ,  its advantage per request A_i / ρ_i.
/// A class without quotes sends nothing and is not listed. From a state
/// outside every listed class the law is the mixture by `reach`, the
/// probability of being absorbed into each listed class (the requests of
/// the transient cycles on the way are not counted).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpportunityLaw {
    /// Inventory of the first state; states are consecutive lots.
    pub first_lots: i64,
    pub classes: Vec<OpportunityClass>,
    /// Per state, the probability of absorption into each listed class.
    pub reach: Vec<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpportunityClass {
    /// Requests per second in the class, long run.
    pub requests_per_second: f64,
    /// (share of the class's requests, advantage per request in money) of
    /// each quoting state; shares sum to one.
    pub advantages: Vec<(f64, f64)>,
}

impl OpportunityLaw {
    /// λ and the law of A from `inventory_lots`: the request rate and the
    /// (probability, advantage per request) atoms of a future request.
    /// None outside the lattice. λ = 0 with no atoms where the published
    /// policy sends no request.
    pub fn from_inventory(&self, inventory_lots: i64) -> Option<(f64, Vec<(f64, f64)>)> {
        let state = usize::try_from(i128::from(inventory_lots) - i128::from(self.first_lots)).ok()?;
        let reach = self.reach.get(state)?;
        let rate: f64 = reach.iter().zip(&self.classes).map(|(reach, class)| reach * class.requests_per_second).sum();
        let mut atoms = Vec::new();
        if rate > 0.0 {
            for (reach, class) in reach.iter().zip(&self.classes) {
                let weight = reach * class.requests_per_second / rate;
                atoms.extend(class.advantages.iter().map(|&(share, advantage)| (weight * share, advantage)));
            }
        }
        Some((rate, atoms))
    }

    pub fn validate(&self, states: usize) -> Result<()> {
        if self.reach.len() != states
            || self.reach.iter().any(|reach| reach.len() != self.classes.len()
                || reach.iter().any(|share| !(0.0..=1.0 + f64::EPSILON * states as f64).contains(share)))
            || self.classes.iter().any(|class| !(class.requests_per_second.is_finite() && class.requests_per_second > 0.0)
                || class.advantages.iter().any(|(share, advantage)| !(*share >= 0.0 && advantage.is_finite())))
        {
            return Err("invalid opportunity law".into());
        }
        Ok(())
    }
}

/// How the reference solve ended (#407 K5/K6, final design §9 and §10):
/// a stage stopped by the solve's time or resource budget publishes what it
/// had evaluated, and says so here. The values carry their own unresolved
/// part in their bands (`InventoryValues`); this says where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceSolveReport {
    /// Whether every legal quote of the surface was scanned.
    pub scan_complete: bool,
    /// Rounds of policy improvement whose policy was evaluated.
    pub improvement_rounds: usize,
    /// Why improvement stopped ("no state improves" at a fixed point).
    pub improvement_stopped: String,
    /// The first reason a chosen quote was not materialized, if any.
    #[serde(deserialize_with = "Option::deserialize")]
    pub materialization_stopped: Option<String>,
    /// Set when a calendar evaluation reached its deadline before the
    /// affine regime: its remaining nodes were extended by the affine
    /// limit and the unresolved part published as their error.
    #[serde(deserialize_with = "Option::deserialize")]
    pub values_stopped: Option<String>,
    /// Why the review has no queue service law, when it has none: no
    /// reference cycle is valued and every state waits.
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_law_unavailable: Option<String>,
    /// The stages that ended at their time or at the solver's resources
    /// rather than at their own end (`SolvePlan`): the queue continuation
    /// (deeper positions incomplete), the scan, the improvement, the
    /// materialization, the calendar values.
    pub budget_stops: Vec<String>,
}

impl ReferenceSolveReport {
    pub fn validate(&self) -> Result<()> {
        if self.improvement_stopped.is_empty() || self.budget_stops.iter().any(String::is_empty) {
            return Err("invalid reference solve report".into());
        }
        Ok(())
    }

    /// Whether any stage ended at its time or the solver's resources.
    pub fn stopped_by_budget(&self) -> bool {
        !self.budget_stops.is_empty()
    }
}

/// The time plan of one reference solve (#407 K5/K6, final design §9):
/// its sequential stages in order, each with the work it is estimated to
/// take, and the solve's deadline. A stage that begins gets the time left
/// to the deadline in proportion to its estimate among those of itself and
/// every later stage, so a stage that ends early leaves its time to the
/// later ones and none takes the time of a later stage. A stage that is
/// passed over (no reverted policy to value) gives its time to the rest.
#[derive(Debug, Clone)]
pub struct SolvePlan {
    deadline: Option<std::time::Instant>,
    stages: Vec<(&'static str, f64)>,
    next: usize,
}

impl SolvePlan {
    pub fn new(deadline: Option<std::time::Instant>, stages: Vec<(&'static str, f64)>) -> Result<Self> {
        if stages.is_empty() || stages.iter().any(|(_, work)| !(work.is_finite() && *work >= 0.0))
            || stages.iter().enumerate().any(|(at, (name, _))| stages[..at].iter().any(|(other, _)| other == name))
        {
            return Err("invalid reference solve plan".into());
        }
        Ok(Self { deadline, stages, next: 0 })
    }

    /// Begin `stage`, a stage at or after the next one: the time it ends.
    pub fn begin(&mut self, stage: &str) -> Result<Option<std::time::Instant>> {
        let at = self.stages[self.next..].iter().position(|(name, _)| *name == stage)
            .map(|offset| self.next + offset).ok_or("reference solve stage out of its plan's order")?;
        self.next = at + 1;
        let total: f64 = self.stages[at..].iter().map(|(_, work)| work).sum();
        let share = if total > 0.0 { self.stages[at].1 / total } else { 1.0 / (self.stages.len() - at) as f64 };
        let now = std::time::Instant::now();
        Ok(self.deadline.map(|deadline| now + deadline.saturating_duration_since(now).mul_f64(share)))
    }

    /// The stages and their estimated work, for the solve's log.
    pub fn stages(&self) -> &[(&'static str, f64)] {
        &self.stages
    }
}

/// One published time on the finite calendar while its value is summed
/// over the Poisson number of uniformized steps before it.
struct CalendarNode {
    time: f64,
    mean: f64,
    first: u64,
    last: u64,
    weight: f64,
    total: f64,
    sum: Vec<f64>,
    /// Bound on V's distance from the chord of the segment that ends at
    /// this node, set when the recursion passes the node's mean step.
    error: Option<f64>,
}

impl InventoryPolicy {
    /// Values of the fixed published policy on the finite calendar (#407 K6,
    /// final design §10): from the authorized terminal disposal at t = 0,
    /// each Funding settlement paid at its own time on the inventory held
    /// then, under the published laws.
    ///
    /// Sojourn law (declared approximation). A published law is one cycle
    /// from a no-order inventory back to one: (R_i, τ_i, P_i·). Waiting does
    /// not move the inventory and its reward accrues with time, so the law
    /// of its duration does not enter. A quote's cycle moves the inventory
    /// when its order stops resting; that time is a first passage over many
    /// public events and is taken as exponential with the cycle's own mean,
    /// its reward accruing at R_i/τ_i. With that sojourn law the calendar
    /// value is the chain with rates P_ij/τ_i exactly: V(v) = Σ_n Pois(n; Λv) x_n,
    /// x_{n+1} = x_n + [l + L x_n]/Λ, by uniformization at the fastest rate
    /// Λ, restarted at each settlement. No step of 1/Λ is taken as a time.
    ///
    /// Far from a boundary. With (g, b) the gain and bias of the same laws
    /// (`smdp::evaluate`), δ_n = x_n − (n/Λ) g − b obeys δ_{n+1} = P̃ δ_n with
    /// P̃ stochastic: on a closed class its range can only shrink, and on
    /// the transient states its distance to the absorption mean of the
    /// class values can only shrink. Once (range/2 on every class) + (that
    /// distance) ≤ the published time-value tolerance (or binary64 precision
    /// of the values, when that is larger), every later value is
    /// (n/Λ) g + b + δ_∞ within that bound, and the recursion stops there;
    /// no ratio of increments is used. If its time (`deadline`) or the
    /// solve's resources end first, the recursion stops the same way at the
    /// step it reached: every later value is (n/Λ) g + b + δ_∞ within the
    /// same bound, now larger than the tolerance, and that bound is
    /// published as the error of every node it extends (final design §10:
    /// the unresolved value difference is published, not dropped); a node
    /// being summed keeps its exact head and takes its Poisson tail on the
    /// limit. The reason is returned. In the affine regime V is affine in
    /// time, and action differences inside a closed class do not depend on
    /// the sojourn law at all (the limit of a semi-Markov value differs
    /// from g v + b by a class constant).
    ///
    /// Sojourn error (published, not exact). The exponential sojourn is an
    /// equivalent chain, not the cycle's law. Its error can only sit in the
    /// part of V that is not the affine limit: within a closed class the
    /// differences V_i − V_j of the semi-Markov value and of the chain both
    /// tend to b_i − b_j. That part, V − (g v + b + δ_∞), is published
    /// signed per node and state (`InventoryValues::transient`), apart from
    /// the numerical error in the bands. The live decision compares actions,
    /// so it reads the spread of that part over the states and times it
    /// reads (`PointValueStrip::sojourn_spread`), not its size: a part common
    /// to them (the Funding cash and terminal pattern not yet relaxed, near
    /// a boundary) cancels. The joint kernel replaces this once K3 provides
    /// a cycle's truncated conditional expectations.
    ///
    /// Publishes nodes, points and bands: a point holds V(q, t) in `profit`
    /// (the disposal itself at t = 0); a band is the hull of its two points
    /// widened by the bound on V's distance from their chord inside the
    /// segment (the largest second difference of x there, and the extension
    /// error). Also returns V and ∂V/∂t at `now` seconds left, a node.
    #[allow(clippy::too_many_arguments)]
    fn finite_horizon_values(
        &self, horizon: f64, now: f64, window: f64, laws: &[&super::smdp::ReviewLaw], solution: &super::smdp::Solution,
        constraints: &OperatingConstraints, deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
    ) -> Result<(InventoryValues, Vec<f64>, Vec<f64>, Option<String>)> {
        let count = self.states.len();
        if !horizon.is_finite() || horizon <= 0.0 || !(now > 0.0 && now <= horizon) || laws.len() != count
            || !(window.is_finite() && window > 0.0)
        {
            return Err("invalid finite-horizon publication".into());
        }
        if self.funding.iter().any(|cash| cash.cash_by_state.len() != count) {
            return Err("Funding cash does not cover the inventory lattice".into());
        }
        let mut flows = Vec::with_capacity(count);
        let mut jumps: Vec<Vec<(usize, f64)>> = Vec::with_capacity(count);
        for (at, law) in laws.iter().enumerate() {
            law.validate(count)?;
            flows.push(law.reward / law.seconds);
            jumps.push(law.successors.iter().filter(|&&(target, probability)| target != at && probability > 0.0)
                .map(|&(target, probability)| (target, probability / law.seconds)).collect());
        }
        let fastest = jumps.iter().map(|row| row.iter().map(|(_, rate)| rate).sum::<f64>()).fold(0.0, f64::max);
        let entries = count.saturating_add(jumps.iter().map(Vec::len).sum::<usize>());
        let tolerance = self.time_value_tolerance.profit.upper;
        let tolerance = if tolerance.is_finite() && tolerance > 0.0 { tolerance } else { 0.0 };
        let mut stopped: Option<String> = None;
        // Settlement boundaries, then the published times: the boundaries,
        // the current clock and, below it, the live decision's window of
        // fill times in quarters down to the shortest published duration.
        let mut boundaries: Vec<f64> = self.funding.iter().map(|cash| cash.remaining_seconds)
            .chain([horizon]).filter(|&time| 0.0 < time && time <= horizon).collect();
        boundaries.sort_unstable_by(f64::total_cmp);
        boundaries.dedup();
        let shortest = laws.iter().map(|law| law.seconds).fold(f64::INFINITY, f64::min);
        let mut targets = boundaries.clone();
        targets.push(now);
        // The window slides down as the clock runs before the next
        // publication, so the ladder starts four windows below.
        let mut below = 4.0 * window;
        while below >= shortest {
            if now - below > 0.0 {
                targets.push(now - below);
            }
            below /= 4.0;
        }
        targets.sort_unstable_by(f64::total_cmp);
        targets.dedup();
        // Memory only: past its time the recursion still publishes, by the
        // affine limit from the step it stands at.
        work.reserve_memory(std::mem::size_of::<ValueVector>().saturating_mul(count.saturating_mul(2 * targets.len() + 2))
            .saturating_add(std::mem::size_of::<f64>().saturating_mul(count.saturating_mul(8 + targets.len()))))?;
        let disposal = self.states.iter().zip(&self.terminal_points).map(|(state, terminal)| terminal.clone()
            .ok_or_else(|| format!("Unknown: the terminal disposal of {} lots has no point law", state.lots)))
            .collect::<Result<Vec<ValueVector>>>()?;
        let mut value = disposal.iter()
            .map(|terminal| point_score(constraints, terminal).ok_or_else(|| -> String { "Unknown: the terminal disposal has no point law".into() }))
            .collect::<Result<Vec<_>>>()?;
        // Funding settled exactly at the end is paid on every path with time left.
        let lots: Vec<f64> = self.states.iter().map(|state| state.lots as f64).collect();
        let settle = |cash: &InventoryFunding| -> Result<f64> {
            cash.point_cash_per_long_lot.ok_or_else(|| "Unknown: a Funding settlement's cash has no point law".into())
        };
        for cash in self.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0) {
            let per_lot = settle(cash)?;
            for (value, lots) in value.iter_mut().zip(&lots) {
                *value += per_lot * lots;
            }
        }
        fn scored(values: &[f64]) -> Vec<ValueVector> {
            values.iter().map(|&value| {
                let mut vector = ValueVector::zero();
                vector.profit = Interval::point(value);
                vector
            }).collect()
        }
        let mut nodes = vec![0.0];
        let mut transient = vec![vec![0.0; count]];
        let mut points = vec![disposal];
        let mut bands: Vec<Vec<ValueVector>> = Vec::with_capacity(targets.len());
        // Publish `value` at `time`; `errors[i]` bounds, for state i, V's
        // distance from the chord of the two points inside the segment that
        // ends here, plus the sojourn approximation's part of V there.
        let mut publish = |time: f64, value: &[f64], errors: &[f64], sojourn: Vec<f64>| -> Result<()> {
            transient.push(sojourn);
            let left = points.last().ok_or("finite-horizon publication lost its last node")?;
            let right = scored(value);
            let band = left.iter().zip(&right).zip(errors).map(|((left, right), &error)| {
                let mut vector = left.hull(right)?;
                vector.profit = Interval::new(vector.profit.lower - error, vector.profit.upper + error)?;
                Ok(vector)
            }).collect::<Result<Vec<_>>>()?;
            bands.push(band);
            points.push(right);
            nodes.push(time);
            Ok(())
        };
        // δ_∞ of the recursion at step n and the bound on every later
        // deviation's distance from it: (range/2 on every closed class) +
        // (the transient states' distance from the absorption mean).
        let asymptote = |value: &[f64], n: u64| -> Result<(Vec<f64>, f64)> {
            let elapsed = n as f64 / fastest;
            let deviation: Vec<f64> = (0..count)
                .map(|at| value[at] - elapsed * solution.gain[at] - solution.bias[at]).collect();
            let classes = solution.anchors.len();
            let (mut low, mut high) = (vec![f64::INFINITY; classes], vec![f64::NEG_INFINITY; classes]);
            for (at, class) in solution.class.iter().enumerate() {
                if let Some(class) = *class {
                    low[class] = low[class].min(deviation[at]);
                    high[class] = high[class].max(deviation[at]);
                }
            }
            let middle: Vec<f64> = low.iter().zip(&high).map(|(low, high)| (low + high) / 2.0).collect();
            let limit = super::smdp::harmonic(laws, solution, &middle)?;
            let range = low.iter().zip(&high).map(|(low, high)| (high - low) / 2.0).fold(0.0, f64::max);
            let distance = (0..count).filter(|&at| solution.class[at].is_none())
                .map(|at| (deviation[at] - limit[at]).abs()).fold(0.0, f64::max);
            Ok((limit, range + distance))
        };
        let (mut steps, mut unresolved, mut sojourn, mut extended) = (0u64, 0.0_f64, 0.0_f64, 0usize);
        // The error of the value a segment starts from: an end value taken
        // on the affine limit is within that limit's bound of the recursion,
        // and δ_{n+1} = P̃ δ_n does not expand it, so every later value
        // carries it, segment after segment.
        let mut carried = 0.0_f64;
        let mut next = vec![0.0; count];
        let mut start = 0.0;
        for &end in &boundaries {
            let inside: Vec<f64> = targets.iter().copied().filter(|&time| start < time && time <= end).collect();
            let mut pending: Vec<CalendarNode> = inside.iter().map(|&time| {
                let mean = fastest * (time - start);
                let spread = 9.0 * mean.sqrt();
                CalendarNode {
                    time, mean, first: (mean - spread - 9.0).max(0.0).floor() as u64,
                    last: (mean + spread + 30.0).ceil() as u64, weight: 1.0, total: 0.0, sum: Vec::new(), error: None,
                }
            }).collect();
            pending.reverse();
            let mut active: Vec<CalendarNode> = Vec::new();
            // (time, values, chord error) of this segment's nodes, published
            // once the segment's affine limit is known.
            // (time, values, chord error, error of the values themselves).
            let mut records: Vec<(f64, Vec<f64>, f64, f64)> = Vec::with_capacity(inside.len());
            let mut limit: Option<(Vec<f64>, f64)> = None;
            // The largest second difference of x since the last node's mean step.
            let (mut n, mut curvature, mut last_node_step) = (0u64, 0.0_f64, 0.0_f64);
            let mut increment: Option<Vec<f64>> = None;
            if fastest == 0.0 {
                // No inventory moves: the value is the segment's start plus
                // the flow, exactly, at every published time.
                for node in pending.drain(..).rev() {
                    records.push((node.time, (0..count).map(|at| value[at] + flows[at] * (node.time - start)).collect(), 0.0, 0.0));
                }
            }
            while !pending.is_empty() || !active.is_empty() {
                while pending.last().is_some_and(|node| node.first <= n) {
                    let mut node = pending.pop().ok_or("calendar node lost")?;
                    node.sum = vec![0.0; count];
                    active.push(node);
                }
                for node in &mut active {
                    for (sum, &x) in node.sum.iter_mut().zip(&value) {
                        *sum += node.weight * x;
                    }
                    node.total += node.weight;
                    node.weight *= node.mean / (n + 1) as f64;
                    if node.error.is_none() && n as f64 >= node.mean {
                        let span = node.mean - last_node_step;
                        node.error = Some(curvature * span * span / 8.0);
                        (curvature, last_node_step) = (0.0, node.mean);
                    }
                }
                while active.first().is_some_and(|node| node.last <= n) {
                    let node = active.remove(0);
                    let error = node.error.ok_or("calendar node finished before its mean step")?;
                    unresolved = unresolved.max(error);
                    records.push((node.time, node.sum.iter().map(|sum| sum / node.total).collect(), error, 0.0));
                }
                if pending.is_empty() && active.is_empty() {
                    break;
                }
                // The recursion's time or the solve's resources ended before
                // the affine regime: extend every node not yet published from
                // this step, with the bound as its error.
                let out = if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                    Some("time budget".to_owned())
                } else {
                    match work.charge(entries) {
                        Ok(()) => None,
                        Err(reason) if solver_resource_exhausted(&reason) => Some(reason),
                        Err(reason) => return Err(reason),
                    }
                };
                if let Some(reason) = out {
                    let (limit_now, error) = asymptote(&value, n)?;
                    let span = (n as f64 - last_node_step).max(0.0);
                    let bend = curvature * span * span / 2.0;
                    // A node being summed: steps first..=n are in its sum;
                    // its weight is that of step n + 1. The tail from there
                    // to its last step is taken on the limit, each step's
                    // value within `error` of it.
                    for node in active.drain(..) {
                        let (mut weight, mut tail, mut tail_steps) = (node.weight, 0.0, 0.0);
                        for step in n + 1..=node.last {
                            tail += weight;
                            tail_steps += weight * step as f64;
                            weight *= node.mean / (step + 1) as f64;
                        }
                        let total = node.total + tail;
                        let values: Vec<f64> = (0..count).map(|at| (node.sum[at]
                            + tail * (solution.bias[at] + limit_now[at]) + tail_steps / fastest * solution.gain[at]) / total).collect();
                        let node_error = node.error.unwrap_or(bend) + error;
                        unresolved = unresolved.max(node_error);
                        extended += 1;
                        records.push((node.time, values, node_error, error));
                    }
                    for node in pending.drain(..).rev() {
                        let elapsed = node.time - start;
                        let node_error = error + bend;
                        unresolved = unresolved.max(node_error);
                        extended += 1;
                        records.push((node.time, (0..count)
                            .map(|at| elapsed * solution.gain[at] + solution.bias[at] + limit_now[at]).collect(), node_error, error));
                    }
                    stopped.get_or_insert_with(|| format!(
                        "{reason} at step {n} of the segment ending {end:.0}s: later nodes extended by the affine limit within {error:.3e}"));
                    limit = Some((limit_now, error));
                    break;
                }
                // With nothing being summed: has the recursion reached its
                // affine regime? Tested at doubling step counts.
                if active.is_empty() && n.is_power_of_two() {
                    let (limit_now, error) = asymptote(&value, n)?;
                    // Below binary64 precision of the values themselves the
                    // recursion cannot resolve more.
                    let scale = value.iter().fold(0.0_f64, |scale, value| scale.max(value.abs()));
                    if error <= tolerance.max(f64::EPSILON * scale) {
                        // Every later value is (n/Λ) g + b + δ_∞ within `error`.
                        for node in pending.drain(..).rev() {
                            let elapsed = node.time - start;
                            // The bend lies in the steps before n; past n the
                            // values are affine within `error`.
                            let span = (n as f64 - last_node_step).max(0.0);
                            let node_error = error + curvature * span * span / 2.0;
                            (curvature, last_node_step) = (0.0, n as f64);
                            unresolved = unresolved.max(node_error);
                            extended += 1;
                            records.push((node.time, (0..count)
                                .map(|at| elapsed * solution.gain[at] + solution.bias[at] + limit_now[at]).collect(), node_error, error));
                        }
                        limit = Some((limit_now, error));
                        break;
                    }
                }
                steps += 1;
                for at in 0..count {
                    let here = value[at];
                    let moved: f64 = jumps[at].iter().map(|&(target, rate)| rate * (value[target] - here)).sum();
                    next[at] = here + (flows[at] + moved) / fastest;
                }
                let current: Vec<f64> = next.iter().zip(&value).map(|(after, before)| after - before).collect();
                if let Some(previous) = &increment {
                    curvature = current.iter().zip(previous).map(|(a, b)| (a - b).abs()).fold(curvature, f64::max);
                }
                increment = Some(current);
                std::mem::swap(&mut value, &mut next);
                n += 1;
            }
            // The sojourn approximation (see above) shapes only the part of V
            // that is not yet its affine limit, V − (g v + b + δ_∞), published
            // signed at each node (`InventoryValues::transient`); the bands
            // carry the numerical error: the chord, the bound on δ_∞ itself
            // when the segment ended before settling, and what earlier
            // segments carried.
            let limit = match limit {
                Some(limit) => Some(limit),
                None if fastest > 0.0 => Some(asymptote(&value, n)?),
                None => None,
            };
            let limit_error = limit.as_ref().map_or(0.0, |(_, error)| *error);
            let transient_of = |time: f64, values: &[f64]| -> Vec<f64> {
                match &limit {
                    Some((limit, _)) => (0..count).map(|at| {
                        values[at] - (time - start) * solution.gain[at] - solution.bias[at] - limit[at]
                    }).collect(),
                    None => vec![0.0; count],
                }
            };
            let mut ended = false;
            let mut end_error = 0.0;
            for (time, mut values, chord, value_error) in records {
                let here = transient_of(time, &values);
                sojourn = here.iter().fold(sojourn, |largest, &part| largest.max(part.abs()));
                let error = chord + limit_error + carried;
                let errors = vec![error; count];
                unresolved = unresolved.max(error);
                if time == end {
                    end_error = value_error;
                    // The boundary itself is after any settlement there.
                    for cash in self.funding.iter().filter(|cash| cash.remaining_seconds == end) {
                        let per_lot = settle(cash)?;
                        for (value, lots) in values.iter_mut().zip(&lots) {
                            *value += per_lot * lots;
                        }
                    }
                    value.clone_from(&values);
                    ended = true;
                }
                publish(time, &values, &errors, here)?;
            }
            if !ended {
                return Err("finite-horizon segment lost its end".into());
            }
            carried += end_error;
            start = end;
        }
        eprintln!("inventory SMDP finite horizon: {} nodes ({extended} by the affine regime), uniformization rate {fastest:.4}/s, {steps} steps over {horizon:.0}s, chord/extension error {unresolved:.3e} (carried from earlier segments {carried:.3e}), largest part of a published value the sojourn law shapes {sojourn:.3e} (tolerance {tolerance:.3e})",
            nodes.len());
        let at = nodes.iter().position(|&time| time == now).filter(|&at| at > 0)
            .ok_or("finite-horizon publication lacks the current node")?;
        let profit = |node: usize, state: usize| points[node][state].profit.midpoint();
        let at_now: Vec<f64> = (0..count).map(|state| profit(at, state)).collect();
        let slope: Vec<f64> = (0..count)
            .map(|state| (profit(at, state) - profit(at - 1, state)) / (nodes[at] - nodes[at - 1])).collect();
        let values = InventoryValues {
            horizon, lots: self.states.iter().map(|state| state.lots).collect(), nodes, points, bands, transient,
        };
        Ok((values, at_now, slope, stopped))
    }

    /// Reference policy improvement and its published values (#407 K5/K6).
    ///
    /// Extension points (kept for the follow-up that evaluates a published
    /// policy under new laws): the starting policy is chosen in one place
    /// (`let mut policy: Vec<Option<usize>> = vec![None; count]`, Wait
    /// everywhere), the improvement rounds in one loop, and the stop reason
    /// is the one `stopped` value; the published geometry comes back through
    /// `InventoryPolicy::geometry` and is carried in `LocalReview::policy`.
    ///
    /// States are inventories with no working order and no pending command.
    /// The actions of a state are Wait (one review) and each scanned quote's
    /// regenerative cycle (`kernel::ReferenceCycle`): Post, then the
    /// published continuation policy until the order is gone, with every
    /// reward, second and successor inventory of the cycle in one law. No
    /// exit to zero inventory is offered and no return to an anchor is
    /// required: a policy with several closed classes is evaluated class by
    /// class (`smdp::evaluate`). Howard's improvement starts from Wait
    /// everywhere and compares totals (the successors' gain, then
    /// R + P b − g τ); it stops when no state improves beyond the
    /// evaluation's own residuals, or at the round or time budget, and the
    /// last evaluated policy is the one materialized, with the reason
    /// logged. The published values are the finite-calendar evaluation of
    /// the policy actually published (materialized quotes at their own
    /// state's cycle, Wait everywhere else), with the gain and bias of that
    /// same policy as its long-run reference.
    pub(crate) fn improve_reference_smdp(
        mut self,
        horizon: f64,
        remaining: Interval,
        constraints: &OperatingConstraints,
        plan: &mut SolvePlan,
        work: &mut dyn SolverWork,
        mut scan: impl FnMut(i64, Option<&ReferenceQuote>, usize, &mut dyn SolverWork) -> Result<(Vec<ReferenceQuote>, Option<usize>)>,
        mut legal: impl FnMut(i64, &ReferenceQuote, &mut dyn SolverWork) -> Result<bool>,
    ) -> Result<(Self, InventoryValues, OpportunityLaw, ReferenceSolveReport)> {
        use super::kernel::ReferenceCycle;
        use super::smdp::{ReviewLaw, Solution};
        remaining.validate()?;
        constraints.validate()?;
        if remaining.lower < 0.0 || remaining.upper <= 0.0 || remaining.upper > horizon {
            return Err("invalid inventory improvement domain".into());
        }
        work.constrain(self.maximum_solver_work);
        let started = std::time::Instant::now();
        let count = self.states.len();
        let first = self.states.first().ok_or("empty inventory lattice")?.lots;
        let index = move |lots: i64| -> Option<usize> {
            usize::try_from(i128::from(lots) - i128::from(first)).ok().filter(|&at| at < count)
        };
        // Quotes are scanned at zero inventory, which is also the preferred
        // anchor of the class that holds it.
        let anchor = index(0).ok_or("Unknown: zero inventory is outside the reference lattice")?;
        let waits: Vec<ReviewLaw> = self.states.iter().enumerate()
            .map(|(at, state)| ReviewLaw { reward: state.wait.0, seconds: state.wait.1, successors: vec![(at, 1.0)] }).collect();
        // Reward per second of holding each inventory with no order: its
        // price drift, path risk and margin, from its own Wait law.
        let holding: Vec<f64> = waits.iter().map(|wait| wait.reward / wait.seconds).collect();
        let request_weight = constraints.resources[super::reward::REQUESTS];
        let capital_weight = constraints.resources[super::reward::CAPITAL_SECONDS];
        // The law of a cycle from state `at`: the cycle's own reward, the
        // holding reward of each inventory it passes for the time it spends
        // there, and the inventory it ends at. None when a fill would leave
        // the lattice.
        let cycle_law = |cycle: &ReferenceCycle, at: usize| -> Option<ReviewLaw> {
            let mut reward = cycle.profit - request_weight * cycle.requests - capital_weight * cycle.capital_seconds;
            let mut successors = Vec::with_capacity(cycle.reach.len() + 1);
            let (mut above, mut rested) = (1.0, 0.0);
            for filled in 0..=cycle.reach.len() {
                let target = usize::try_from(at as i64 + i64::from(cycle.side) * filled as i64).ok().filter(|&target| target < count)?;
                let next = cycle.reach.get(filled).copied().unwrap_or(0.0);
                if above - next > 0.0 {
                    successors.push((target, above - next));
                }
                above = next;
                if let Some(&rest) = cycle.rest.get(filled) {
                    reward += holding[target] * (rest - rested);
                    rested = rest;
                }
            }
            let law = ReviewLaw { reward, seconds: cycle.seconds, successors };
            law.validate(count).ok().map(|()| law)
        };
        let incumbents_ms = started.elapsed().as_millis();
        // A quote's cycle (fills, duration, order rewards) does not depend
        // on the inventory it is posted from; the holding reward, the lattice
        // and each added lot's margin do. Scan the quotes once, at zero
        // inventory, within the scan stage; `cycle_law` places them at
        // every state, and a chosen quote is valued again at its own state.
        // The scan stops at the end of its stage or when the solve's
        // resources stop it, with the quotes it has.
        let scan_end = plan.begin("quote scan")?;
        let mut quotes: Vec<(Arc<ReferenceCycle>, ReferenceQuote)> = Vec::new();
        let (mut refused, mut first_refusal, mut scan_complete) = (0usize, None::<String>, true);
        let mut offset = Some(0);
        while let Some(start) = offset {
            if scan_end.is_some_and(|end| std::time::Instant::now() >= end) {
                scan_complete = false;
                break;
            }
            let (choices, next) = match scan(self.states[anchor].lots, None, start, work) {
                Ok(scanned) => scanned,
                Err(reason) if solver_resource_exhausted(&reason) => {
                    scan_complete = false;
                    first_refusal.get_or_insert(reason);
                    break;
                }
                Err(reason) => return Err(reason),
            };
            if next.is_some_and(|next| next <= start) {
                return Err("inventory surface scan did not advance".into());
            }
            offset = next;
            for choice in choices {
                if choice.inventory_lots != self.states[anchor].lots {
                    return Err("reference quote scanned at another inventory".into());
                }
                match choice.cycle.clone() {
                    Some(cycle) => quotes.push((cycle, choice)),
                    None => {
                        refused += 1;
                        first_refusal.get_or_insert_with(|| "Unknown: reference quote has no regenerative cycle".into());
                    }
                }
            }
        }
        let scan_ms = started.elapsed().as_millis();
        {
            let mut best: Vec<(f64, usize)> = quotes.iter().enumerate()
                .filter_map(|(k, (cycle, _))| cycle_law(cycle, anchor).map(|law| (law.reward, k))).collect();
            best.sort_by(|a, b| b.0.total_cmp(&a.0));
            eprintln!("inventory SMDP anchor: wait R {:.6} tau {:.3}s | best cycles {}", waits[anchor].reward, waits[anchor].seconds,
                best.iter().take(3).map(|&(reward, k)| {
                    let (cycle, quote) = &quotes[k];
                    let quote = (quote.side, quote.price_ticks, quote.lots);
                    format!("{quote:?} R {reward:.6} tau {:.3}s fill-p {:.4}", cycle.seconds, cycle.reach.first().copied().unwrap_or(0.0))
                }).collect::<Vec<_>>().join(" | "));
        }
        eprintln!("inventory SMDP timing: incumbents {incumbents_ms} ms, anchor scan {} ms, {} quote cycles, complete {scan_complete}",
            scan_ms - incumbents_ms, quotes.len());
        // Howard policy iteration from Wait everywhere (a legal policy that
        // every state can evaluate): `policy[at]` is None for Wait or the
        // scanned quote.
        let law_of = |at: usize, choice: Option<usize>| -> Result<ReviewLaw> {
            match choice {
                None => Ok(waits[at].clone()),
                Some(k) => cycle_law(&quotes[k].0, at).ok_or_else(|| "SMDP policy quote left the lattice".into()),
            }
        };
        let evaluate_policy = |policy: &[Option<usize>]| -> Result<Solution> {
            let chosen = policy.iter().enumerate().map(|(at, &choice)| law_of(at, choice)).collect::<Result<Vec<_>>>()?;
            super::smdp::evaluate(&chosen.iter().collect::<Vec<_>>(), anchor)
        };
        // Improvement stops at the end of its stage, checked at every state
        // of a round: a round that cannot finish is dropped and the last
        // evaluated policy is the one published (final design §9).
        let solve_end = plan.begin("policy improvement")?;
        let mut policy: Vec<Option<usize>> = vec![None; count];
        let mut solution = evaluate_policy(&policy)?;
        let (mut rounds, mut stopped) = (0usize, String::from("no state improves"));
        let mut budget_stops: Vec<String> = Vec::new();
        if !scan_complete {
            budget_stops.push("quote scan".into());
        }
        let mut improvement_by_budget = false;
        let mut legality: Vec<Option<bool>> = Vec::new();
        if let Err(reason) = reserve_solver_items::<Option<bool>>(work, count.saturating_mul(quotes.len())) {
            if !solver_resource_exhausted(&reason) {
                return Err(reason);
            }
            stopped = reason;
            improvement_by_budget = true;
        } else {
            legality = vec![None; count.saturating_mul(quotes.len())];
        }
        let out_of_time = || solve_end.is_some_and(|end| std::time::Instant::now() >= end);
        'improve: while legality.len() == count.saturating_mul(quotes.len()) && !quotes.is_empty() {
            if rounds >= count {
                stopped = "round budget".into();
                break;
            }
            if out_of_time() {
                stopped = "time budget".into();
                improvement_by_budget = true;
                break;
            }
            let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
            let gain_tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
            let tolerance = solution.residual + solution.forward_error;
            // (P_a g, R_a + P_a b − g_i τ_a) of an action at state `at`.
            let totals = |law: &ReviewLaw, at: usize| (law.expected_gain(&solution), law.score(at, &solution));
            let mut next = policy.clone();
            for at in 0..count {
                if out_of_time() {
                    stopped = format!("time budget, in round {}", rounds + 1);
                    improvement_by_budget = true;
                    break 'improve;
                }
                if let Err(reason) = work.charge(quotes.len() + 1) {
                    if !solver_resource_exhausted(&reason) {
                        return Err(reason);
                    }
                    stopped = reason;
                    improvement_by_budget = true;
                    break 'improve;
                }
                let incumbent = totals(&law_of(at, policy[at])?, at);
                let mut best = (policy[at], incumbent);
                // Only the quotes legal at this inventory are its actions
                // (final design §9: the legal domain, fills and command laws
                // are checked per target state), each judged once.
                let mut candidates = vec![(None, Some(waits[at].clone()))];
                for (k, (cycle, quote)) in quotes.iter().enumerate() {
                    let slot = at * quotes.len() + k;
                    if legality[slot].is_none() {
                        legality[slot] = Some(match legal(self.states[at].lots, quote, work) {
                            Ok(legal) => legal,
                            Err(reason) if solver_resource_exhausted(&reason) => {
                                stopped = reason;
                                improvement_by_budget = true;
                                break 'improve;
                            }
                            Err(reason) => return Err(reason),
                        });
                    }
                    if legality[slot] == Some(true) {
                        candidates.push((Some(k), cycle_law(cycle, at)));
                    }
                }
                for (choice, law) in candidates {
                    let Some(law) = law else { continue };
                    let candidate = totals(&law, at);
                    let better = candidate.0 > best.1.0 + gain_tolerance
                        || (candidate.0 >= best.1.0 - gain_tolerance && candidate.1 > best.1.1);
                    if better {
                        best = (choice, candidate);
                    }
                }
                let improves = best.1.0 > incumbent.0 + gain_tolerance
                    || (best.1.0 >= incumbent.0 - gain_tolerance && best.1.1 > incumbent.1 + tolerance);
                if best.0 != policy[at] && improves {
                    next[at] = best.0;
                }
            }
            if next == policy {
                break;
            }
            match evaluate_policy(&next) {
                Ok(evaluated) => {
                    policy = next;
                    solution = evaluated;
                    rounds += 1;
                }
                // The step has no evaluation: the last evaluated policy stays.
                Err(reason) => {
                    stopped = format!("an improvement step had no evaluation: {reason}");
                    break;
                }
            }
        }
        let chosen_quotes = policy.iter().flatten().count();
        eprintln!("inventory SMDP: {} quote cycles, refused {refused} {first_refusal:?}, {rounds} rounds (stopped: {stopped}), {} closed classes, gain at 0 {:.6}/s, residual {:.3e}, gain residual {:.3e}, quotes {chosen_quotes}, bias at 0 ±1 {:?}, {} ms",
            quotes.len(), solution.anchors.len(), solution.gain[anchor], solution.residual, solution.gain_residual,
            [anchor.checked_sub(1), Some(anchor), Some(anchor + 1).filter(|&at| at < count)].map(|at| at.map(|at| solution.bias[at])),
            started.elapsed().as_millis());
        // Materialize the chosen quotes on their own states, nearest zero
        // inventory first, within the materialization stage. A state that
        // is not reached, or whose quote has no cycle there, waits.
        let mut published_laws: Vec<Option<ReviewLaw>> = vec![None; count];
        let materialize_end = plan.begin("materialization")?;
        let mut materialization_by_budget = false;
        let mut order: Vec<usize> = (0..count).filter(|&at| policy[at].is_some()).collect();
        order.sort_by_key(|&at| self.states[at].lots.unsigned_abs());
        let (mut materialized, mut failed, mut first_failure) = (0usize, 0usize, None::<String>);
        let mut window = waits.iter().map(|wait| wait.seconds).fold(0.0, f64::max);
        for at in order {
            if materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                first_failure.get_or_insert_with(|| "materialization time budget".into());
                materialization_by_budget = true;
                break;
            }
            let Some(k) = policy[at] else { continue };
            let lots = self.states[at].lots;
            let quote = match scan(lots, Some(&quotes[k].1), 0, work) {
                Ok((mut rows, None)) if rows.len() == 1 => rows.pop(),
                Ok(_) => {
                    first_failure.get_or_insert_with(|| "selected reference quote has no cycle at its own inventory".into());
                    None
                }
                Err(reason) if solver_resource_exhausted(&reason) => {
                    first_failure.get_or_insert(reason);
                    materialization_by_budget = true;
                    break;
                }
                Err(reason) => {
                    first_failure.get_or_insert(reason);
                    None
                }
            };
            // The published action is valued by its own cycle at its own state.
            let valued = quote.and_then(|quote| {
                let cycle = quote.cycle.clone()?;
                let law = cycle_law(&cycle, at)?;
                Some((quote, cycle, law))
            });
            let Some((quote, cycle, law)) = valued else {
                failed += 1;
                continue;
            };
            if quote.inventory_lots != lots {
                return Err("materialized reference quote changes its inventory".into());
            }
            window = window.max(cycle.window_seconds);
            materialized += 1;
            published_laws[at] = Some(law);
            self.states[at].reference_action = Some(quote);
        }
        eprintln!("inventory SMDP materialized {materialized}/{chosen_quotes}, failed {failed} {first_failure:?}, {} ms",
            started.elapsed().as_millis());
        // Finite-calendar values of the policy actually published, with its
        // own gain and bias as the long-run reference. A quote whose total
        // advantage over waiting at the current clock is not positive under
        // these values goes back to Wait, and the published policy is
        // evaluated again: the published policy and its values are one.
        let now = remaining.upper;
        let evaluate = |policy: &Self, published_laws: &[Option<ReviewLaw>], deadline: Option<std::time::Instant>, work: &mut dyn SolverWork| {
            let published: Vec<&ReviewLaw> = (0..count)
                .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
            let reference = super::smdp::evaluate(&published, anchor)?;
            eprintln!("inventory SMDP published policy: {} closed classes, gain at 0 {:.6}/s (improved {:.6}/s), residual {:.3e}, forward error {:.3e}",
                reference.anchors.len(), reference.gain[anchor], solution.gain[anchor], reference.residual, reference.forward_error);
            let (values, at_now, slope, stopped) = policy.finite_horizon_values(
                horizon, now, window, &published, &reference, constraints, deadline, work,
            )?;
            Ok::<_, String>((values, at_now, slope, reference, stopped))
        };
        // r_a + Σ P_a [V(now) − τ_a ∂V/∂t] − V(now): an action's total over
        // its own duration against the same values, less waiting's.
        let advantages = |published_laws: &[Option<ReviewLaw>], at_now: &[f64], slope: &[f64]| -> Vec<Option<f64>> {
            let total = |law: &ReviewLaw, at: usize| -> f64 {
                law.reward - at_now[at]
                    + law.successors.iter().map(|&(target, probability)| probability * (at_now[target] - slope[target] * law.seconds)).sum::<f64>()
            };
            (0..count).map(|at| published_laws[at].as_ref().map(|law| total(law, at) - total(&waits[at], at))).collect()
        };
        let (mut values, at_now, slope, mut reference, mut values_stopped) =
            evaluate(&self, &published_laws, plan.begin("calendar values")?, work)?;
        let mut advantage = advantages(&published_laws, &at_now, &slope);
        let reverted: Vec<usize> = (0..count).filter(|&at| advantage[at].is_some_and(|advantage| !(advantage > 0.0))).collect();
        if !reverted.is_empty() {
            // One judgement, one re-evaluation: the quotes without a
            // positive total advantage wait, and the policy that is left is
            // the one valued and published.
            for &at in &reverted {
                self.states[at].reference_action = None;
                published_laws[at] = None;
            }
            eprintln!("inventory SMDP: {} quotes without a positive finite-horizon advantage wait instead", reverted.len());
            let (again, at_now, slope, again_reference, again_stopped) =
                evaluate(&self, &published_laws, plan.begin("calendar values of the reverted policy")?, work)?;
            values = again;
            reference = again_reference;
            values_stopped = again_stopped;
            advantage = advantages(&published_laws, &at_now, &slope);
        }
        for (state, advantage) in self.states.iter_mut().zip(advantage) {
            if let (Some(quote), Some(advantage)) = (&mut state.reference_action, advantage) {
                quote.advantage = advantage;
            }
        }
        // The opportunity law of the published policy (`OpportunityLaw`).
        plan.begin("opportunity law")?;
        let published: Vec<&ReviewLaw> = (0..count)
            .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
        let shares = super::smdp::stationary(&published, &reference)?;
        work.charge(count.saturating_mul(reference.anchors.len().max(1)))?;
        let mut opportunities = OpportunityLaw { first_lots: first, classes: Vec::new(), reach: vec![Vec::new(); count] };
        for class in 0..reference.anchors.len() {
            let members = (0..count).filter(|&at| reference.class[at] == Some(class));
            let (mut requests, mut seconds) = (0.0, 0.0);
            let mut advantages = Vec::new();
            for at in members {
                seconds += shares[at] * published[at].seconds;
                let (Some(law), Some(cycle)) = (&published_laws[at],
                    self.states[at].reference_action.as_ref().and_then(|quote| quote.cycle.as_ref())) else { continue };
                // The cycle's total against waiting through the same time.
                let advantage = law.reward + law.expected_successor(&reference.bias) - reference.bias[at] - holding[at] * law.seconds;
                requests += shares[at] * cycle.requests;
                advantages.push((shares[at] * cycle.requests, advantage / cycle.requests));
            }
            if !(requests > 0.0 && seconds > 0.0) {
                continue;
            }
            for (share, _) in &mut advantages {
                *share /= requests;
            }
            // Absorption into this class from every state.
            let indicator: Vec<f64> = (0..reference.anchors.len()).map(|other| f64::from(u8::from(other == class))).collect();
            let reach = super::smdp::harmonic(&published, &reference, &indicator)?;
            for (at, reach) in reach.into_iter().enumerate() {
                opportunities.reach[at].push(reach.clamp(0.0, 1.0));
            }
            opportunities.classes.push(OpportunityClass { requests_per_second: requests / seconds, advantages });
        }
        opportunities.validate(count)?;
        eprintln!("inventory SMDP opportunity law: {} quoting classes, requests per second {:?}",
            opportunities.classes.len(), opportunities.classes.iter().map(|class| class.requests_per_second).collect::<Vec<_>>());
        if improvement_by_budget {
            budget_stops.push("policy improvement".into());
        }
        if materialization_by_budget {
            budget_stops.push("materialization".into());
        }
        if values_stopped.is_some() {
            budget_stops.push("calendar values".into());
        }
        let report = ReferenceSolveReport {
            budget_stops,
            scan_complete,
            improvement_rounds: rounds,
            improvement_stopped: stopped,
            materialization_stopped: first_failure,
            values_stopped,
            queue_law_unavailable: None,
        };
        Ok((self, values, opportunities, report))
    }
}
