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
///
/// The deadline is read on a schedule amortized over the work, not on every
/// charge (reading the clock per unit of work cost more than the work in
/// the live search) and not every fixed number of charges: after each read
/// the next one is due once the work done reaches, at the rate measured so
/// far (work charged per nanosecond since the budget began), the work of
/// half the time then left, at the slower of the rate since the budget
/// began and the rate over the last interval. Reads therefore come closer together as the
/// deadline nears, their number grows only with the logarithm of the
/// budget over the time of one charge, and a rate that drops (CPU stolen,
/// preempted) is seen at the next read.
pub struct ResourceLimitedWork {
    remaining: usize,
    deadline: std::time::Instant,
    check: fn(usize) -> Result<()>,
    started: std::time::Instant,
    /// Work charged (and buffers admitted, one unit each) since `started`,
    /// and the total at which the deadline is read next.
    charged: u64,
    next_read: u64,
    /// The last read: when, and the work charged by then.
    last_read: Option<(std::time::Instant, u64)>,
}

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
        Ok(Self { remaining: maximum, deadline, check, started, charged: 0, next_read: 0, last_read: None })
    }

    /// Count `units` of work and read the deadline when it is due.
    fn clock(&mut self, units: usize) -> Result<()> {
        self.charged = self.charged.saturating_add(u64::try_from(units).unwrap_or(u64::MAX));
        if self.charged < self.next_read {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if now >= self.deadline {
            return Err("Unknown: inventory solver resource admission stopped: publication deadline".into());
        }
        let left = self.deadline.saturating_duration_since(now).as_nanos();
        // The work of half the time left at the slower of two measured
        // rates: since the budget began, and over the last interval between
        // reads (a rate that fell recently, CPU stolen or preempted, is not
        // averaged away by a faster start). Without a measurable rate yet,
        // the next charge reads the clock again.
        let rate = |from: std::time::Instant, work: u64| -> Option<(u128, u128)> {
            let nanos = now.saturating_duration_since(from).as_nanos();
            (nanos != 0).then(|| (u128::from(self.charged.saturating_sub(work)), nanos))
        };
        let cumulative = rate(self.started, 0);
        let recent = self.last_read.and_then(|(at, work)| rate(at, work));
        let slower = match (cumulative, recent) {
            // work₁/ns₁ ≤ work₂/ns₂ ⇔ work₁·ns₂ ≤ work₂·ns₁.
            (Some(a), Some(b)) => Some(if a.0 * b.1 <= b.0 * a.1 { a } else { b }),
            (a, b) => a.or(b),
        };
        let ahead = slower.map_or(0, |(work, nanos)| work * left / (2 * nanos));
        self.next_read = self.charged.saturating_add(u64::try_from(ahead).unwrap_or(u64::MAX).max(1));
        self.last_read = Some((now, self.charged));
        Ok(())
    }

    pub(super) fn limit_duration(&mut self, started: std::time::Instant, duration: std::time::Duration) -> Result<()> {
        let deadline = started.checked_add(duration).ok_or("solver time budget overflow")?;
        self.deadline = self.deadline.min(deadline);
        // The read schedule was set for the old deadline.
        self.next_read = self.charged;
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
        self.clock(amount)?;
        self.remaining.charge(amount)
    }
    fn reserve(&mut self, additional_bytes: usize) -> Result<()> {
        self.clock(1)?;
        self.reserve_memory(additional_bytes)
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

pub(super) fn validate_solver_settings(maximum_work: usize, poisson_tail: f64) -> Result<()> {
    if maximum_work == 0 || !(0.0 < poisson_tail && poisson_tail < 1.0) {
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
    /// Complete certified Funding schedule for this operating horizon.
    pub funding: Vec<InventoryFunding>,
}

#[derive(Clone)]
pub struct InventoryPolicy {
    states: Vec<InventoryState>,
    maximum_solver_work: usize,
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
    /// Point value scores at the nodes, after any settlement there; the
    /// node at t = 0 is the point score of the terminal disposal plus a
    /// settlement at the operating end itself (`settlements[0]`).
    scores: Vec<Vec<f64>>,
    /// Per segment between adjacent nodes, the bound on every state's value
    /// beyond the hull of its two node scores inside it: the numerical error
    /// of the recursion (chord, affine extension, carried from earlier
    /// segments).
    errors: Vec<f64>,
    /// Per node and state, the signed part of the value that is not its
    /// affine limit, V − (g v + b + δ_∞): the only part the exponential
    /// sojourn law shapes (zero at the terminal node, which is exact): each
    /// state's sojourn error is within its size (`PointValueStrip::step_error`).
    transient: Vec<Vec<f64>>,
    /// Per node, the Funding cash per long lot settled exactly there (zero
    /// elsewhere): the node's scores include it, so V just below the node
    /// (less time left: the settlement has passed) is its score less this
    /// cash on the state's lots (`PointValueStrip::value`).
    settlements: Vec<f64>,
    /// The least remaining time, seconds, of a clock these values serve:
    /// the nodes cover the live decision's reads below every clock down to
    /// this one (`finite_horizon_values`), and no further.
    clock_floor: f64,
    /// Per state, the numerical error of its value that the calendar
    /// recursion does not carry (#407 K5, final design §9), as a total (USDC
    /// score, never per second): the forward error of the published
    /// policy's long-run reference (g, b), whose bias the affine regime
    /// extends. `PointValueStrip` counts it once per state, beside the band
    /// and sojourn parts. The drift of an action's total between two cuts is
    /// not an error of these values (they are computed under this cut's
    /// laws) and is not here (`OrderingCheck`).
    reference_error: Vec<f64>,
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
            funding,
            terminal_points: indices.iter().map(|&index| self.terminal[index].point.clone()).collect(),
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(super) fn validate(&self) -> Result<()> {
        validate_solver_settings(self.maximum_solver_work, self.poisson_tail_tolerance)?;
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

    /// Whether these values serve a clock with `remaining_seconds` left.
    pub fn serves(&self, remaining_seconds: f64) -> bool {
        remaining_seconds >= self.clock_floor && self.nodes.last().is_some_and(|&last| remaining_seconds <= last)
    }

    /// The published values hold the nodes from below the live decision's
    /// read window to the publication clock (`finite_horizon_values`): every
    /// node lies in [0, horizon], every Funding settlement inside that range
    /// is a node with its own cash, and where the range reaches t = 0 its
    /// first node is the point terminal disposal.
    pub(super) fn validate(&self, boundary: &InventoryBoundary, horizon: f64, constraints: &OperatingConstraints) -> Result<()> {
        let width = self.lots.len();
        let (Some(&first), Some(&last)) = (self.nodes.first(), self.nodes.last()) else {
            return Err("invalid published inventory values".into());
        };
        if self.horizon != horizon || first < 0.0 || last > horizon
            || !(first <= self.clock_floor && self.clock_floor <= last)
            || self.nodes.iter().any(|time| !time.is_finite())
            || self.nodes.windows(2).any(|pair| pair[0] >= pair[1])
            || self.scores.len() != self.nodes.len() || self.errors.len() + 1 != self.nodes.len()
            || self.transient.len() != self.nodes.len()
            || self.settlements.len() != self.nodes.len()
            || self.scores.iter().chain(&self.transient).any(|node| node.len() != width || node.iter().any(|value| !value.is_finite()))
            || self.errors.iter().any(|error| !(error.is_finite() && *error >= 0.0))
            || self.reference_error.len() != width
            || self.reference_error.iter().any(|error| !(error.is_finite() && *error >= 0.0))
            || self.lots.is_empty()
            || self.lots.windows(2).any(|pair| pair[0] >= pair[1])
        { return Err("invalid published inventory values".into()); }
        // Settlements inside the range are nodes carrying their cash.
        for cash in boundary.funding.iter().filter(|cash| first < cash.remaining_seconds && cash.remaining_seconds <= last) {
            let node = self.nodes.binary_search_by(|time| time.total_cmp(&cash.remaining_seconds))
                .map_err(|_| "published inventory values lack a Funding settlement node")?;
            if self.settlements[node] == 0.0 && cash.point_cash_per_long_lot.is_some_and(|cash| cash != 0.0) {
                return Err("published inventory values lack a Funding settlement's cash".into());
            }
        }
        if first == 0.0 {
            // The operating end's own settlements, summed in the order the
            // recursion sums them.
            let mut at_end = 0.0;
            for cash in boundary.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0) {
                at_end += cash.point_cash_per_long_lot.ok_or("published inventory values lack a settlement's point cash")?;
            }
            if self.settlements[0] != at_end {
                return Err("published inventory values misstate the operating end's settlement".into());
            }
            for (&lots, &score) in self.lots.iter().zip(&self.scores[0]) {
                let index = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                    .map_err(|_| "published inventory exceeds authorized terminal disposal domain")?;
                // The node at t = 0 is the point law's terminal disposal and
                // a settlement at the operating end itself.
                let settled = self.settlements[0] * lots as f64;
                if boundary.terminal[index].point.as_ref().and_then(|point| point_score(constraints, point))
                    .map(|disposal| disposal + settled) != Some(score)
                {
                    return Err("published inventory changes the point terminal disposal".into());
                }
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

    /// The value score of the state `lots` at the publication clock (the
    /// last node), with the bound on its error there: its reference error,
    /// its sojourn-shaped part, and the numerical error the recursion carries
    /// to that node (the affine limit's bound and what earlier segments
    /// carried, inside the last segment's published error, which also holds
    /// its chord: a bound, not tight at the node).
    pub fn at_clock(&self, lots: i64) -> Result<(f64, f64)> {
        let (state, _) = self.covered_indices((lots, lots))?;
        let node = self.scores.len().checked_sub(1).ok_or("empty published inventory values")?;
        let carried = self.errors.last().copied().unwrap_or(0.0);
        Ok((self.scores[node][state], self.reference_error[state] + self.transient[node][state].abs() + carried))
    }

    pub fn require_lattice_coverage(&self, lattice: &std::ops::RangeInclusive<i64>) -> Result<()> {
        self.covered_indices((*lattice.start(), *lattice.end())).map(|_| ())
    }

    /// V(target) − V(origin) at one clock as a score, enclosing that
    /// difference over the published node scores and segment errors that
    /// cover the clock (a diagnostic read; the live decision reads
    /// `point_strip`).
    pub fn same_time_difference(&self, origin: i64, target: i64, remaining_seconds: f64) -> Result<Interval> {
        let (origin, _) = self.covered_indices((origin, origin))?;
        let (target, _) = self.covered_indices((target, target))?;
        if !(0.0 <= remaining_seconds && remaining_seconds <= self.horizon) {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        if origin == target {
            return Ok(Interval::point(0.0));
        }
        let difference = |node: usize| self.scores[node][target] - self.scores[node][origin];
        let at = self.nodes.partition_point(|&time| time < remaining_seconds);
        if self.nodes.get(at) == Some(&remaining_seconds) {
            return Ok(Interval::point(difference(at)));
        }
        let segment = at.checked_sub(1).filter(|&segment| segment < self.errors.len())
            .ok_or("Unknown: same-time inventory jump lacks value coverage")?;
        let (left, right) = (difference(segment), difference(segment + 1));
        let error = 2.0 * self.errors[segment];
        Interval::new(left.min(right) - error, left.max(right) + error)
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
        &self, lots: std::ops::RangeInclusive<i64>, earliest: f64, latest: f64, work: &mut dyn SolverWork,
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
            scores.extend_from_slice(&self.scores[node][start..=end]);
        }
        // Per state: the band's reach beyond its two points over the window
        // (the numerical bound between nodes, no structure across states).
        let segment = self.errors[first..last].iter().copied().fold(0.0, f64::max);
        let segments = vec![segment; width];
        // Per adjacent pair (n, n + 1): the bound D_n on the error of the
        // difference V(n + 1) − V(n) read at the mean of a random time in
        // the window (`PointValueStrip::step_error`).
        let mut steps = Vec::with_capacity(width.saturating_sub(1));
        for pair in 0..width.saturating_sub(1) {
            let difference = |node: usize| scores[(node - first) * width + pair + 1] - scores[(node - first) * width + pair];
            let chord_at = |node: usize, value: f64| {
                let share = (self.nodes[node] - self.nodes[first]) / (self.nodes[last] - self.nodes[first]);
                (value - difference(first) - share * (difference(last) - difference(first))).abs()
            };
            // At a settlement node inside the window the difference also
            // takes its left limit (`PointValueStrip::value`): the node's
            // value less one lot's settlement cash. Both are sampled.
            let chord = (first + 1..=last).filter(|&node| node < last || self.settlements[node] != 0.0)
                .map(|node| chord_at(node, difference(node)).max(chord_at(node, difference(node) - self.settlements[node])))
                .fold(0.0, f64::max);
            // Each state's own sojourn bound |T|: the two states of a pair
            // may hold different actions (a Wait and a quote), whose
            // durations the exponential law misstates differently, so
            // nothing is assumed to cancel between them.
            let sojourn = self.transient[first..=last].iter()
                .map(|node| node[start + pair + 1].abs() + node[start + pair].abs()).fold(0.0, f64::max);
            // Each state's reference error once (`InventoryValues::reference_error`).
            let reference = self.reference_error[start + pair] + self.reference_error[start + pair + 1];
            steps.push(2.0 * (segments[pair] + segments[pair + 1] + chord) + sojourn + reference);
        }
        if steps.iter().any(|step| !step.is_finite()) {
            return Err("Unknown: inventory value error is not finite".into());
        }
        Ok(PointValueStrip {
            first_lots: *lots.start(), width, nodes: self.nodes[first..=last].to_vec(), scores,
            settlements: self.settlements[first..=last].to_vec(), steps,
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
    /// Funding cash per long lot settled at each node (`InventoryValues::settlements`).
    settlements: Vec<f64>,
    /// Per adjacent pair of states of the strip, the bound on the error of
    /// their value difference (`step_error`).
    steps: Vec<f64>,
}

impl PointValueStrip {
    /// D: the bound on the error of a difference V(n + 1, t) − V(n, t) for
    /// any adjacent pair of the inventories `lots` (clipped to the strip),
    /// read at the mean of a random time in the window (#407 K6/K7). The
    /// published V is V + e, e = (sojourn error) + (numerical error), each
    /// state's sojourn error within its sojourn-shaped part |T(n)|
    /// (`InventoryValues::transient`, the bound of each state on its own),
    /// so
    ///   |e(n + 1) − e(n)| ≤ |T(n + 1)| + |T(n)| + |e_num(n + 1)| + |e_num(n)|.
    /// Neither part is assumed to cancel between the two states: they may
    /// hold different actions, a Wait and a quote, whose sojourn laws the
    /// exponential law misstates differently, and the numerical errors (the
    /// band's reach beyond its points) have no structure across states.
    /// The joint duration kernel of K3 replaces the sojourn part with the
    /// exact law. Reading the difference at
    /// the mean of a random time instead of its expectation adds the
    /// distance of the difference from its chord over the window; each time
    /// term counts twice (the expectation over the time and the read at its
    /// mean).
    pub(crate) fn step_error(&self, lots: std::ops::RangeInclusive<i64>) -> f64 {
        let first = usize::try_from(lots.start().saturating_sub(self.first_lots).max(0)).unwrap_or(usize::MAX);
        let last = usize::try_from(lots.end().saturating_sub(self.first_lots)).map_or(0, |last| last.min(self.width - 1));
        // Pairs (n, n + 1) with both inside [first, last].
        self.steps.get(first..last).unwrap_or(&[]).iter().copied().fold(0.0, f64::max)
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
        // Below a settlement node the settlement has passed: the node's
        // left limit, its score less the cash on this state's lots.
        let right = score(node) - self.settlements[node] * lots as f64;
        Ok(left + (remaining - left_time) / (right_time - left_time) * (right - left))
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

/// Why the policy stage of a reference solve ended (#407 K5, final design
/// §9 and §17: unreachable, ill-conditioned, budget and stop reasons are
/// reported apart, never as a string to parse).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SolveStop {
    /// Policy iteration finished with all scanned actions valued and no
    /// improvement beyond the evaluation's own residuals.
    NoStateImproves,
    /// The evaluated policy stands, but ranking against the full action
    /// surface is unresolved because some quotes could not be valued.
    UnresolvedQuotes,
    /// The published policy was evaluated under this cut's laws and no
    /// improvement was run (the fixed-policy evaluation of K5).
    EvaluatedOnly,
    /// As many rounds as states without a fixed point.
    RoundBudget,
    /// The improvement stage's time ended in this round (1-based); the
    /// last evaluated policy stands.
    TimeBudget { round: usize },
    /// The solver's work or memory admission ended the stage.
    Resources { reason: String },
    /// The improved policy of a round had no evaluation (a singular or
    /// non-finite system); the last evaluated policy stands.
    StepUnevaluable { reason: String },
    /// The improved policy of a round was ill-conditioned (κ₁ u ≥ 1, see
    /// `smdp`); the last evaluated policy stands.
    IllConditioned { condition: f64 },
}

impl SolveStop {
    /// A stop at the solve's time or resources rather than at its own end.
    pub fn by_budget(&self) -> bool {
        matches!(self, Self::RoundBudget | Self::TimeBudget { .. } | Self::Resources { .. })
    }
}

/// The second-best legal action of a state in the last improvement round
/// that compared its candidates: its geometry (None: Wait), its law, and
/// the total by which the published action led it there (USDC, the score
/// R + P b − g_i τ of both under the same evaluation; never per second).
/// `by_gain`: the published action led on the successors' gain P g, a
/// long-run difference, rather than on the score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerUp {
    #[serde(deserialize_with = "Option::deserialize")]
    pub geometry: Option<QuoteGeometry>,
    pub law: super::smdp::ReviewLaw,
    pub margin: f64,
    pub by_gain: bool,
}

/// One state of a published reference: the law its published action had
/// at the solve's cut (Wait: its review law of waiting), and its runner-up
/// when one was compared. A later solve evaluates both under its own laws
/// (`improve_reference_smdp`, `WarmStart`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceChoice {
    pub law: super::smdp::ReviewLaw,
    #[serde(deserialize_with = "Option::deserialize")]
    pub runner_up: Option<RunnerUp>,
}

/// What a published reference gives a later solve on the same lattice: its
/// policy geometry and, per state, its choice (`ReferenceChoice`).
pub struct WarmStart<'a> {
    pub policy: &'a [Option<QuoteGeometry>],
    pub choices: &'a [ReferenceChoice],
}

/// The ordering of each state's published action over its runner-up,
/// checked under this solve's laws (#407 K5, final design §9: "if the
/// action-difference error bounds are ε_a, ε_b, only an estimated
/// difference beyond their sum proves the ordering"). For an action x at
/// state i, ε_x = the numerical error of its total (the evaluation's
/// residual plus its forward error) + its measured drift: the change of
/// its total between the source reference's laws and this cut's, under
/// this evaluation's (g, b).
///
/// This is not a proof in the sense of §9. The drift is measured between
/// two cuts, not a bound on the error of compressing the market to its
/// representative state, and the numerical part rests on an estimate of
/// κ₁ (Hager's, a lower bound on ‖A⁻¹‖₁). No bound on that compression
/// error exists yet. A state counted as `proven` is one whose published
/// action still leads by more than these measured errors; the check only
/// decides whether improvement is wanted before the renewal, and nothing
/// is sent on it. States whose source quote is no longer legal or valued
/// here, or went back to Wait, are not proven.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderingCheck {
    /// States whose published action leads its runner-up by more than the
    /// sum of the two measured errors, or that have no other action.
    pub proven: usize,
    /// The inventories (lots) of the states where it does not, or whose
    /// runner-up could not be valued here: improvement has economic value
    /// there.
    pub unproven: Vec<i64>,
    /// Largest measured drift of a published action or runner-up (USDC total).
    pub largest_projection_error: f64,
}

/// How the reference solve ended (#407 K5/K6, final design §9 and §10):
/// a stage stopped by the solve's time or resource budget publishes what it
/// had evaluated, and says so here. The values carry their own unresolved
/// part in their bands (`InventoryValues`); this says where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceSolveReport {
    /// Whether every legal quote of the surface was scanned, and the scan's
    /// coverage: quotes with a cycle, and quotes refused one.
    pub scan_complete: bool,
    pub scanned_quotes: usize,
    pub refused_quotes: usize,
    /// States whose starting action came from the source reference
    /// (`WarmStart`); the others started at Wait.
    pub warm_started_states: usize,
    /// Rounds of policy improvement whose policy was evaluated.
    pub improvement_rounds: usize,
    /// Why the policy stage ended.
    pub improvement_stopped: SolveStop,
    /// Chosen quotes valued at their own inventory, and those that could not
    /// be (they wait).
    pub materialized: usize,
    pub materialize_failed: usize,
    /// The published policy's evaluation: closed classes, residuals,
    /// forward error and the largest estimated κ₁ of its reduced matrices.
    pub classes: usize,
    pub residual: f64,
    pub gain_residual: f64,
    pub forward_error: f64,
    pub condition: f64,
    /// The ordering check of a warm-started solve (`OrderingCheck`); None
    /// without a source reference.
    #[serde(deserialize_with = "Option::deserialize")]
    pub ordering: Option<OrderingCheck>,
    /// Why the evaluation of the source policy that preceded this
    /// improvement had no result (improvement then started from the source
    /// policy itself, or from Wait where that has no evaluation).
    #[serde(deserialize_with = "Option::deserialize")]
    pub evaluation_failed: Option<String>,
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
        if self.budget_stops.iter().any(String::is_empty)
            || [self.residual, self.gain_residual, self.forward_error].iter().any(|value| !(value.is_finite() && *value >= 0.0))
            || !(self.condition.is_finite() && self.condition >= 1.0)
            || self.ordering.as_ref().is_some_and(|ordering| !(ordering.largest_projection_error.is_finite()
                && ordering.largest_projection_error >= 0.0))
        {
            return Err("invalid reference solve report".into());
        }
        Ok(())
    }

    /// Whether a warm-started solve left a state whose ordering is not
    /// proven: improvement there has economic value.
    pub fn improvement_wanted(&self) -> bool {
        self.ordering.as_ref().is_some_and(|ordering| !ordering.unproven.is_empty())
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
    /// distance) is within binary64 precision of the values (the live
    /// decision compares advantages far below one tick on one lot, so no
    /// coarser resolution is imposed), every later value is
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
    /// the numerical error in the bands: each state's sojourn error is within
    /// its size. The live decision compares actions; their reads at the
    /// current inventory cancel exactly, and each read away from it is
    /// bounded by the two states' own sizes (`PointValueStrip::step_error`).
    /// The joint kernel replaces this once K3 provides a cycle's truncated
    /// conditional expectations.
    ///
    /// Publishes nodes with the point value score of every state (the
    /// terminal disposal's at t = 0) and, per segment, the bound on V beyond
    /// the hull of its two node scores: V's distance from their chord (the
    /// largest second difference of x over the steps either node's Poisson
    /// mixture reaches, × (Λ Δt)²/8), the affine extension's bound and what
    /// earlier segments carried. The live decision's read window has a node
    /// every uniformized step. Also returns V and ∂V/∂t at `now` seconds
    /// left, a node.
    #[allow(clippy::too_many_arguments)]
    fn finite_horizon_values(
        &self, horizon: f64, now: f64, earliest_clock: f64, window: f64, laws: &[&super::smdp::ReviewLaw], solution: &super::smdp::Solution,
        constraints: &OperatingConstraints, deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
    ) -> Result<(InventoryValues, Vec<f64>, Vec<f64>, Option<String>)> {
        let count = self.states.len();
        if !horizon.is_finite() || horizon <= 0.0 || !(now > 0.0 && now <= horizon) || laws.len() != count
            || !(0.0 <= earliest_clock && earliest_clock <= now)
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
        let mut stopped: Option<String> = None;
        // Settlement boundaries, then the published times: the boundaries,
        // the current clock and, below it, the live decision's window of
        // reads (`window`: its review's longest row, then the queue
        // continuation's longest mean fill time or the in-flight windows,
        // `kernel::ReferenceCycle::window_seconds`) below every clock the
        // publication serves, down to `earliest_clock`, the remaining time
        // at the end of its validity.
        let mut boundaries: Vec<f64> = self.funding.iter().map(|cash| cash.remaining_seconds)
            .chain([horizon]).filter(|&time| 0.0 < time && time <= horizon).collect();
        boundaries.sort_unstable_by(f64::total_cmp);
        boundaries.dedup();
        // The read window has a node every uniformized step 1/Λ: V is the
        // Poisson mixture of the steps, so its distance from the chord of
        // two nodes one step apart is at most the steps' largest second
        // difference / 8, the finest resolution the recursion has. Where the
        // memory admission refuses that many nodes the spacing doubles until
        // it admits them (a coarser chord, with its own larger bound).
        let low = (earliest_clock - window).max(0.0);
        let mut spacing = if fastest > 0.0 { 1.0 / fastest } else { now - low };
        let targets = loop {
            let mut targets = boundaries.clone();
            targets.push(now);
            if spacing > 0.0 {
                let mut time = now - spacing;
                while time > low {
                    targets.push(time);
                    time -= spacing;
                }
                targets.push(low);
            }
            targets.retain(|&time| time > 0.0);
            targets.sort_unstable_by(f64::total_cmp);
            targets.dedup();
            // Memory only: past its time the recursion still publishes, by
            // the affine limit from the step it stands at.
            let bytes = std::mem::size_of::<f64>()
                .saturating_mul(count.saturating_mul(2 * targets.len() + 10).saturating_add(targets.len()));
            match work.reserve_memory(bytes) {
                Ok(()) => break targets,
                Err(reason) if solver_resource_exhausted(&reason) && spacing > 0.0 && spacing < now - low => spacing *= 2.0,
                Err(reason) => return Err(reason),
            }
        };
        let disposal = self.states.iter().zip(&self.terminal_points).map(|(state, terminal)| terminal.as_ref()
            .and_then(|terminal| point_score(constraints, terminal))
            .ok_or_else(|| format!("Unknown: the terminal disposal of {} lots has no point law", state.lots)))
            .collect::<Result<Vec<f64>>>()?;
        let mut value = disposal.clone();
        // Funding settled exactly at the end is paid on every path with time left.
        let lots: Vec<f64> = self.states.iter().map(|state| state.lots as f64).collect();
        let settle = |cash: &InventoryFunding| -> Result<f64> {
            cash.point_cash_per_long_lot.ok_or_else(|| "Unknown: a Funding settlement's cash has no point law".into())
        };
        // A settlement at the operating end itself is paid on the inventory
        // held there: the t = 0 node carries it like every settlement node
        // (its score includes the cash, `settlements` records it).
        let mut at_end = 0.0;
        for cash in self.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0) {
            at_end += settle(cash)?;
        }
        // One addition per state, as `InventoryValues::validate` checks it.
        for (value, lots) in value.iter_mut().zip(&lots) {
            *value += at_end * lots;
        }
        let mut nodes = vec![0.0];
        let mut transient = vec![vec![0.0; count]];
        let mut settlements = vec![at_end];
        let mut scores = vec![value.clone()];
        let mut errors: Vec<f64> = Vec::with_capacity(targets.len());
        // Publish `value` at `time`; `error` bounds every state's V beyond
        // the hull of the two node values inside the segment that ends here.
        let mut publish = |time: f64, value: &[f64], error: f64, sojourn: Vec<f64>, settled: f64| {
            transient.push(sojourn);
            settlements.push(settled);
            scores.push(value.to_vec());
            errors.push(error);
            nodes.push(time);
        };
        // δ_∞ of the recursion at step n and the bound on every later
        // deviation's distance from it: (range/2 on every closed class) +
        // (the transient states' distance from the absorption mean).
        let asymptote = |value: &[f64], n: u64, work: &mut dyn SolverWork| -> Result<(Vec<f64>, f64)> {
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
            let limit = super::smdp::harmonic(laws, solution, &middle, work)?;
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
                    last: (mean + spread + 30.0).ceil() as u64, weight: 1.0, total: 0.0, sum: Vec::new(),
                }
            }).collect();
            pending.reverse();
            let mut active: Vec<CalendarNode> = Vec::new();
            // (time, values, chord error) of this segment's nodes, published
            // once the segment's affine limit is known.
            // (time, values, chord error, error of the values themselves).
            let mut records: Vec<(f64, Vec<f64>, f64, f64)> = Vec::with_capacity(inside.len());
            let mut limit: Option<(Vec<f64>, f64)> = None;
            // `history[k]`: the largest second difference over the states of
            // x at step k. V(t) is the Poisson mixture of the steps, so its
            // second derivative in time is Λ² times a mixture of these, and
            // between two published times it is bounded by their largest
            // over the steps either time's mixture reaches: from the earlier
            // node's first step to the later node's last.
            let mut history: Vec<f64> = vec![0.0];
            // The first step and mean step of the last node published in
            // this segment (the segment's start: step 0).
            let (mut previous_first, mut previous_mean) = (0u64, 0.0_f64);
            let curvature_from = |history: &[f64], from: u64| history.get(from as usize..).unwrap_or(&[])
                .iter().copied().fold(0.0_f64, f64::max);
            let mut n = 0u64;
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
                }
                while active.first().is_some_and(|node| node.last <= n) {
                    let node = active.remove(0);
                    // The chord of this node and the previous one: V's
                    // second derivative between them is at most Λ² times the
                    // largest second difference their mixtures reach, so its
                    // distance from the chord is at most that × (Λ Δt)² / 8.
                    let span = node.mean - previous_mean;
                    // The node sums the Poisson mixture over steps
                    // first..=last only and renormalizes: the mass outside is
                    // at most the Chernoff (lower) and Bernstein (upper) tail
                    // bounds, and every omitted step's value is within the
                    // values reached plus the largest step per step beyond,
                    // so the read is off by at most twice that mass times it.
                    let below = (node.mean - node.first as f64).max(0.0);
                    let above = (node.last + 1) as f64 - node.mean;
                    let tail = (-below * below / (2.0 * node.mean)).exp()
                        + (-above * above / (2.0 * (node.mean + above / 3.0))).exp();
                    let reach = value.iter().fold(0.0_f64, |scale, value| scale.max(value.abs()))
                        + increment.as_ref().map_or(0.0, |step| step.iter().fold(0.0_f64, |scale, step| scale.max(step.abs())))
                            * (node.last - node.first + 1) as f64;
                    let truncated = 2.0 * tail * reach;
                    let error = curvature_from(&history, previous_first) * span * span / 8.0 + truncated;
                    (previous_first, previous_mean) = (node.first, node.mean);
                    unresolved = unresolved.max(error);
                    records.push((node.time, node.sum.iter().map(|sum| sum / node.total).collect(), error, truncated));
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
                    let (limit_now, error) = asymptote(&value, n, work)?;
                    let reached = curvature_from(&history, previous_first);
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
                        let span = node.mean.max(n as f64) - previous_mean;
                        let node_error = reached * span * span / 2.0 + error;
                        (previous_first, previous_mean) = (node.first, node.mean);
                        unresolved = unresolved.max(node_error);
                        extended += 1;
                        records.push((node.time, values, node_error, error));
                    }
                    // The bend lies in the steps before n: only the first
                    // node past n spans it; between later nodes the values
                    // are affine within `error`.
                    let mut bend = {
                        let span = (n as f64 - previous_mean).max(0.0);
                        curvature_from(&history, previous_first) * span * span / 2.0
                    };
                    for node in pending.drain(..).rev() {
                        let elapsed = node.time - start;
                        let node_error = error + std::mem::take(&mut bend);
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
                    let (limit_now, error) = asymptote(&value, n, work)?;
                    // Below binary64 precision of the values themselves the
                    // recursion cannot resolve more.
                    let scale = value.iter().fold(0.0_f64, |scale, value| scale.max(value.abs()));
                    if error <= f64::EPSILON * scale {
                        // Every later value is (n/Λ) g + b + δ_∞ within `error`.
                        for node in pending.drain(..).rev() {
                            let elapsed = node.time - start;
                            // The bend lies in the steps before n; past n the
                            // values are affine within `error`.
                            let span = (n as f64 - previous_mean).max(0.0);
                            let node_error = error + curvature_from(&history, previous_first) * span * span / 2.0;
                            (previous_first, previous_mean) = (n, n as f64);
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
                    history.push(current.iter().zip(previous).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max));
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
                None if fastest > 0.0 => Some(asymptote(&value, n, work)?),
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
                let mut settled = 0.0;
                let here = transient_of(time, &values);
                sojourn = here.iter().fold(sojourn, |largest, &part| largest.max(part.abs()));
                let error = chord + limit_error + carried;
                unresolved = unresolved.max(error);
                if time == end {
                    end_error = value_error;
                    // The boundary itself is after any settlement there.
                    for cash in self.funding.iter().filter(|cash| cash.remaining_seconds == end) {
                        let per_lot = settle(cash)?;
                        settled += per_lot;
                        for (value, lots) in values.iter_mut().zip(&lots) {
                            *value += per_lot * lots;
                        }
                    }
                    value.clone_from(&values);
                    ended = true;
                }
                publish(time, &values, error, here, settled);
            }
            if !ended {
                return Err("finite-horizon segment lost its end".into());
            }
            carried += end_error;
            start = end;
        }
        // The live decision reads only the window [low, now]: its errors are
        // reported apart from the calendar's largest (a long segment far
        // from the clock, between settlements, has a wide chord that no
        // decision reads).
        let read = nodes.partition_point(|&time| time < low);
        let window_error = errors.get(read..).unwrap_or(&[]).iter().copied().fold(0.0_f64, f64::max);
        let window_sojourn = transient.get(read..).unwrap_or(&[]).iter().flatten()
            .fold(0.0_f64, |largest, part| largest.max(part.abs()));
        eprintln!("inventory SMDP finite horizon: {} nodes ({extended} by the affine regime), uniformization rate {fastest:.4}/s, {steps} steps over {horizon:.0}s; numerical error (chord, extension, carried) {window_error:.3e} over the decision's read window [{low:.0}, {now:.0}] s, {unresolved:.3e} largest anywhere on the calendar, {carried:.3e} carried from earlier segments; sojourn-shaped part (not resolved: bounded per state, `step_error`) {window_sojourn:.3e} over the read window, {sojourn:.3e} anywhere",
            nodes.len());
        let at = nodes.iter().position(|&time| time == now).filter(|&at| at > 0)
            .ok_or("finite-horizon publication lacks the current node")?;
        let profit = |node: usize, state: usize| scores[node][state];
        let at_now: Vec<f64> = (0..count).map(|state| profit(at, state)).collect();
        let slope: Vec<f64> = (0..count)
            .map(|state| (profit(at, state) - profit(at - 1, state)) / (nodes[at] - nodes[at - 1])).collect();
        // Published: only the nodes the live decision can read, from the
        // last node at or below `low` (the read window of the latest clock
        // the publication serves) to the clock's own node (final design
        // §16.3: immutable snapshots, no repeated full payloads). The rest of
        // the calendar served this solve only (the advantages above, the
        // values at its own clock) and is not kept.
        let from = nodes.partition_point(|&time| time <= low).saturating_sub(1);
        let values = InventoryValues {
            horizon, lots: self.states.iter().map(|state| state.lots).collect(),
            nodes: nodes[from..=at].to_vec(), scores: scores[from..=at].to_vec(), errors: errors[from..at].to_vec(),
            transient: transient[from..=at].to_vec(), settlements: settlements[from..=at].to_vec(),
            clock_floor: earliest_clock,
            // Set by the caller from the reference it publishes these with.
            reference_error: vec![0.0; count],
        };
        eprintln!("inventory SMDP published values: {} of {} nodes over [{:.0}, {now:.0}] s × {count} states",
            values.nodes.len(), nodes.len(), values.nodes[0]);
        Ok((values, at_now, slope, stopped))
    }

    /// The reference policy and its published values (#407 K5/K6).
    ///
    /// States are inventories with no working order and no pending command.
    /// The actions of a state are Wait (one review) and each legal quote's
    /// regenerative cycle (`kernel::ReferenceCycle`): Post, then the
    /// published continuation policy until the order is gone, with every
    /// reward, second and successor inventory of the cycle in one law. No
    /// exit to zero inventory is offered and no return to an anchor is
    /// required: a policy with several closed classes is evaluated class by
    /// class (`smdp::evaluate`).
    ///
    /// Two modes (final design §9, 后台最小估值):
    /// - `improve == false`, evaluation: the source reference's published
    ///   policy (`WarmStart`), each quote valued again at its own inventory
    ///   under this cut's laws, is evaluated as it stands: no scan and no
    ///   improvement. Its runner-ups are valued too, and the ordering of
    ///   every state is checked (`OrderingCheck`).
    /// - `improve == true`: the quote surface is scanned at zero inventory
    ///   and Howard's improvement runs from the source policy where its
    ///   quotes are legal here (else from Wait), comparing totals (the
    ///   successors' gain, then R + P b − g τ). It stops when no state
    ///   improves beyond the evaluation's own residuals, or at the round,
    ///   time or resource budget (`SolveStop`), and the last evaluated policy
    ///   is materialized at its own states.
    ///
    /// Either way the published values are the finite-calendar evaluation of
    /// the policy actually published, with its own gain and bias as the
    /// long-run reference; a quote without a positive total advantage over
    /// waiting goes back to Wait and the policy that is left is evaluated
    /// again. Returns, with the values and the opportunity law, the solve's
    /// report and the published choice of every state (`ReferenceChoice`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn improve_reference_smdp(
        mut self,
        horizon: f64,
        remaining: Interval,
        read_window: f64,
        constraints: &OperatingConstraints,
        plan: &mut SolvePlan,
        work: &mut dyn SolverWork,
        mut scan: impl FnMut(i64, Option<&ReferenceQuote>, usize, &mut dyn SolverWork) -> Result<(Vec<ReferenceQuote>, Option<usize>)>,
        mut legal: impl FnMut(i64, &ReferenceQuote, &mut dyn SolverWork) -> Result<bool>,
        start: Option<&WarmStart<'_>>,
        improve: bool,
    ) -> Result<(Self, InventoryValues, OpportunityLaw, ReferenceSolveReport, Vec<ReferenceChoice>)> {
        use super::kernel::{CycleAllocation, ReferenceCycle};
        use super::smdp::{ReviewLaw, SmdpFailure, Solution};
        remaining.validate()?;
        constraints.validate()?;
        if remaining.lower < 0.0 || remaining.upper <= 0.0 || remaining.upper > horizon {
            return Err("invalid inventory improvement domain".into());
        }
        work.constrain(self.maximum_solver_work);
        let started = std::time::Instant::now();
        let count = self.states.len();
        if start.is_some_and(|start| start.policy.len() != count || start.choices.len() != count) {
            return Err("the source reference does not cover this lattice".into());
        }
        if !improve && start.is_none() {
            return Err("an evaluation of the published policy needs its source reference".into());
        }
        // The stage names of this mode in the solve's plan (`SolvePlan`).
        let stages = if improve {
            ["materialization", "calendar values", "calendar values of the reverted policy", "opportunity law"]
        } else {
            ["evaluation", "evaluation calendar values", "evaluation calendar values of the reverted policy", "evaluation opportunity law"]
        };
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
        // The law of a cycle from state `at` under one allocation of its
        // acceptance (`kernel::CycleAllocation`): the cycle's own reward, the
        // holding reward of each inventory it passes for the time it spends
        // there (a rejected Post's wait at `at` included), and the inventory
        // it ends at; with its expected requests. None when a fill would
        // leave the lattice.
        let cycle_law = |cycle: &ReferenceCycle, allocation: &CycleAllocation, at: usize| -> Option<(ReviewLaw, f64)> {
            let law = cycle.law(allocation).ok()?;
            let mut reward = law.profit - request_weight * law.requests - capital_weight * law.capital_seconds;
            reward += holding[at] * law.rejected_seconds;
            let mut successors = Vec::with_capacity(law.reach.len() + 1);
            // The rejected mass ends back at `at`, with the unfilled.
            let (mut above, mut rested) = (1.0, 0.0);
            for filled in 0..=law.reach.len() {
                let target = usize::try_from(at as i64 + i64::from(cycle.side) * filled as i64).ok().filter(|&target| target < count)?;
                let next = law.reach.get(filled).copied().unwrap_or(0.0);
                if above - next > 0.0 {
                    successors.push((target, above - next));
                }
                above = next;
                if let Some(&rest) = law.rest.get(filled) {
                    reward += holding[target] * (rest - rested);
                    rested = rest;
                }
            }
            let review = ReviewLaw { reward, seconds: law.seconds, successors };
            review.validate(count).ok().map(|()| (review, law.requests))
        };
        // The law of a cycle at `at` that is worst under `solution`'s values
        // among the joint laws of its acceptance and its rows (final design
        // §6/§7, local partial identification: inf over the support of the
        // advantage, `ReferenceCycle::worst`). With the values fixed the
        // comparison is linear in the allocation: each row's accepted law
        // and a rejection are valued by (P g, R + P b − g τ) at `at`.
        let worst_law = |cycle: &ReferenceCycle, at: usize, solution: &Solution, work: &mut dyn SolverWork|
            -> Result<Option<(ReviewLaw, f64)>>
        {
            let rows = cycle.rows.len();
            work.charge(rows.saturating_mul(cycle.rows.first().map_or(0, |row| row.reach.len()) + 4))?;
            let mut accepted = Vec::with_capacity(rows);
            for row in 0..rows {
                let mut unit = vec![0.0; rows];
                unit[row] = 1.0;
                let one = CycleAllocation { accepted: unit, rejected: 0.0, rejected_seconds: 0.0 };
                let Some((law, _)) = cycle_law(cycle, &one, at) else { return Ok(None) };
                accepted.push((law.expected_gain(solution), law.score(at, solution)));
            }
            let rejected = (solution.gain[at], solution.bias[at] - request_weight);
            let per_second = holding[at] - capital_weight * cycle.rejection.margin - solution.gain[at];
            let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
            let tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
            let allocation = cycle.worst(&accepted, rejected, per_second, tolerance, work)?;
            Ok(cycle_law(cycle, &allocation, at))
        };
        // A fixed policy of cycles valued at its worst joint laws: the
        // allocation of each state against the policy's own values, until
        // no state's allocation lowers its (P g, R + P b − g τ) beyond the
        // evaluation's errors (policy iteration of the minimizing side over
        // its finitely many greedy allocations). `from` seeds the first
        // allocation.
        let robust = |cycles: &[Option<&ReferenceCycle>], from: &Solution, work: &mut dyn SolverWork|
            -> std::result::Result<(Solution, Vec<Option<(ReviewLaw, f64)>>), SmdpFailure>
        {
            let mut solution = from.clone();
            let mut laws: Vec<Option<(ReviewLaw, f64)>> = vec![None; count];
            for round in 0..=count.saturating_add(2) {
                let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
                let gain_tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
                let tolerance = solution.residual + solution.forward_error;
                let mut changed = false;
                for at in 0..count {
                    let Some(cycle) = cycles[at] else { continue };
                    let candidate = worst_law(cycle, at, &solution, work)?
                        .ok_or_else(|| SmdpFailure::from(String::from("SMDP policy quote left the lattice")))?;
                    let lower = match &laws[at] {
                        None => true,
                        Some((current, _)) => {
                            let (gain, current_gain) = (candidate.0.expected_gain(&solution), current.expected_gain(&solution));
                            gain < current_gain - gain_tolerance
                                || (gain <= current_gain + gain_tolerance
                                    && candidate.0.score(at, &solution) < current.score(at, &solution) - tolerance)
                        }
                    };
                    if lower {
                        laws[at] = Some(candidate);
                        changed = true;
                    }
                }
                if !changed && round > 0 {
                    return Ok((solution, laws));
                }
                let chosen: Vec<&ReviewLaw> = (0..count).map(|at| laws[at].as_ref().map_or(&waits[at], |law| &law.0)).collect();
                solution = super::smdp::evaluate(&chosen, anchor, work)?;
            }
            Err(SmdpFailure::from(String::from("Unknown: the worst joint laws of the reference policy did not settle")))
        };
        let wait_solution = super::smdp::evaluate(&waits.iter().collect::<Vec<_>>(), anchor, work)?;
        let geometry_of = |quote: &ReferenceQuote| QuoteGeometry { side: quote.side, price_ticks: quote.price_ticks, lots: quote.lots };
        let mut budget_stops: Vec<String> = Vec::new();
        let (mut scan_complete, mut refused, mut first_refusal) = (true, 0usize, None::<String>);
        let mut quotes: Vec<(Arc<ReferenceCycle>, ReferenceQuote)> = Vec::new();
        let mut rounds = 0usize;
        let mut stopped = SolveStop::EvaluatedOnly;
        let mut warm_started = 0usize;
        // Per state: the published law (None: Wait), and the runner-up's
        // geometry and law at this cut when it was compared or valued.
        let mut published_laws: Vec<Option<ReviewLaw>> = vec![None; count];
        let mut published_requests: Vec<f64> = vec![0.0; count];
        // The runner-up of each state: its geometry, its cycle (None:
        // Wait) and whether the published action led it on the gain; its law
        // is the worst under the published policy's own values.
        let mut runner_cycles: Vec<Option<(Option<QuoteGeometry>, Option<Arc<ReferenceCycle>>, bool)>> = vec![None; count];
        // The values the published quotes are first allocated against.
        let mut seed = wait_solution.clone();
        let (mut materialized, mut failed, mut first_failure) = (0usize, 0usize, None::<String>);
        let mut materialization_by_budget = false;
        // The live decision's reads below its clock: the published queue
        // law's window (`QueueServiceLaw::read_window_seconds`) whatever
        // quotes the policy holds, and at least a Wait's review.
        let mut window = waits.iter().map(|wait| wait.seconds).fold(read_window, f64::max);
        let mut improved_gain = None;
        let mut order: Vec<usize> = (0..count).collect();
        order.sort_by_key(|&at| self.states[at].lots.unsigned_abs());
        if improve {
            // A quote's cycle (fills, duration, order rewards) does not depend
            // on the inventory it is posted from; the holding reward, the
            // lattice and each added lot's margin do. Scan the quotes once,
            // at zero inventory, within the scan stage; `cycle_law` places
            // them at every state, and a chosen quote is valued again at its
            // own state. The scan stops at the end of its stage or when the
            // solve's resources stop it, with the quotes it has.
            let scan_end = plan.begin("quote scan")?;
            let mut offset = Some(0);
            while let Some(position) = offset {
                if scan_end.is_some_and(|end| std::time::Instant::now() >= end) {
                    scan_complete = false;
                    break;
                }
                let (choices, next) = match scan(self.states[anchor].lots, None, position, work) {
                    Ok(scanned) => scanned,
                    Err(reason) if solver_resource_exhausted(&reason) => {
                        scan_complete = false;
                        first_refusal.get_or_insert(reason);
                        break;
                    }
                    Err(reason) => return Err(reason),
                };
                if next.is_some_and(|next| next <= position) {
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
            if !scan_complete {
                budget_stops.push("quote scan".into());
            }
            eprintln!("inventory SMDP scan: {} quote cycles, refused {refused} {first_refusal:?}, complete {scan_complete}, {} ms",
                quotes.len(), started.elapsed().as_millis());
            // `policy[at]` is None for Wait or the scanned quote; a policy is
            // valued at its worst joint laws (`robust`).
            let evaluate_policy = |policy: &[Option<usize>], from: &Solution, work: &mut dyn SolverWork|
                -> std::result::Result<(Solution, Vec<Option<(ReviewLaw, f64)>>), SmdpFailure>
            {
                let cycles: Vec<Option<&ReferenceCycle>> = policy.iter().map(|choice| choice.map(|k| &*quotes[k].0)).collect();
                robust(&cycles, from, work)
            };
            // Improvement stops at the end of its stage, checked at every
            // state of a round: a round that cannot finish is dropped and
            // the last evaluated policy is the one published (§9).
            let solve_end = plan.begin("policy improvement")?;
            let mut legality: Vec<Option<bool>> = Vec::new();
            let mut policy: Vec<Option<usize>> = vec![None; count];
            stopped = SolveStop::NoStateImproves;
            match reserve_solver_items::<Option<bool>>(work, count.saturating_mul(quotes.len())) {
                Ok(()) => legality = vec![None; count.saturating_mul(quotes.len())],
                Err(reason) if solver_resource_exhausted(&reason) => stopped = SolveStop::Resources { reason },
                Err(reason) => return Err(reason),
            }
            let legality_ready = legality.len() == count.saturating_mul(quotes.len());
            // Whether quote `k` is legal at state `at`, judged once.
            let mut legal_at = |legality: &mut Vec<Option<bool>>, at: usize, k: usize, work: &mut dyn SolverWork| -> Result<bool> {
                let slot = at * quotes.len() + k;
                if legality[slot].is_none() {
                    legality[slot] = Some(legal(self.states[at].lots, &quotes[k].1, work)?);
                }
                Ok(legality[slot] == Some(true))
            };
            // The source policy where its quotes are legal here.
            if let Some(start) = start.filter(|_| legality_ready) {
                for at in 0..count {
                    let Some(geometry) = start.policy[at] else { continue };
                    let Some(k) = quotes.iter().position(|(_, quote)| geometry_of(quote) == geometry) else { continue };
                    match legal_at(&mut legality, at, k, work) {
                        Ok(true) if matches!(worst_law(&quotes[k].0, at, &wait_solution, work), Ok(Some(_))) => {
                            policy[at] = Some(k);
                            warm_started += 1;
                        }
                        Ok(_) => {}
                        Err(reason) if solver_resource_exhausted(&reason) => {
                            stopped = SolveStop::Resources { reason };
                            break;
                        }
                        Err(reason) => return Err(reason),
                    }
                }
            }
            let (mut solution, mut policy_laws) = match evaluate_policy(&policy, &wait_solution, work) {
                Ok(evaluated) => evaluated,
                // A source policy without an evaluation here starts at Wait.
                Err(_) if warm_started > 0 => {
                    policy = vec![None; count];
                    warm_started = 0;
                    evaluate_policy(&policy, &wait_solution, work)?
                }
                Err(failure) => return Err(failure.into()),
            };
            // Per state, from the last complete round: the runner-up's choice
            // and whether the published one led it on the gain.
            let mut runners: Vec<Option<(Option<usize>, bool)>> = vec![None; count];
            let out_of_time = || solve_end.is_some_and(|end| std::time::Instant::now() >= end);
            'improve: while legality_ready && !quotes.is_empty() && matches!(stopped, SolveStop::NoStateImproves) {
                if rounds >= count {
                    stopped = SolveStop::RoundBudget;
                    break;
                }
                if out_of_time() {
                    stopped = SolveStop::TimeBudget { round: rounds + 1 };
                    break;
                }
                let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
                let gain_tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
                let tolerance = solution.residual + solution.forward_error;
                // (P_a g, R_a + P_a b − g_i τ_a) of an action at state `at`.
                let totals = |law: &ReviewLaw, at: usize| (law.expected_gain(&solution), law.score(at, &solution));
                let ahead = |candidate: (f64, f64), best: (f64, f64)| candidate.0 > best.0 + gain_tolerance
                    || (candidate.0 >= best.0 - gain_tolerance && candidate.1 > best.1);
                let mut next = policy.clone();
                let mut round_runners = vec![None; count];
                for at in 0..count {
                    if out_of_time() {
                        stopped = SolveStop::TimeBudget { round: rounds + 1 };
                        break 'improve;
                    }
                    if let Err(reason) = work.charge(quotes.len() + 1) {
                        if !solver_resource_exhausted(&reason) {
                            return Err(reason);
                        }
                        stopped = SolveStop::Resources { reason };
                        break 'improve;
                    }
                    let incumbent = totals(policy_laws[at].as_ref().map_or(&waits[at], |law| &law.0), at);
                    // Only the quotes legal at this inventory are its actions
                    // (§9: the legal domain, fills and command laws are
                    // checked per target state), each judged once.
                    let mut ranked: Vec<(Option<usize>, (f64, f64))> = vec![(None, totals(&waits[at], at))];
                    for k in 0..quotes.len() {
                        match legal_at(&mut legality, at, k, work) {
                            Ok(true) => match worst_law(&quotes[k].0, at, &solution, work) {
                                Ok(Some((law, _))) => ranked.push((Some(k), totals(&law, at))),
                                Ok(None) => {}
                                Err(reason) if solver_resource_exhausted(&reason) => {
                                    stopped = SolveStop::Resources { reason };
                                    break 'improve;
                                }
                                // A quote without a joint law here is not an
                                // action of this state (`Unknown`), the others are.
                                Err(_) => {}
                            },
                            Ok(false) => {}
                            Err(reason) if solver_resource_exhausted(&reason) => {
                                stopped = SolveStop::Resources { reason };
                                break 'improve;
                            }
                            Err(reason) => return Err(reason),
                        }
                    }
                    // The best and the second best by the same comparison.
                    let mut best = (policy[at], incumbent);
                    let mut second: Option<(Option<usize>, (f64, f64))> = None;
                    for &(choice, candidate) in &ranked {
                        if choice == best.0 {
                            continue;
                        }
                        if ahead(candidate, best.1) {
                            second = Some(best);
                            best = (choice, candidate);
                        } else if second.is_none_or(|(_, runner)| ahead(candidate, runner)) {
                            second = Some((choice, candidate));
                        }
                    }
                    let improves = best.1.0 > incumbent.0 + gain_tolerance
                        || (best.1.0 >= incumbent.0 - gain_tolerance && best.1.1 > incumbent.1 + tolerance);
                    if best.0 != policy[at] && improves {
                        next[at] = best.0;
                    }
                    round_runners[at] = second.map(|(choice, runner)| (choice, best.1.0 > runner.0 + gain_tolerance))
                        .filter(|_| next[at] == best.0);
                }
                runners = round_runners;
                if next == policy {
                    break;
                }
                match evaluate_policy(&next, &solution, work) {
                    Ok((evaluated, laws)) => {
                        policy = next;
                        solution = evaluated;
                        policy_laws = laws;
                        rounds += 1;
                    }
                    // The step has no evaluation: the last evaluated policy
                    // stands, and the runner-ups of the dropped round with it
                    // are not the policy's.
                    Err(failure) => {
                        runners = vec![None; count];
                        stopped = match failure {
                            SmdpFailure::IllConditioned { condition } => SolveStop::IllConditioned { condition },
                            SmdpFailure::Resources(reason) => SolveStop::Resources { reason },
                            SmdpFailure::Invalid(reason) => SolveStop::StepUnevaluable { reason },
                        };
                        break;
                    }
                }
            }
            if matches!(stopped, SolveStop::NoStateImproves) && (refused > 0 || !scan_complete) {
                stopped = SolveStop::UnresolvedQuotes;
            }
            if stopped.by_budget() {
                budget_stops.push("policy improvement".into());
            }
            improved_gain = Some(solution.gain[anchor]);
            seed = solution.clone();
            eprintln!("inventory SMDP: {rounds} rounds from {warm_started} warm-started states (stopped: {stopped:?}), {} closed classes, gain at 0 {:.6}/s, residual {:.3e}, gain residual {:.3e}, κ₁ {:.3e}, quotes {}, {} ms",
                solution.anchors.len(), solution.gain[anchor], solution.residual, solution.gain_residual, solution.condition,
                policy.iter().flatten().count(), started.elapsed().as_millis());
            // Materialize the chosen quotes on their own states, nearest zero
            // inventory first, then the runner-ups of those states, within
            // the materialization stage. A state that is not reached, or
            // whose quote has no cycle there, waits; a runner-up not valued
            // leaves its state's ordering unchecked.
            let materialize_end = plan.begin(stages[0])?;
            for &at in &order {
                if materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                    first_failure.get_or_insert_with(|| "materialization time budget".into());
                    materialization_by_budget = true;
                    break;
                }
                let Some(k) = policy[at] else { continue };
                match own_cycle(&mut scan, &mut legal, self.states[at].lots, &geometry_of(&quotes[k].1), work) {
                    Ok(Some(quote)) => {
                        let valued = match quote.cycle.as_ref() {
                            Some(cycle) => worst_law(cycle, at, &solution, work),
                            None => Ok(None),
                        };
                        match valued {
                            Ok(Some(_)) => {}
                            Err(reason) if solver_resource_exhausted(&reason) => {
                                first_failure.get_or_insert(reason);
                                materialization_by_budget = true;
                                break;
                            }
                            Ok(None) | Err(_) => {
                                failed += 1;
                                continue;
                            }
                        }
                        window = window.max(quote.cycle.as_ref().map_or(0.0, |cycle| cycle.window_seconds));
                        materialized += 1;
                        self.states[at].reference_action = Some(quote);
                    }
                    Ok(None) => {
                        failed += 1;
                        first_failure.get_or_insert_with(|| "selected reference quote has no cycle at its own inventory".into());
                    }
                    Err(reason) if solver_resource_exhausted(&reason) => {
                        first_failure.get_or_insert(reason);
                        materialization_by_budget = true;
                        break;
                    }
                    Err(reason) => {
                        failed += 1;
                        first_failure.get_or_insert(reason);
                    }
                }
            }
            for &at in &order {
                if materialization_by_budget || materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                    break;
                }
                // Only where the published action is the one compared.
                if self.states[at].reference_action.is_none() != policy[at].is_none() {
                    continue;
                }
                let Some((choice, by_gain)) = runners[at] else { continue };
                runner_cycles[at] = match choice {
                    None => Some((None, None, by_gain)),
                    Some(k) => match own_cycle(&mut scan, &mut legal, self.states[at].lots, &geometry_of(&quotes[k].1), work) {
                        Ok(quote) => quote.and_then(|quote| quote.cycle.clone())
                            .map(|cycle| (Some(geometry_of(&quotes[k].1)), Some(cycle), by_gain)),
                        Err(reason) if solver_resource_exhausted(&reason) => break,
                        Err(_) => None,
                    },
                };
            }
        } else {
            // The source policy, each quote valued again at its own state
            // under this cut's laws, and its runner-ups.
            let start = start.ok_or("an evaluation of the published policy needs its source reference")?;
            let evaluation_end = plan.begin(stages[0])?;
            for &at in &order {
                if evaluation_end.is_some_and(|end| std::time::Instant::now() >= end) {
                    first_failure.get_or_insert_with(|| "evaluation time budget".into());
                    materialization_by_budget = true;
                    break;
                }
                let lots = self.states[at].lots;
                if let Some(geometry) = start.policy[at] {
                    warm_started += 1;
                    match own_cycle(&mut scan, &mut legal, lots, &geometry, work) {
                        Ok(Some(quote)) => match quote.cycle.as_ref().map(|cycle| worst_law(cycle, at, &wait_solution, work)) {
                            Some(Err(reason)) if solver_resource_exhausted(&reason) => {
                                first_failure.get_or_insert(reason);
                                materialization_by_budget = true;
                                break;
                            }
                            Some(Ok(Some(_))) => {
                                window = window.max(quote.cycle.as_ref().map_or(0.0, |cycle| cycle.window_seconds));
                                materialized += 1;
                                self.states[at].reference_action = Some(quote);
                            }
                            _ => {
                                failed += 1;
                                first_failure.get_or_insert_with(|| "a published quote's cycle leaves the lattice at its own inventory".into());
                            }
                        },
                        Ok(None) => {
                            failed += 1;
                            first_failure.get_or_insert_with(|| "a published quote is no longer legal or valued at its own inventory".into());
                        }
                        Err(reason) if solver_resource_exhausted(&reason) => {
                            first_failure.get_or_insert(reason);
                            materialization_by_budget = true;
                            break;
                        }
                        Err(reason) => {
                            failed += 1;
                            first_failure.get_or_insert(reason);
                        }
                    }
                }
                // The runner-up is valued where the published action stands.
                if self.states[at].reference_action.is_some() != start.policy[at].is_some() {
                    continue;
                }
                let Some(runner) = &start.choices[at].runner_up else { continue };
                runner_cycles[at] = match runner.geometry {
                    None => Some((None, None, runner.by_gain)),
                    Some(geometry) => match own_cycle(&mut scan, &mut legal, lots, &geometry, work) {
                        Ok(quote) => quote.and_then(|quote| quote.cycle.clone())
                            .map(|cycle| (Some(geometry), Some(cycle), runner.by_gain)),
                        Err(reason) if solver_resource_exhausted(&reason) => {
                            materialization_by_budget = true;
                            break;
                        }
                        Err(_) => None,
                    },
                };
            }
        }
        if materialization_by_budget {
            budget_stops.push(stages[0].into());
        }
        eprintln!("inventory SMDP {}: {materialized} quotes valued at their own inventory, failed {failed} {first_failure:?}, {} ms",
            stages[0], started.elapsed().as_millis());
        // Finite-calendar values of the policy actually published, with its
        // own gain and bias as the long-run reference. A quote whose total
        // advantage over waiting at the current clock is not positive under
        // these values goes back to Wait, and the published policy is
        // evaluated again: the published policy and its values are one.
        let now = remaining.upper;
        let evaluate = |policy: &Self, published_laws: &[Option<ReviewLaw>], deadline: Option<std::time::Instant>, work: &mut dyn SolverWork| {
            let published: Vec<&ReviewLaw> = (0..count)
                .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
            let reference = super::smdp::evaluate(&published, anchor, work)?;
            eprintln!("inventory SMDP published policy: {} closed classes, gain at 0 {:.6}/s (improved {improved_gain:?}/s), residual {:.3e}, forward error {:.3e}, κ₁ {:.3e}",
                reference.anchors.len(), reference.gain[anchor], reference.residual, reference.forward_error, reference.condition);
            let (values, at_now, slope, stopped) = policy.finite_horizon_values(
                horizon, now, remaining.lower, window, &published, &reference, constraints, deadline, work,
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
        // The published quotes at their worst joint laws under the published
        // policy's own values (`robust`), with their expected requests.
        let joint = |policy: &Self, seed: &Solution, work: &mut dyn SolverWork| -> Result<(Vec<Option<ReviewLaw>>, Vec<f64>)> {
            let cycles: Vec<Option<&ReferenceCycle>> = policy.states.iter()
                .map(|state| state.reference_action.as_ref().and_then(|quote| quote.cycle.as_deref())).collect();
            let (_, laws) = robust(&cycles, seed, work)?;
            let requests = laws.iter().map(|law| law.as_ref().map_or(0.0, |law| law.1)).collect();
            Ok((laws.into_iter().map(|law| law.map(|law| law.0)).collect(), requests))
        };
        (published_laws, published_requests) = joint(&self, &seed, work)?;
        let (mut values, at_now, slope, mut reference, mut values_stopped) =
            evaluate(&self, &published_laws, plan.begin(stages[1])?, work)?;
        let mut advantage = advantages(&published_laws, &at_now, &slope);
        let reverted: Vec<usize> = (0..count).filter(|&at| advantage[at].is_some_and(|advantage| !(advantage > 0.0))).collect();
        if !reverted.is_empty() {
            // One judgement, one re-evaluation: the quotes without a
            // positive total advantage wait, and the policy that is left is
            // the one valued and published. Their runner-ups were not the
            // runner-ups of Wait.
            for &at in &reverted {
                self.states[at].reference_action = None;
                runner_cycles[at] = None;
            }
            eprintln!("inventory SMDP: {} quotes without a positive finite-horizon advantage wait instead", reverted.len());
            (published_laws, published_requests) = joint(&self, &reference, work)?;
            let (again, at_now, slope, again_reference, again_stopped) =
                evaluate(&self, &published_laws, plan.begin(stages[2])?, work)?;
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
        if values_stopped.is_some() {
            budget_stops.push("calendar values".into());
        }
        // The runner-ups at their worst joint laws under the published
        // policy's values.
        let mut runner_laws: Vec<Option<(Option<QuoteGeometry>, ReviewLaw, bool)>> = Vec::with_capacity(count);
        for (at, runner) in runner_cycles.into_iter().enumerate() {
            runner_laws.push(match runner {
                Some((geometry, None, by_gain)) => Some((geometry, waits[at].clone(), by_gain)),
                Some((geometry, Some(cycle), by_gain)) => match worst_law(&cycle, at, &reference, work) {
                    Ok(Some((law, _))) => Some((geometry, law, by_gain)),
                    Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
                    Ok(None) | Err(_) => None,
                },
                None => None,
            });
        }
        // The published choices, their projection errors and orderings, all
        // under the published policy's own evaluation (totals in USDC).
        let published: Vec<&ReviewLaw> = (0..count)
            .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
        let numerical = reference.residual + reference.forward_error;
        let gain_scale = reference.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
        let gain_tolerance = reference.gain_residual + f64::EPSILON * gain_scale;
        work.charge(count.saturating_mul(4))?;
        let mut choices = Vec::with_capacity(count);
        let reference_error = vec![reference.forward_error; count];
        let (mut proven, mut unproven, mut largest_projection) = (0usize, Vec::new(), 0.0_f64);
        for at in 0..count {
            let law = published[at];
            let score = law.score(at, &reference);
            let published_geometry = self.states[at].reference_action.as_ref().map(&geometry_of);
            // The source's choice at this state, where its action (a quote
            // or Wait) is the published one: the change of the action's
            // total between the source's laws and this cut's, its measured
            // drift.
            let source = start.filter(|start| start.policy[at] == published_geometry).map(|start| &start.choices[at]);
            let projection = source.map(|source| (score - source.law.score(at, &reference)).abs());
            if let Some(projection) = projection {
                largest_projection = largest_projection.max(projection);
            }
            let runner_up = runner_laws[at].take().map(|(geometry, runner_law, by_gain)| {
                let runner_score = runner_law.score(at, &reference);
                RunnerUp { geometry, margin: score - runner_score, by_gain, law: runner_law }
            });
            if let Some(start) = start.filter(|_| !improve) {
                // Every state of the evaluated policy is checked, Wait ones
                // too. A source quote that is no longer legal or valued here,
                // or that went back to Wait, is where the source's ordering
                // no longer stands: improvement has value there. Otherwise
                // the published action must lead its runner-up by more than
                // both actions' numerical errors and measured drifts; a
                // state whose source compared no other action has nothing to
                // order.
                let source_runner = start.choices[at].runner_up.as_ref();
                let holds = if start.policy[at].is_some() && published_geometry.is_none() {
                    false
                } else {
                    match (source_runner, &runner_up, projection) {
                        (None, _, _) => true,
                        (Some(then), Some(runner), Some(projection)) if then.geometry == runner.geometry => {
                            let runner_projection = (score - runner.margin - then.law.score(at, &reference)).abs();
                            largest_projection = largest_projection.max(runner_projection);
                            if runner.by_gain {
                                law.expected_gain(&reference) - runner.law.expected_gain(&reference) > 2.0 * gain_tolerance
                            } else {
                                runner.margin > (numerical + projection) + (numerical + runner_projection)
                            }
                        }
                        _ => false,
                    }
                };
                if holds {
                    proven += 1;
                } else {
                    unproven.push(self.states[at].lots);
                }
            }
            choices.push(ReferenceChoice { law: law.clone(), runner_up });
        }
        values.reference_error = reference_error;
        let ordering = (!improve).then(|| OrderingCheck { proven, unproven, largest_projection_error: largest_projection });
        // The opportunity law of the published policy (`OpportunityLaw`).
        plan.begin(stages[3])?;
        let shares = super::smdp::stationary(&published, &reference, work)?;
        work.charge(count.saturating_mul(reference.anchors.len().max(1)))?;
        let mut opportunities = OpportunityLaw { first_lots: first, classes: Vec::new(), reach: vec![Vec::new(); count] };
        for class in 0..reference.anchors.len() {
            let members = (0..count).filter(|&at| reference.class[at] == Some(class));
            let (mut requests, mut seconds) = (0.0, 0.0);
            let mut class_advantages = Vec::new();
            for at in members {
                seconds += shares[at] * published[at].seconds;
                let Some(law) = &published_laws[at] else { continue };
                let cycle_requests = published_requests[at];
                // The cycle's total against waiting through the same time.
                let advantage = law.reward + law.expected_successor(&reference.bias) - reference.bias[at] - holding[at] * law.seconds;
                requests += shares[at] * cycle_requests;
                class_advantages.push((shares[at] * cycle_requests, advantage / cycle_requests));
            }
            if !(requests > 0.0 && seconds > 0.0) {
                continue;
            }
            for (share, _) in &mut class_advantages {
                *share /= requests;
            }
            // Absorption into this class from every state.
            let indicator: Vec<f64> = (0..reference.anchors.len()).map(|other| f64::from(u8::from(other == class))).collect();
            let reach = super::smdp::harmonic(&published, &reference, &indicator, work)?;
            for (at, reach) in reach.into_iter().enumerate() {
                opportunities.reach[at].push(reach.clamp(0.0, 1.0));
            }
            opportunities.classes.push(OpportunityClass { requests_per_second: requests / seconds, advantages: class_advantages });
        }
        opportunities.validate(count)?;
        eprintln!("inventory SMDP opportunity law: {} quoting classes, requests per second {:?}; ordering {ordering:?}",
            opportunities.classes.len(), opportunities.classes.iter().map(|class| class.requests_per_second).collect::<Vec<_>>());
        let report = ReferenceSolveReport {
            budget_stops,
            scan_complete,
            scanned_quotes: quotes.len(),
            refused_quotes: refused,
            warm_started_states: warm_started,
            improvement_rounds: rounds,
            improvement_stopped: stopped,
            materialized,
            materialize_failed: failed,
            classes: reference.anchors.len(),
            residual: reference.residual,
            gain_residual: reference.gain_residual,
            forward_error: reference.forward_error,
            condition: reference.condition,
            ordering,
            evaluation_failed: None,
            materialization_stopped: first_failure,
            values_stopped,
            queue_law_unavailable: None,
        };
        Ok((self, values, opportunities, report, choices))
    }
}

/// The quote of `geometry` at inventory `lots`, valued at its own state
/// (`scan` with the quote selected), when it is legal there; None when it is
/// not legal or has no cycle there.
fn own_cycle<S, L>(scan: &mut S, legal: &mut L, lots: i64, geometry: &QuoteGeometry, work: &mut dyn SolverWork) -> Result<Option<ReferenceQuote>>
where
    S: FnMut(i64, Option<&ReferenceQuote>, usize, &mut dyn SolverWork) -> Result<(Vec<ReferenceQuote>, Option<usize>)>,
    L: FnMut(i64, &ReferenceQuote, &mut dyn SolverWork) -> Result<bool>,
{
    let quote = ReferenceQuote {
        inventory_lots: lots, side: geometry.side, price_ticks: geometry.price_ticks, lots: geometry.lots,
        advantage: 0.0, cycle: None,
    };
    if !legal(lots, &quote, work)? {
        return Ok(None);
    }
    match scan(lots, Some(&quote), 0, work)? {
        (mut rows, None) if rows.len() == 1 => {
            let row = rows.pop().filter(|row| row.cycle.is_some() && row.inventory_lots == lots);
            Ok(row)
        }
        _ => Ok(None),
    }
}
