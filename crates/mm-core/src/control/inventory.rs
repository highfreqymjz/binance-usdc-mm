use super::interval::{exact_signed_unit_atoms_sum_to_zero, Interval};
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

/// CPU time the calling thread has consumed (`CLOCK_THREAD_CPUTIME_ID`):
/// what a stage of a solve needed, apart from the time it waited for the
/// host or for the foreground (R3 §16.3, CPU and steal measured apart).
/// `None` where the platform has no per-thread CPU clock.
pub fn thread_cpu_ns() -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: `time` is a valid out-pointer for the duration of the call.
        let time = unsafe {
            let mut time: libc::timespec = std::mem::zeroed();
            (libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) == 0).then_some(time)
        }?;
        u64::try_from(time.tv_sec).ok()?.checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(time.tv_nsec).ok()?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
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
    // The calendar adds where it ran out (`calendar::Progressed`).
    reason.starts_with("inventory solver budget exhausted")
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
    rounding_point(value.maker_notional)?;
    let [requests, capital] = value.resources.map(rounding_point);
    constraints.score_point(
        rounding_point(value.profit)?,
        rounding_point(value.running_risk)?,
        [requests?, capital?],
    ).ok()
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
    /// Numerical enclosure of the no-order score rate used as continuous
    /// holding flow by the finite-horizon calendar. Missing when the
    /// review's conditional row moments cannot be enclosed strictly.
    pub(crate) wait_rate_bounds: Option<Interval>,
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
    pub cash: crate::facts::SettlementCash,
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
    /// Potential subtracted from disposal to match the calendar reward.
    pub arriving_potential_money: Interval,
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
    /// Exact terminal disposal vectors, including any Funding settlement at
    /// the operating end. These support signed reads at zero remaining time
    /// without a calendar certificate.
    terminal_values: Vec<ValueVector>,
    /// Per segment between adjacent nodes, the bound on every state's value
    /// beyond the hull of its two node scores inside it: the numerical error
    /// of the recursion (chord, affine extension, carried from earlier
    /// segments).
    errors: Vec<Vec<f64>>,
    /// Per segment and state, the bound on the state's own value error at
    /// any time inside it, its nodes included (`calendar::CalendarOutput::
    /// segment_errors`): the part of `errors` that is not the computed
    /// values' distance from their chord.
    segment_errors: Vec<Vec<f64>>,
    /// Per segment and adjacent pair (n, n + 1), the computed difference
    /// beyond the chord of its two node differences inside the segment
    /// (`calendar::CalendarOutput::pair_bands`): a difference's band, not
    /// the sum of its two values' bands.
    pair_bands: Vec<Vec<f64>>,
    /// Per node and state, the bound on the error of that state's value
    /// there (`calendar::calendar_values`): its cycle read between truncation
    /// nodes, its ends booked at their cells' right ends, the values it reads
    /// with their own errors, the truncation law's own error, and an affine
    /// extension's range (zero at the terminal node, which is exact).
    value_errors: Vec<Vec<f64>>,
    /// A local, in-memory certificate for each time segment and adjacent
    /// inventory pair. `None` means that pair has no strict bound. It is
    /// omitted from snapshots and cannot be inherited across publications.
    #[serde(skip)]
    strict_step_errors: Vec<Vec<Option<f64>>>,
    /// Strict analytical holding rates for fixed Wait states. Keep them in
    /// the published payload so replay and live cuts read the same bounds.
    strict_wait_rates: Vec<Option<Interval>>,
    /// Per adjacent pair (n, n + 1) of the lattice, the far part of the
    /// error of their difference at one time (`calendar::CalendarOutput::
    /// residuals`, `smdp::difference_bounds`): not in `value_errors`'
    /// differences, added to each pair's (`point_strip`). Absent when the
    /// fixed-policy bound does not cover the pair.
    relative: Vec<Option<f64>>,
    /// Per state, the far part's common rate |γ| and spread (`far_error`):
    /// a value's own error at t seconds left adds |γ| t + spread; a
    /// difference of two states at one time does not (`relative`).
    common_rate: Vec<Option<f64>>,
    common_spread: Vec<Option<f64>>,
    /// The statistical part of the whole cycles' local residuals (R3 §4,
    /// §11: the answer laws' resolution, `calendar::Evaluated::
    /// statistical`): the largest per cycle evaluation and its mean over
    /// them. A prediction error of the identified model, not a numerical
    /// one: in no error of these values, published apart.
    statistical_residual: (f64, f64),
    /// Per node, the Funding cash per long lot settled exactly there (zero
    /// elsewhere): the node's scores include it, so V just below the node
    /// (less time left: the settlement has passed) is its score less this
    /// cash on the state's lots.
    settlements: Vec<Vec<f64>>,
    /// The least remaining time, seconds, of a clock these values serve:
    /// the nodes cover the live decision's reads below every clock down to
    /// this one (`finite_horizon_values`), and no further.
    clock_floor: f64,
    /// Per state, the numerical error of its value that the calendar
    /// recursion does not carry (#407 K5, final design §9), as a total (USDC
    /// score, never per second): the forward error of the published
    /// policy's long-run reference (g, b), whose bias the affine regime
    /// extends. `PointValueStrip` counts it once per state, beside the band
    /// and the value errors. The drift of an action's total between two cuts is
    /// not an error of these values (they are computed under this cut's
    /// laws) and is not here (`OrderingCheck`).
    reference_error: Vec<f64>,
    /// Set when the values were published far from every boundary
    /// (`FarValues`): without each closed class's finite-horizon constant.
    #[serde(deserialize_with = "Option::deserialize")]
    far: Option<FarValues>,
    /// Near a boundary, when the recursion started at the settlement below
    /// the read window (`FarParts::start`): per state, the closed class of
    /// quotes whose constant d∞ its values lack (one constant common to
    /// the class, carried unchanged by the recursion), None where nothing
    /// is lacking. A difference is known between two states that lack
    /// nothing, or two that lack one class's constant (it cancels).
    #[serde(deserialize_with = "Option::deserialize")]
    unknown_constants: Option<Vec<Option<usize>>>,
    #[serde(skip)]
    reads: InventoryReadCache,
}

/// Derived from the serialized calendar. Its presence is not part of the
/// publication identity. A recovered snapshot prepares it at validation.
#[derive(Debug, Clone, Default)]
struct InventoryReadCache(std::sync::OnceLock<Arc<InventoryReads>>);

impl PartialEq for InventoryReadCache {
    fn eq(&self, _: &Self) -> bool { true }
}

#[derive(Debug)]
struct InventoryReads {
    /// Node-major adjacent differences, including each node's left limit.
    differences: Vec<[f64; 2]>,
    /// Node-major inventory curvatures, including the pre-settlement limits.
    curvatures: Vec<[f64; 2]>,
    cross: Vec<bool>,
    /// A compact segment tree over time, with one entry per adjacent pair
    /// in each tree node. Children of [lo, hi) start at index + 1 and
    /// index + 2 * (mid - lo) in the tree's preorder layout.
    time_errors: Vec<TimeError>,
    hull_nodes: Vec<usize>,
    leaves: Vec<usize>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TimeError {
    band: f64,
    own: f64,
    largest: f64,
    /// Upper and lower hulls of the node differences in (lo, hi], with
    /// Funding left limits. A query's chord can have any slope.
    hull: [usize; 3],
}

impl InventoryReads {
    fn new(values: &InventoryValues, work: &mut dyn SolverWork) -> Result<Self> {
        let pairs = values.lots.len().saturating_sub(1);
        let nodes = values.nodes.len();
        let segments = nodes.saturating_sub(1);
        let cells = nodes.saturating_mul(pairs);
        let tree = segments.saturating_mul(2).saturating_sub(1).saturating_mul(pairs);
        let depth = usize::BITS - segments.saturating_sub(1).leading_zeros() + 1;
        let hull = segments.saturating_mul(pairs).saturating_mul(2 * depth as usize);
        reserve_solver_buffers(work, &[
            (cells, std::mem::size_of::<[f64; 2]>()),
            (nodes.saturating_mul(pairs.saturating_sub(1)), std::mem::size_of::<[f64; 2]>()),
            (tree, std::mem::size_of::<TimeError>()),
            (hull, std::mem::size_of::<usize>()),
            (segments, std::mem::size_of::<usize>()),
            (pairs, 1),
        ])?;
        work.charge(cells)?;
        let mut reads = Self {
            differences: Self::buffer(cells)?,
            curvatures: Self::buffer(nodes * pairs.saturating_sub(1))?,
            cross: (0..pairs).map(|pair| !values.comparable(pair, pair + 1)).collect(),
            time_errors: Self::buffer(tree)?,
            hull_nodes: Self::buffer(hull)?,
            leaves: Self::buffer(segments)?,
        };
        reads.time_errors.resize(tree, TimeError::default());
        reads.leaves.resize(segments, 0);
        for (scores, cash) in values.scores.iter().zip(&values.settlements) {
            let from = reads.differences.len();
            for (adjacent, cash) in scores.windows(2).zip(cash.windows(2)) {
                let difference = adjacent[1] - adjacent[0];
                reads.differences.push([difference, difference - (cash[1] - cash[0])]);
            }
            reads.curvatures.extend(reads.differences[from..].windows(2)
                .map(|pair| [pair[0][0] - pair[1][0], pair[0][1] - pair[1][1]]));
        }
        if reads.differences.iter().chain(&reads.curvatures).flatten().any(|score| !score.is_finite()) {
            return Err("Unknown: inventory value differences are not finite".into());
        }
        if pairs > 0 && segments > 0 {
            reads.build_errors(values, 0, 0..segments, work)?;
        }
        Ok(reads)
    }

    fn buffer<T>(count: usize) -> Result<Vec<T>> {
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(count).map_err(|err| format!("Unknown: inventory solver resource admission stopped: inventory read index: {err}"))?;
        Ok(buffer)
    }

    fn build_errors(
        &mut self, values: &InventoryValues, index: usize, range: std::ops::Range<usize>, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let pairs = self.cross.len();
        let mid = range.start + range.len() / 2;
        let right = index + 2 * (mid - range.start);
        if range.len() > 1 {
            self.build_errors(values, index + 1, range.start..mid, work)?;
            self.build_errors(values, right, mid..range.end, work)?;
        } else {
            self.leaves[range.start] = index;
        }
        work.charge(pairs.saturating_mul(2 * range.len() + 1))?;
        for pair in 0..pairs {
            let (band, own, largest) = if range.len() == 1 {
                let segment = range.start;
                let own = &values.segment_errors[segment];
                let scores = &values.scores[segment + 1];
                (values.pair_bands[segment][pair], own[pair] + own[pair + 1], scores[pair].abs().max(scores[pair + 1].abs()))
            } else {
                let left = self.time_errors[(index + 1) * pairs + pair];
                let right = self.time_errors[right * pairs + pair];
                (left.band.max(right.band), left.own.max(right.own), left.largest.max(right.largest))
            };
            let start = self.hull_nodes.len();
            self.build_hull(values, pair, range.clone(), true);
            let middle = self.hull_nodes.len();
            self.build_hull(values, pair, range.clone(), false);
            self.time_errors[index * pairs + pair] = TimeError { band, own, largest, hull: [start, middle, self.hull_nodes.len()] };
        }
        Ok(())
    }

    fn extreme(&self, node: usize, pair: usize, upper: bool) -> f64 {
        let [post, pre] = self.differences[node * self.cross.len() + pair];
        if upper { post.max(pre) } else { post.min(pre) }
    }

    fn build_hull(&mut self, values: &InventoryValues, pair: usize, range: std::ops::Range<usize>, upper: bool) {
        let start = self.hull_nodes.len();
        for node in range.start + 1..=range.end {
            while self.hull_nodes.len() >= start + 2 {
                let [a, b] = self.hull_nodes[self.hull_nodes.len() - 2..] else { unreachable!() };
                // Normalize time before comparing slopes to avoid overflowing
                // at closely spaced nodes. Halving the scores keeps rises finite.
                let [ta, tb, tc] = [a, b, node].map(|i| values.nodes[i]);
                let [ya, yb, yc] = [a, b, node].map(|i| self.extreme(i, pair, upper) * 0.5);
                let left = (yb - ya) * ((tc - tb) / (tc - ta));
                let right = (yc - yb) * ((tb - ta) / (tc - ta));
                if if upper { left > right } else { left < right } {
                    break;
                }
                self.hull_nodes.pop();
            }
            self.hull_nodes.push(node);
        }
    }

    fn range_errors(
        &self, values: &InventoryValues, index: usize, range: std::ops::Range<usize>,
        query: &std::ops::Range<usize>, pair: usize, chord: (f64, f64), result: &mut [f64; 4],
    ) {
        if query.start <= range.start && range.end <= query.end {
            let TimeError { band, own, largest, hull: [start, middle, end] } = self.time_errors[index * self.cross.len() + pair];
            result[0] = result[0].max(band);
            result[1] = result[1].max(own);
            result[2] = result[2].max(largest);
            let span = values.nodes[query.end] - values.nodes[query.start];
            for (hull, upper) in [(start..middle, true), (middle..end, false)] {
                let nodes = &self.hull_nodes[hull];
                let mut lo = 0;
                let mut hi = nodes.len() - 1;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let (a, b) = (nodes[mid], nodes[mid + 1]);
                    let rise = self.extreme(b, pair, upper) * 0.5 - self.extreme(a, pair, upper) * 0.5;
                    let chord_rise = (values.nodes[b] - values.nodes[a]) / span * (0.5 * chord.1);
                    if if upper { rise > chord_rise } else { rise < chord_rise } {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                let node = nodes[lo];
                let share = (values.nodes[node] - values.nodes[query.start]) / span;
                let residual = self.extreme(node, pair, upper) - chord.0 - share * chord.1;
                result[3] = result[3].max(residual.abs());
            }
            return;
        }
        let mid = range.start + range.len() / 2;
        if query.start < mid {
            self.range_errors(values, index + 1, range.start..mid, query, pair, chord, result);
        }
        if mid < query.end {
            self.range_errors(values, index + 2 * (mid - range.start), mid..range.end, query, pair, chord, result);
        }
    }

    fn step_error(&self, values: &InventoryValues, first: usize, last: usize, pair: usize) -> f64 {
        let scores = &values.scores[first];
        let mut errors = [0.0, 0.0, scores[pair].abs().max(scores[pair + 1].abs()), 0.0];
        if first == last {
            let own = &values.value_errors[first];
            errors[1] = own[pair] + own[pair + 1];
        } else if last == first + 1 {
            let data = self.time_errors[self.leaves[first] * self.cross.len() + pair];
            let cash = &values.settlements[last];
            errors = [data.band, data.own, errors[2].max(data.largest), (cash[pair + 1] - cash[pair]).abs()];
        } else {
            let left = self.differences[first * self.cross.len() + pair][0];
            let right = self.differences[last * self.cross.len() + pair][0];
            if !(right - left).is_finite() {
                return f64::INFINITY;
            }
            self.range_errors(values, 0, 0..values.nodes.len() - 1, &(first..last), pair, (left, right - left), &mut errors);
        }
        let [band, own, largest, chord] = errors;
        let Some(relative) = values.relative[pair] else { return f64::INFINITY };
        let reference = values.reference_error[pair] + values.reference_error[pair + 1] + relative;
        2.0 * (band + chord) + own + reference + 4.0 * f64::EPSILON * largest
    }
}

/// Values published far from every boundary (#660, R3 §10): the read
/// window lies past the transient of the nearest boundary below it, as a
/// recursion measured it (`calendar::BoundaryWindow`), so each state's
/// value is g t + b + its limiting constant d∞, within that window's bound.
/// A state that waits for ever (a closed class of one Wait state) has the
/// constant exactly: its terminal disposal and the settlements it is paid
/// before then, on its own inventory. A transient state's constant is the
/// expectation of the constants of the closed classes it is absorbed into
/// (`smdp::absorbed`). A closed class of quotes has a constant that holds
/// renewal terms of its cycles (the cycle in flight at the end, not
/// exponential) only the truncation law gives: it is not computed. The
/// scores are g t + b + d∞ where d∞ is known (`constants`), else g t + b; a
/// difference is known between two states with known constants, or two
/// states of one closed class of quotes (its constant cancels).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FarValues {
    /// Each state's limiting constant d∞, where known (included in the
    /// scores).
    pub constants: Vec<Option<f64>>,
    /// For a state whose constant is not known, the closed class it is
    /// absorbed into with probability one (`smdp::Solution::class`); None
    /// where it can reach several.
    pub classes: Vec<Option<usize>>,
    pub gain: Vec<f64>,
    pub bias: Vec<f64>,
    /// The gain's certified numerical error (`smdp::Solution::gain_error`).
    pub gain_error: f64,
    /// The bound on the transient at the read window's start, with its
    /// parts (`transient::TransientBound`), and its value.
    pub transient: super::transient::TransientBound,
    pub bound: f64,
}

impl FarValues {
    /// Whether the difference of the values of states `a` and `b` is
    /// known: both constants known, or both unknown in one closed class.
    pub fn comparable(&self, a: usize, b: usize) -> bool {
        match (self.constants[a], self.constants[b]) {
            (Some(_), Some(_)) => true,
            (None, None) => matches!((self.classes[a], self.classes[b]), (Some(x), Some(y)) if x == y),
            _ => false,
        }
    }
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
                cash: settlement.cash.clone(),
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
            state.arriving_potential_money.validate()?;
            if state.lots == 0 && state.arriving_potential_money != Interval::point(0.0) {
                return Err("flat terminal inventory has nonzero arriving potential".into());
            }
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
            funding.cash.validate()?;
            for (cash, state) in funding.cash_by_state.iter().zip(&self.terminal) {
                cash.validate()?;
                if !cash.contains(funding.cash.at(state.lots)) {
                    return Err("Funding point cash is outside the inventory support".into());
                }
            }
            previous = Some(funding);
        }
        Ok(())
    }
}

impl InventoryPolicy {
    fn validate(&self) -> Result<()> {
        if self.states.is_empty() || self.states.windows(2).any(|pair| pair[0].lots >= pair[1].lots)
            || self.states.iter().any(|state| {
                !(state.wait.0.is_finite() && state.wait.1.is_finite() && state.wait.1 > 0.0)
                    || state.wait_rate_bounds.is_some_and(|bounds| {
                        bounds.validate().is_err()
                            || !bounds.contains(state.wait.0 / state.wait.1)
                    })
            })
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

    pub(super) fn time_knots(&self) -> &[f64] {
        &self.nodes
    }

    /// The least remaining time the published nodes reach.
    pub fn first_node(&self) -> f64 {
        self.nodes.first().copied().unwrap_or(f64::NAN)
    }

    /// Whether the published nodes reach every remaining time in [low, high].
    pub fn covers_times(&self, low: f64, high: f64) -> bool {
        self.nodes.first().is_some_and(|&first| first <= low) && self.nodes.last().is_some_and(|&last| high <= last)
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
            || self.terminal_values.len() != width
            || self.terminal_values.iter().any(|value| value.validate().is_err())
            || self.value_errors.len() != self.nodes.len()
            || self.settlements.len() != self.nodes.len()
            || self.scores.iter().chain(&self.value_errors).any(|node| node.len() != width || node.iter().any(|value| !value.is_finite()))
            || self.value_errors.iter().flatten().any(|error| *error < 0.0)
            || self.errors.iter().chain(&self.segment_errors).any(|segment| segment.len() != width
                || segment.iter().any(|error| !(error.is_finite() && *error >= 0.0)))
            || self.segment_errors.len() != self.errors.len() || self.pair_bands.len() != self.errors.len()
            || self.pair_bands.iter().any(|segment| segment.len() != width.saturating_sub(1)
                || segment.iter().any(|error| !(error.is_finite() && *error >= 0.0)))
            || self.reference_error.len() != width
            || (!self.strict_wait_rates.is_empty() && self.strict_wait_rates.len() != width)
            || self.strict_wait_rates.iter().flatten().any(|rate| rate.validate().is_err())
            || self.reference_error.iter().any(|error| !(error.is_finite() && *error >= 0.0))
            || self.relative.len() != width.saturating_sub(1)
            || self.common_rate.len() != width || self.common_spread.len() != width
            || self.common_rate.iter().chain(&self.common_spread).flatten().any(|error| !(error.is_finite() && *error >= 0.0))
            || ![self.statistical_residual.0, self.statistical_residual.1].iter().all(|part| part.is_finite() && *part >= 0.0)
            || self.relative.iter().flatten().any(|error| !(error.is_finite() && *error >= 0.0))
            || self.lots.is_empty()
            || self.lots.windows(2).any(|pair| pair[0] >= pair[1])
            || self.settlements.iter().any(|node| node.len() != width || node.iter().any(|cash| !cash.is_finite()))
            || self.far.as_ref().is_some_and(|far| far.constants.len() != width || far.classes.len() != width)
            || self.unknown_constants.as_ref().is_some_and(|classes| classes.len() != width)
            || (!self.strict_step_errors.is_empty()
                && (self.strict_step_errors.len() != self.errors.len()
                    || self.strict_step_errors.iter().any(|segment| {
                        segment.len() != width.saturating_sub(1)
                            || segment.iter().flatten().any(|error| {
                                !(error.is_finite() && *error >= 0.0)
                            })
                    })))
        { return Err("invalid published inventory values".into()); }
        for (at, &lots) in self.lots.iter().enumerate() {
            let terminal_index = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                .map_err(|_| "published terminal score leaves the authorized disposal domain")?;
            let mut terminal = boundary.terminal[terminal_index].disposal.clone();
            for settlement in boundary.funding.iter().filter(|settlement| settlement.remaining_seconds <= 0.0) {
                let cash = settlement.cash_by_state.get(terminal_index)
                    .copied()
                    .ok_or("terminal Funding does not cover the authorized disposal domain")?;
                terminal.profit = terminal.profit.add(cash)?;
            }
            if terminal != self.terminal_values[at] {
                return Err("published terminal value differs from its authorized disposal and Funding".into());
            }
        }
        // Settlements inside the range are nodes carrying their cash.
        for cash in boundary.funding.iter().filter(|cash| first < cash.remaining_seconds && cash.remaining_seconds <= last) {
            let node = self.nodes.binary_search_by(|time| time.total_cmp(&cash.remaining_seconds))
                .map_err(|_| "published inventory values lack a Funding settlement node")?;
            if self.lots.iter().zip(&self.settlements[node]).any(|(&lots, &held)| held != cash.cash.at(lots)) {
                return Err("published inventory values lack a Funding settlement's cash".into());
            }
        }
        if first == 0.0 {
            // The operating end's own settlements, summed in the order the
            // recursion sums them.
            for (at, (&lots, &score)) in self.lots.iter().zip(&self.scores[0]).enumerate() {
                let at_end = boundary.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0)
                    .map(|cash| cash.cash.at(lots)).sum::<f64>();
                if self.settlements[0][at] != at_end {
                    return Err("published inventory values misstate the operating end's settlement".into());
                }
                let index = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                    .map_err(|_| "published inventory exceeds authorized terminal disposal domain")?;
                // The node at t = 0 is the point law's terminal disposal and
                // a settlement at the operating end itself.
                let settled = self.settlements[0][at];
                if boundary.terminal[index].point.as_ref().and_then(|point| point_score(constraints, point))
                    .map(|disposal| disposal + settled) != Some(score)
                {
                    return Err("published inventory changes the point terminal disposal".into());
                }
            }
        }
        let mut work = usize::MAX;
        self.prepare_reads(&mut work)
    }

    fn covered_indices(&self, inventory: (i64, i64)) -> Result<(usize, usize)> {
        let start = self.lots.binary_search(&inventory.0).map_err(|_| "Unknown: inventory outside reference lattice")?;
        let end = self.lots.binary_search(&inventory.1).map_err(|_| "Unknown: inventory outside reference lattice")?;
        if end < start || i128::from(inventory.1) - i128::from(inventory.0) != (end - start) as i128 {
            return Err("Unknown: successor inventory interval has uncovered lattice points".into());
        }
        Ok((start, end))
    }

    /// The bound on the error of the value of the state `lots` at the
    /// publication clock (`at_clock`), whether or not its value lacks a
    /// class's constant.
    pub fn clock_error(&self, lots: i64) -> Result<f64> {
        if self.far.is_some() {
            return Err("Unknown: far from every boundary no calendar value error".into());
        }
        let (state, _) = self.covered_indices((lots, lots))?;
        let node = self.scores.len().checked_sub(1).ok_or("empty published inventory values")?;
        Ok(self.reference_error[state] + self.value_errors[node][state] + self.common(state, self.nodes[node]).ok_or("Unknown: far value error is missing for this state")?)
    }

    /// The far part of a value's own error at `time` left (`common_rate`).
    fn common(&self, state: usize, time: f64) -> Option<f64> {
        Some(self.common_rate[state]? * time + self.common_spread[state]?)
    }

    /// Whether the difference of the values of states `a` and `b` is
    /// known (`FarValues::comparable`, `unknown_constants`).
    pub(crate) fn comparable(&self, a: usize, b: usize) -> bool {
        match (&self.far, &self.unknown_constants) {
            (Some(far), _) => far.comparable(a, b),
            (None, Some(unknown)) => unknown[a] == unknown[b],
            (None, None) => true,
        }
    }

    /// The value score of the state `lots` at the publication clock (the
    /// last node), with the bound on its error there: its reference error
    /// and its own value error at that node (`value_errors`).
    pub fn at_clock(&self, lots: i64) -> Result<(f64, f64)> {
        if self.far.is_some() {
            return Err("Unknown: far from every boundary a value carries its closed class's finite-horizon constant, not computed".into());
        }
        let (state, _) = self.covered_indices((lots, lots))?;
        if self.unknown_constants.as_ref().is_some_and(|unknown| unknown[state].is_some()) {
            return Err("Unknown: the value lacks its closed class's finite-horizon constant, not computed".into());
        }
        let node = self.scores.len().checked_sub(1).ok_or("empty published inventory values")?;
        Ok((self.scores[node][state], self.reference_error[state] + self.value_errors[node][state] + self.common(state, self.nodes[node]).ok_or("Unknown: far value error is missing for this state")?))
    }

    /// The published continuation score for one inventory and remaining
    /// time, including its local recursion and interpolation enclosure.
    pub(crate) fn score_at(&self, lots: i64, remaining_seconds: f64) -> Result<Interval> {
        if self.far.is_some() {
            return Err("Unknown: far inventory continuation has no absolute value".into());
        }
        let (state, _) = self.covered_indices((lots, lots))?;
        if self.unknown_constants.as_ref().is_some_and(|unknown| unknown[state].is_some()) {
            return Err("Unknown: inventory continuation lacks its closed-class constant".into());
        }
        let (Some(&first), Some(&last)) = (self.nodes.first(), self.nodes.last()) else {
            return Err("Unknown: inventory continuation has no time nodes".into());
        };
        if !(remaining_seconds.is_finite() && first <= remaining_seconds && remaining_seconds <= last) {
            return Err("Unknown: inventory continuation time is outside its publication".into());
        }

        let upper = self.nodes.partition_point(|&time| time < remaining_seconds);
        let (point, local_error) = if self.nodes[upper] == remaining_seconds {
            (Interval::point(self.scores[upper][state]), self.value_errors[upper][state])
        } else {
            let lower = upper - 1;
            let share = (remaining_seconds - self.nodes[lower])
                / (self.nodes[upper] - self.nodes[lower]);
            let before = self.scores[lower][state];
            let after = self.scores[upper][state] - self.settlements[upper][state];
            let point = Interval::point(before).add(
                Interval::point(after - before).scale(share)?,
            )?;
            let local = self.value_errors[lower][state]
                .max(self.value_errors[upper][state])
                .max(self.errors[lower][state])
                .max(self.segment_errors[lower][state]);
            (point, local)
        };
        let common = self.common(state, remaining_seconds)
            .ok_or("Unknown: inventory continuation lacks an absolute value error")?;
        let radius = Interval::point(self.reference_error[state])
            .add(Interval::point(local_error))?
            .add(Interval::point(common))?;
        point.add(Interval::new(-radius.upper, radius.upper)?)
    }

    /// Hull a continuation over an integer inventory support and a closed
    /// remaining-time interval. Calendar jumps contribute both their
    /// pre-settlement and settled values.
    pub(crate) fn score_support(
        &self,
        lots: std::ops::RangeInclusive<i64>,
        remaining: [f64; 2],
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if remaining[0] > remaining[1]
            || !self.covers_times(remaining[0], remaining[1])
            || lots.start() > lots.end()
        {
            return Err("Unknown: inventory continuation support is outside its publication".into());
        }
        let count = usize::try_from(i128::from(*lots.end()) - i128::from(*lots.start()) + 1)
            .map_err(|_| "inventory continuation support is too wide")?;
        let knots = self.nodes.iter().filter(|&&time| remaining[0] <= time && time <= remaining[1]).count();
        work.charge(count.saturating_mul(knots.saturating_add(2).saturating_mul(2)))?;
        let mut held: Option<Interval> = None;
        for inventory in lots.clone() {
            let mut include = |time: f64| -> Result<()> {
                let value = self.score_at(inventory, time)?;
                held = Some(held.map_or(value, |current| current.hull(value)));
                Ok(())
            };
            include(remaining[0])?;
            include(remaining[1])?;
            for &time in self.nodes.iter().filter(|&&time| remaining[0] <= time && time <= remaining[1]) {
                if time > remaining[0] {
                    include(time.next_down())?;
                }
                include(time)?;
            }
        }
        held.ok_or_else(|| "Unknown: inventory continuation support is empty".into())
    }

    /// Enclose the reference's change at one inventory over a stopping-time
    /// cell, relative to one exact time shared by both comparison laws.
    pub(crate) fn strict_time_difference(
        &self,
        origin: i64,
        remaining: [u64; 2],
        anchor: u64,
        operating_end_ns: u64,
        boundary: &InventoryBoundary,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let zero = Interval::point(0.0);
        if remaining == [anchor, anchor] {
            return Ok(zero);
        }
        let [early, late] = remaining;
        if early > late || late > operating_end_ns || anchor > operating_end_ns {
            return Err("invalid inventory stopping-time support".into());
        }
        let (origin_index, _) = self.covered_indices((origin, origin))?;
        let rate = self.strict_wait_rates.get(origin_index).copied().flatten()
            .ok_or("Unknown: inventory reference lacks a strict stopping-time value difference")?;
        let duration = [early, late].map(|time| {
            Interval::from_integer(i128::from(time) - i128::from(anchor))
        });
        let mut change = rate.mul(duration[0].hull(duration[1])
            .div_positive(Interval::point(1_000_000_000.0))?)?;

        if !boundary.funding.is_empty() {
            work.charge(boundary.funding.len())?;
            let boundary_index = boundary.terminal.binary_search_by_key(&origin, |state| state.lots)
                .map_err(|_| "inventory Funding lacks the reference inventory")?;
            for cash in &boundary.funding {
                let opening = operating_end_ns
                    .checked_sub(cash.earliest_ns)
                    .ok_or("inventory Funding opens after the operating end")?;
                let closing = operating_end_ns
                    .checked_sub(cash.settlement_ns)
                    .ok_or("inventory Funding follows the operating end")?;
                let coefficient = funding_inclusion_difference(remaining, anchor, closing, opening)?;
                if coefficient != zero {
                    let value = cash.cash_by_state.get(boundary_index).copied()
                        .ok_or("inventory Funding lacks reference inventory cash support")?;
                    change = change.add(value.mul(coefficient)?)?;
                }
            }
        }
        Ok(change)
    }

    /// Enclose V(target, t) - V(origin, t) over a contiguous inventory
    /// support and a closed time window. Every adjacent inventory difference
    /// actually crossed must have a local strict certificate on every time
    /// segment read by the window. A common inventory-value level is never
    /// read, so its absolute error cannot contaminate an action difference.
    pub(crate) fn strict_difference_support(
        &self,
        origin: i64,
        targets: std::ops::RangeInclusive<i64>,
        remaining_ns: [u64; 2],
        operating_end_ns: u64,
        boundary: &InventoryBoundary,
        constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let zero = Interval::point(0.0);
        if remaining_ns[0] > remaining_ns[1] || remaining_ns[1] > operating_end_ns {
            return Err("invalid signed inventory time support".into());
        }
        let (origin_index, _) = self.covered_indices((origin, origin))?;
        let (first_target, last_target) = self.covered_indices((*targets.start(), *targets.end()))?;
        if first_target == origin_index && last_target == origin_index {
            return Ok(zero);
        }
        let count = last_target.saturating_sub(first_target).saturating_add(1);
        let seconds = |ns| Interval::from_integer(i128::from(ns))
            .div_positive(Interval::point(1_000_000_000.0));
        let duration = seconds(remaining_ns[0])?.hull(seconds(remaining_ns[1])?);
        let remaining = [duration.lower, duration.upper];
        if remaining == [0.0, 0.0] {
            work.charge(count)?;
            let mut held: Option<Interval> = None;
            for target in first_target..=last_target {
                let score = if target == origin_index { zero } else {
                    constraints.score(&self.terminal_values[target]
                        .sub(&self.terminal_values[origin_index])?)?
                };
                held = Some(held.map_or(score, |current| current.hull(score)));
            }
            return held.ok_or_else(|| "Unknown: terminal inventory support is empty".into());
        }
        // A fixed Wait state has the exact affine holding contribution and
        // calendar cash jumps. Compare endpoints directly even when the
        // inventory states between them quote or belong to other classes.
        if let Some(origin_rate) = self.strict_wait_rates.get(origin_index).copied().flatten()
            && let Some(rates) = self.strict_wait_rates.get(first_target..=last_target)
            && rates.iter().all(Option::is_some)
        {
            let boundary_index = |lots| boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                .map_err(|_| "Unknown: strict Wait leaves the terminal lattice");
            let first = boundary_index(*targets.start())?;
            let reference = boundary_index(origin)?;
            work.charge(count.saturating_mul(boundary.funding.len().saturating_add(1)))?;
            let mut held: Option<Interval> = None;
            for (offset, (lots, rate)) in targets.clone().zip(rates.iter()).enumerate() {
                let difference = if lots == origin {
                    zero
                } else {
                    let state = first + offset;
                    let mut value = constraints.score(&boundary.terminal[state].disposal
                        .sub(&boundary.terminal[reference].disposal)?)?
                        .add(rate.ok_or("strict Wait holding rate disappeared")?
                            .sub(origin_rate)?.mul(duration)?)?;
                    for cash in &boundary.funding {
                        let closing = operating_end_ns.checked_sub(cash.settlement_ns)
                            .ok_or("strict Wait Funding closes after the operating end")?;
                        let opening = operating_end_ns.checked_sub(cash.earliest_ns)
                            .ok_or("strict Wait Funding opens after the operating end")?;
                        let inclusion = funding_inclusion_difference(remaining_ns, 0, closing, opening)?
                            .add(Interval::point(f64::from(u8::from(closing == 0))))?
                            .probability()?;
                        if inclusion.upper != 0.0 {
                            let at = |i| cash.cash_by_state.get(i).copied()
                                .ok_or("strict Wait Funding lacks inventory cash support");
                            value = value.add(at(state)?.sub(at(reference)?)?.mul(inclusion)?)?;
                        }
                    }
                    value
                };
                held = Some(held.map_or(difference, |value| value.hull(difference)));
            }
            return held.ok_or_else(|| "Unknown: strict Wait inventory support is empty".into());
        }
        if targets.start() > targets.end()
            || remaining[0] > remaining[1]
            || !self.covers_times(remaining[0], remaining[1])
        {
            return Err("Unknown: signed inventory continuation support is outside its publication".into());
        }
        let first_lots = (*targets.start()).min(origin);
        let last_lots = (*targets.end()).max(origin);
        let mut strip = self.point_strip(first_lots..=last_lots, remaining[0], remaining[1], work)?;
        strip.strict_difference_support(origin, targets, remaining, work)
    }

    /// Far from every boundary (`FarValues`): the gain, bias, the window's
    /// bound and the gain's error of the state `lots`, and its class.
    pub fn far_at(&self, lots: i64) -> Option<Result<(f64, f64, f64, f64, Option<f64>)>> {
        let far = self.far.as_ref()?;
        Some(self.covered_indices((lots, lots)).and_then(|(state, _)| {
            let rate = self.common_rate[state].ok_or("Unknown: far gain error is missing for this state")?;
            let value_error = Interval::point(far.bound)
                .add(Interval::point(self.reference_error[state]))?
                .upper;
            Ok((far.gain[state], far.bias[state], value_error, (far.gain_error + rate).next_up(), far.constants[state]))
        }))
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
        let (Some(&first), Some(&last)) = (self.nodes.first(), self.nodes.last()) else {
            return Err("Unknown: inventory values lack time nodes".into());
        };
        if !(first <= remaining_seconds && remaining_seconds <= last) {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        if origin == target {
            return Ok(Interval::point(0.0));
        }
        if !self.comparable(origin, target) {
            return Err("Unknown: same-time inventory jump crosses closed classes".into());
        }
        let difference = |node: usize| {
            Interval::point(self.scores[node][target]).sub(Interval::point(self.scores[node][origin]))
        };
        let at = self.nodes.partition_point(|&time| time < remaining_seconds);
        let (span, left) = if self.nodes[at] == remaining_seconds {
            (difference(at)?, at)
        } else {
            let left = at - 1;
            let cash = Interval::point(self.settlements[at][target])
                .sub(Interval::point(self.settlements[at][origin]))?;
            (difference(left)?.hull(difference(at)?.sub(cash)?), left)
        };
        let state_error = |state: usize| -> Result<Interval> {
            let mut local = self.value_errors[at][state];
            let mut band = 0.0;
            if left != at {
                local = local.max(self.value_errors[left][state]);
                band = self.errors[left][state].max(self.segment_errors[left][state]);
            }
            let rate = self.common_rate[state].ok_or("Unknown: inventory value-rate error is missing")?;
            let spread = self.common_spread[state].ok_or("Unknown: inventory value-spread error is missing")?;
            Interval::point(self.reference_error[state])
                .add(Interval::point(local))?
                .add(Interval::point(band))?
                .add(Interval::point(rate).mul(Interval::point(remaining_seconds))?)?
                .add(Interval::point(spread))
        };
        let radius = state_error(origin)?.add(state_error(target)?)?.upper;
        span.add(Interval::new(-radius, radius)?)
    }

}

impl InventoryValues {
    fn prepare_reads(&self, work: &mut dyn SolverWork) -> Result<()> {
        if self.reads.0.get().is_none() {
            let reads = InventoryReads::new(self, work)?;
            let _ = self.reads.0.set(Arc::new(reads));
        }
        Ok(())
    }

    /// Borrow the published node rows and prepare one local error per pair.
    pub(crate) fn point_strip(
        &self, lots: std::ops::RangeInclusive<i64>, earliest: f64, latest: f64, work: &mut dyn SolverWork,
    ) -> Result<PointValueStrip<'_>> {
        if !(earliest.is_finite() && latest.is_finite() && 0.0 <= earliest && earliest <= latest && latest <= self.horizon) {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        if self.nodes.first().is_none_or(|&first| earliest < first)
            || self.nodes.last().is_none_or(|&last| latest > last)
        {
            return Err("Unknown: inventory value window exceeds published time nodes".into());
        }
        let (start, end) = self.covered_indices((*lots.start(), *lots.end()))?;
        let reads = self.reads.0.get().ok_or("published inventory reads were not prepared")?;
        let first = self.nodes.partition_point(|&time| time <= earliest).saturating_sub(1);
        let last = self.nodes.partition_point(|&time| time < latest).min(self.nodes.len() - 1);
        let pairs = end - start;
        let depth = (usize::BITS - (last - first).leading_zeros()) as usize;
        work.charge(pairs.saturating_mul((depth * depth).max(1)))?;
        reserve_solver_items::<f64>(work, pairs)?;
        reserve_solver_items::<Option<f64>>(work, pairs)?;
        let certified_steps: Vec<_> = (start..end)
            .map(|pair| {
                if reads.cross[pair] { None } else { self.certified_step_error(first, last, pair) }
            })
            .collect();
        let steps: Vec<_> = (start..end)
            .map(|pair| {
                certified_steps[pair - start]
                    .unwrap_or_else(|| reads.step_error(self, first, last, pair))
            })
            .collect();
        let step_sum_prefix = if steps.iter().all(|step| step.is_finite() && *step >= 0.0) {
            work.charge(pairs)?;
            reserve_solver_items::<Interval>(work, pairs.saturating_add(1))?;
            let mut prefix = Vec::new();
            prefix.try_reserve_exact(pairs.saturating_add(1))
                .map_err(|_| "Unknown: inventory solver resource admission stopped: signed-error prefix allocation failed")?;
            prefix.push(Interval::point(0.0));
            let mut valid = true;
            for &step in &steps {
                match prefix.last().copied().expect("the signed-error prefix has an origin")
                    .add(Interval::point(step))
                {
                    Ok(sum) => prefix.push(sum),
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            valid.then_some(prefix)
        } else {
            None
        };
        Ok(PointValueStrip {
            values: self, reads, first_lots: *lots.start(), start, first,
            nodes: &self.nodes[first..=last], steps, step_sum_prefix, certified_steps,
            cross: &reads.cross[start..end],
        })
    }

    fn certified_step_error(&self, first: usize, last: usize, pair: usize) -> Option<f64> {
        if self.strict_step_errors.is_empty() || pair + 1 >= self.lots.len() {
            return None;
        }
        let segment_count = self.strict_step_errors.len();
        let first_segment = first.saturating_sub(1).min(segment_count - 1);
        let last_segment = last.min(segment_count - 1);
        if first_segment > last_segment {
            return None;
        }
        let mut bound = 0.0_f64;
        for segment in first_segment..=last_segment {
            bound = bound.max(*self.strict_step_errors[segment].get(pair)?.as_ref()?);
        }
        self.strict_pair_error(pair, bound)
    }

    fn strict_pair_error(&self, pair: usize, local: f64) -> Option<f64> {
        let relative = *self.relative.get(pair)?.as_ref()?;
        let reference = Interval::point(*self.reference_error.get(pair)?)
            .add(Interval::point(*self.reference_error.get(pair + 1)?))
            .ok()?;
        let total = Interval::point(local)
            .add(reference)
            .ok()?
            .add(Interval::point(relative))
            .ok()?;
        total.upper.is_finite().then_some(total.upper)
    }
}

pub(crate) struct PointValueStrip<'a> {
    values: &'a InventoryValues,
    reads: &'a InventoryReads,
    first_lots: i64,
    start: usize,
    first: usize,
    nodes: &'a [f64],
    steps: Vec<f64>,
    /// Outward sums of the adjacent-pair bounds. This lets Live read the
    /// signed difference between an action's origin and successor without
    /// rescanning every crossed pair for every quantity.
    step_sum_prefix: Option<Vec<Interval>>,
    certified_steps: Vec<Option<f64>>,
    cross: &'a [bool],
}

impl PointValueStrip<'_> {
    /// D: the bound on the error of a difference V(n + 1, t) − V(n, t) for
    /// any adjacent pair of the inventories `lots` (clipped to the strip),
    /// read at the mean of a random time in the window (#407 K6/K7). The
    /// published V is V + e, each state's |e| within its own value error
    /// (`InventoryValues::value_errors`) and the band's reach beyond its
    /// points, so
    ///   |e(n + 1) − e(n)| ≤ e_V(n + 1) + e_V(n) + band(n + 1) + band(n),
    /// nothing assumed to cancel between the two states (they may hold
    /// different actions, a Wait and a quote). Reading the difference at
    /// the mean of a random time instead of its expectation adds the
    /// distance of the difference from its chord over the window; each time
    /// term counts twice (the expectation over the time and the read at its
    /// mean).
    ///
    /// It bounds every computation error of the difference (R3 §7, §11):
    /// the long-run solve's forward error and the scores' rounding, the
    /// calendar's cells and truncation, the transient after a boundary, the
    /// band and the chord. All of it enters the action difference's budget.
    ///
    /// It is the empirical estimate of that error (final design §10) unless
    /// the values are certified: `proved_step_error` is the strict part.
    pub(crate) fn step_error(&self, lots: std::ops::RangeInclusive<i64>) -> f64 {
        let first = usize::try_from(lots.start().saturating_sub(self.first_lots).max(0)).unwrap_or(usize::MAX);
        let last = usize::try_from(lots.end().saturating_sub(self.first_lots)).map_or(0, |last| last.min(self.steps.len()));
        // Pairs (n, n + 1) with both inside [first, last].
        self.steps.get(first..last).unwrap_or(&[]).iter().copied().fold(0.0, f64::max)
    }

    pub(crate) fn steps(&self) -> &[f64] {
        &self.steps
    }

    pub(crate) fn adjacent_error(&self, low: i64) -> Option<f64> {
        let pair = self.offset(low).ok()?;
        if pair >= self.steps.len()
            || self.cross.get(pair).is_none_or(|&crosses_class| crosses_class)
        {
            return None;
        }
        let error = *self.steps.get(pair)?;
        (error.is_finite() && error >= 0.0).then_some(error)
    }

    pub(crate) fn adjacent_error_is_strict(&self, low: i64) -> bool {
        let Some(pair) = self.offset(low).ok() else { return false };
        pair < self.steps.len()
            && !self.cross.get(pair).copied().unwrap_or(true)
            && self.certified_steps.get(pair).is_some_and(Option::is_some)
    }

    pub(crate) fn inventory_value_domain(&self) -> Result<([i64; 2], [f64; 2])> {
        let last_lots = self.first_lots
            .checked_add(i64::try_from(self.steps.len()).map_err(|_| "inventory value domain overflow")?)
            .ok_or("inventory value domain overflow")?;
        let first_time = *self.nodes.first().ok_or("empty inventory value strip")?;
        let last_time = *self.nodes.last().ok_or("empty inventory value strip")?;
        Ok(([self.first_lots, last_lots], [first_time, last_time]))
    }

    /// Whether every adjacent pair in this already-local value strip has a
    /// strict bound across its covered time window.
    pub(crate) fn certified(&self) -> bool {
        !self.certified_steps.is_empty() && self.certified_steps.iter().all(Option::is_some)
    }

    /// Over one affine calendar segment, enclose the oscillation of each
    /// adjacent inventory difference, including both sides of a settlement
    /// and the pair's certified read error at both times.
    pub(crate) fn marginal_clock_bound(&self) -> Option<((u64, u64), f64)> {
        if !self.certified() || self.nodes.len() > 2 { return None }
        let epoch = (self.nodes.first()?.to_bits(), self.nodes.last()?.to_bits());
        let mut bound = 0.0_f64;
        for (i, &error) in self.steps.iter().enumerate() {
            let low = self.first_lots.checked_add(i64::try_from(i).ok()?)?;
            let mut ends = [f64::INFINITY, f64::NEG_INFINITY];
            for node in 0..self.nodes.len() {
                for left in [false, true] {
                    let x = self.node_difference(node, low, left).ok()?;
                    ends = [ends[0].min(x), ends[1].max(x)];
                }
            }
            let round = 16.0 * f64::EPSILON * ends[0].abs().max(ends[1].abs());
            let width = ((ends[1] - ends[0]).next_up() + (2.0 * error + round).next_up()).next_up();
            if !width.is_finite() { return None }
            bound = bound.max(width);
        }
        Some((epoch, bound))
    }

    /// The bound on the error of Σ_i Δp_i V(i) for a signed successor
    /// measure Δp = P_a − P_0 of total mass zero over the strip's
    /// inventories at one window of times (#407 P0 B): with
    /// H_k = Σ_{i > k} Δp_i, Σ_i Δp_i V(i) = Σ_k H_k (V(k + 1) − V(k)), so it
    /// errs by at most Σ_k |H_k| D_k, D_k the bound on the k-th adjacent
    /// difference (`step_error`); a common level of the values cancels and
    /// each pair counts only by the mass that crosses it. `masses` lists
    /// (lots, Δp) in any order, repeats added. Weight and cumulative-sum
    /// rounding are enclosed outwards. A small total-mass remainder is
    /// charged against a local absolute-value error bound. Unknown when the
    /// remainder is too large, a required absolute bound is unavailable,
    /// the measure leaves the strip, or it crosses closed classes far from
    /// every boundary. The result inherits the published status of its
    /// adjacent-pair errors and does not certify those inputs by itself.
    /// The bound and whether every adjacent inventory error it actually
    /// crosses came from a strict certificate. Exact zero mass needs no
    /// absolute-value correction. A multi-point read is strict only when
    /// every adjacent pair with nonzero outward crossing weight has its own
    /// strict certificate. A zero-width measure has no adjacent-pair evidence
    /// and cannot qualify an action by vacuity.
    pub(crate) fn signed_error(&self, masses: &[(i64, f64)]) -> Result<(f64, bool)> {
        if masses.len() == 2
            && masses[0].1.is_finite()
            && masses[1].1.is_finite()
            && masses[0].1 == -masses[1].1
        {
            let index = |lots: i64| {
                usize::try_from(i128::from(lots) - i128::from(self.first_lots))
                    .ok()
                    .filter(|&at| at <= self.steps.len())
                    .ok_or("Unknown: a successor outside the decision's value window")
            };
            let first = index(masses[0].0)?;
            let second = index(masses[1].0)?;
            if masses[0].1 == 0.0 || first == second {
                return Ok((0.0, false));
            }
            let (low, high) = (first.min(second), first.max(second));
            if self.cross.get(low..high).is_none_or(|pairs| pairs.iter().any(|&cross| cross)) {
                return Err("Unknown: a signed successor measure crosses closed inventory classes far from every boundary".into());
            }
            let bound = if let Some(prefix) = &self.step_sum_prefix {
                prefix[high].sub(prefix[low])?.upper
            } else {
                let steps = self.steps.get(low..high).ok_or("Unknown: signed successor leaves its value window")?;
                if steps.iter().any(|step| !step.is_finite() || *step < 0.0) {
                    return Err("Unknown: a signed successor measure crosses an unbounded inventory error".into());
                }
                Interval::sum(steps.iter().copied().map(Interval::point))?.upper
            };
            let bound = Interval::point(masses[0].1.abs())
                .mul(Interval::point(bound))
                .map(|error| error.upper)?;
            let proved = self.certified_steps.get(low..high)
                .is_some_and(|steps| !steps.is_empty() && steps.iter().all(Option::is_some));
            return Ok((bound, proved));
        }
        let exact_zero_mass = exact_signed_unit_atoms_sum_to_zero(
            masses.iter().map(|&(_, mass)| mass),
        );
        let width = self.steps.len() + 1;
        let mut delta = vec![Interval::point(0.0); width];
        let mut absolute = Interval::point(0.0);
        let (mut lowest, mut highest) = (width, 0usize);
        for &(lots, mass) in masses {
            if !mass.is_finite() {
                return Err("Unknown: a signed successor mass is not finite".into());
            }
            let at = usize::try_from(i128::from(lots) - i128::from(self.first_lots))
                .ok()
                .filter(|&at| at < width)
                .ok_or("Unknown: a successor outside the decision's value window")?;
            delta[at] = delta[at].add(Interval::point(mass))?;
            absolute = absolute.add(Interval::point(mass.abs()))?;
            if mass != 0.0 {
                lowest = lowest.min(at);
                highest = highest.max(at);
            }
        }
        let total = Interval::sum(delta.iter().copied())?;
        let total_magnitude = total.lower.abs().max(total.upper.abs());
        let mass_tolerance = 4.0 * (masses.len() + width) as f64 * f64::EPSILON * absolute.upper;
        if !exact_zero_mass
            && !(total_magnitude.is_finite() && total_magnitude <= mass_tolerance)
        {
            return Err(format!(
                "Unknown: a signed successor measure has mass magnitude up to {total_magnitude:e}, not zero"
            ).into());
        }
        let mut error = Interval::point(0.0);
        if !exact_zero_mass && total_magnitude > 0.0 {
            if self
                .values
                .unknown_constants
                .as_ref()
                .is_some_and(|classes| {
                    let end = self.start.saturating_add(width).min(classes.len());
                    classes[self.start..end].iter().any(Option::is_some)
                })
            {
                return Err(
                    "Unknown: signed-mass rounding reads an unknown closed-class constant".into(),
                );
            }
            let state_end = self.start.saturating_add(width).min(self.values.lots.len());
            if self.values.far.as_ref().is_some_and(|far| {
                far.constants[self.start..state_end]
                    .iter()
                    .any(Option::is_none)
            }) {
                return Err(
                    "Unknown: signed-mass rounding reads an unknown far closed-class constant"
                        .into(),
                );
            }
            let node_end = self
                .first
                .saturating_add(self.nodes.len())
                .min(self.values.nodes.len());
            let segment_end = self
                .first
                .saturating_add(self.nodes.len().saturating_sub(1))
                .min(self.values.segment_errors.len());
            let mut absolute_value_error = 0.0_f64;
            for state in self.start..state_end {
                let mut state_error = Interval::point(0.0);
                for node in self.first..node_end {
                    state_error =
                        state_error.max(Interval::point(self.values.value_errors[node][state]));
                }
                for segment in self.first..segment_end {
                    let segment_error = Interval::point(self.values.segment_errors[segment][state])
                        .add(Interval::point(self.values.errors[segment][state]))?;
                    state_error = state_error.max(segment_error);
                }
                state_error = state_error.add(Interval::point(self.values.reference_error[state]))?;
                let rate = self.values.common_rate[state]
                    .ok_or("Unknown: signed-mass rounding lacks a value-rate bound")?;
                let spread = self.values.common_spread[state]
                    .ok_or("Unknown: signed-mass rounding lacks a value-spread bound")?;
                let common_error = Interval::point(rate)
                    .mul(Interval::point(self.values.horizon))?
                    .add(Interval::point(spread))?;
                state_error = state_error.add(common_error)?;
                if !state_error.upper.is_finite() || state_error.lower < 0.0 {
                    return Err(
                        "Unknown: signed-mass rounding lacks a finite absolute value bound".into(),
                    );
                }
                absolute_value_error = absolute_value_error.max(state_error.upper);
            }
            error = error.add(
                Interval::new(0.0, total_magnitude)?
                    .mul(Interval::new(0.0, absolute_value_error)?)?,
            )?;
        }
        let mut above = Interval::point(0.0);
        let mut proved = exact_zero_mass && lowest < highest;
        for pair in (0..self.steps.len()).rev() {
            above = above.add(delta[pair + 1])?;
            if pair < lowest || pair >= highest {
                continue;
            }
            let crossing = above.lower.abs().max(above.upper.abs());
            if crossing > 0.0 {
                if self.cross[pair] {
                    return Err("Unknown: a signed successor measure crosses closed classes far from every boundary".into());
                }
                proved &= self
                    .certified_steps
                    .get(pair)
                    .is_some_and(Option::is_some);
                let step = self.steps[pair];
                if !(step.is_finite() && step >= 0.0) {
                    return Err(
                        "Unknown: a signed successor measure crosses an unbounded inventory error"
                            .into(),
                    );
                }
                error = error
                    .add(Interval::new(0.0, crossing)?.mul(Interval::new(0.0, step.next_up())?)?)?;
            }
        }
        Ok((error.upper, proved))
    }

    /// Bound one same-time successor difference using only the time node or
    /// interpolation segment read by the stopped row.
    pub(crate) fn signed_pair_error_at(
        &self,
        at: (usize, f64),
        origin: i64,
        target: i64,
    ) -> Result<f64> {
        if origin == target {
            return Ok(0.0);
        }
        let index = |lots: i64| {
            usize::try_from(i128::from(lots) - i128::from(self.first_lots))
                .ok()
                .filter(|&position| position <= self.steps.len())
                .ok_or("Unknown: a successor outside the decision's value window")
        };
        let (first, second) = (index(origin)?, index(target)?);
        let (low, high) = (first.min(second), first.max(second));
        if self.cross.get(low..high).is_none_or(|pairs| pairs.iter().any(|&cross| cross)) {
            return Err("Unknown: a signed successor measure crosses closed inventory classes far from every boundary".into());
        }
        let global_node = self.global_node(at.0)?;
        let (left, right) = if at.1 == 0.0 {
            (global_node, global_node)
        } else {
            (global_node, global_node + 1)
        };
        let mut error = Interval::point(0.0);
        for pair in low..high {
            let global_pair = self.start + pair;
            let strict = self.certified_step_error_at(at, global_pair);
            let bound = strict
                .unwrap_or_else(|| self.reads.step_error(self.values, left, right, global_pair));
            if !(bound.is_finite() && bound >= 0.0) {
                return Err("Unknown: a signed successor crosses an unbounded inventory error".into());
            }
            error = error.add(Interval::point(bound))?;
        }
        Ok(error.upper)
    }

    fn certified_step_error_at(&self, at: (usize, f64), pair: usize) -> Option<f64> {
        let segment_count = self.values.strict_step_errors.len();
        if segment_count == 0
            || self.values.nodes.len().checked_sub(1)? != segment_count
            || pair + 1 >= self.values.lots.len()
        {
            return None;
        }
        if !(at.1.is_finite() && (0.0..=1.0).contains(&at.1)) {
            return None;
        }
        let node = self.global_node(at.0).ok()?;
        // Exact node values use the segment to their right, except at the
        // final node where the last segment supplies the same endpoint.
        let segment = if at.1 == 0.0 && node + 1 == self.values.nodes.len() {
            segment_count.checked_sub(1)?
        } else {
            node
        };
        let bound = *self.values.strict_step_errors.get(segment)?.get(pair)?.as_ref()?;
        self.values.strict_pair_error(pair, bound)
    }

    pub(crate) fn certified_pair_at(&self, at: (usize, f64), origin: i64, target: i64) -> bool {
        if origin == target {
            return true;
        }
        let index = |lots: i64| {
            usize::try_from(i128::from(lots) - i128::from(self.first_lots))
                .ok()
                .filter(|&position| position <= self.steps.len())
        };
        let (Some(first), Some(second)) = (index(origin), index(target)) else {
            return false;
        };
        let (low, high) = (first.min(second), first.max(second));
        if self.cross.get(low..high).is_none_or(|pairs| pairs.iter().any(|&cross| cross)) {
            return false;
        }
        (low..high).all(|pair| {
            self.certified_step_error_at(at, self.start + pair)
                .is_some_and(|bound| bound >= 0.0)
        })
    }

    /// Enclose V(target, t) - V(origin, t) for every target in `targets`
    /// and every time in `remaining`. Each adjacent pair crossed by an
    /// actual read must have a strict local error at each calendar segment
    /// endpoint used to form the enclosure.
    fn strict_difference_support(
        &self,
        origin: i64,
        targets: std::ops::RangeInclusive<i64>,
        remaining: [f64; 2],
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if targets.start() > targets.end()
            || remaining[0] > remaining[1]
            || self.nodes.first().is_none_or(|&first| remaining[0] < first)
            || self.nodes.last().is_none_or(|&last| remaining[1] > last)
        {
            return Err("Unknown: signed inventory continuation support is outside its local strip".into());
        }
        let index = |lots: i64| {
            usize::try_from(i128::from(lots) - i128::from(self.first_lots))
                .ok()
                .filter(|&at| at <= self.steps.len())
                .ok_or("Unknown: signed inventory continuation leaves its local strip")
        };
        let (origin_index, target_first, target_last) = (
            index(origin)?,
            index(*targets.start())?,
            index(*targets.end())?,
        );
        let support_first = origin_index.min(target_first);
        let support_last = origin_index.max(target_last);
        if self.cross.get(support_first..support_last)
            .is_none_or(|pairs| pairs.iter().any(|&crosses_class| crosses_class))
        {
            return Err("Unknown: signed inventory continuation crosses closed classes".into());
        }

        let mut probes = Vec::new();
        let capacity = self.nodes.len().saturating_mul(2).saturating_add(2);
        reserve_solver_items::<(usize, f64)>(work, capacity)?;
        probes.try_reserve_exact(capacity)
            .map_err(|_| "Unknown: signed inventory time-probe allocation failed")?;
        probes.push(self.segment(remaining[0])?);
        if remaining[1] > remaining[0] {
            for (node, &time) in self.nodes.iter().enumerate() {
                if node > 0 && remaining[0] < time && time <= remaining[1] {
                    probes.push((node - 1, 1.0));
                    probes.push((node, 0.0));
                }
            }
            probes.push(self.segment(remaining[1])?);
        }
        probes.sort_by(|left, right| {
            left.0.cmp(&right.0).then_with(|| left.1.total_cmp(&right.1))
        });
        probes.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);

        let pair_count = support_last.saturating_sub(support_first);
        let target_count = target_last.saturating_sub(target_first).saturating_add(1);
        work.charge(pair_count.saturating_mul(probes.len())
            .saturating_add(target_count.saturating_mul(probes.len())))?;
        reserve_solver_items::<Interval>(work, pair_count.saturating_add(1))?;
        let mut held: Option<Interval> = None;
        for at in probes {
            let mut pair_values = Vec::new();
            pair_values.try_reserve_exact(pair_count)
                .map_err(|_| "Unknown: signed inventory pair allocation failed")?;
            for pair in support_first..support_last {
                let low = self.first_lots.checked_add(i64::try_from(pair)
                    .map_err(|_| "signed inventory pair index overflow")?)
                    .ok_or("signed inventory lot index overflow")?;
                let high = low.checked_add(1).ok_or("signed inventory lot index overflow")?;
                if !self.certified_pair_at(at, low, high) {
                    return Err("Unknown: a signed inventory continuation lacks a local strict pair certificate".into());
                }
                let error = self.certified_step_error_at(at, self.start + pair)
                    .filter(|bound| *bound >= 0.0)
                    .ok_or("Unknown: a signed inventory continuation lacks a finite strict pair error")?;
                let point = self.difference_enclosure_on(at, low)?;
                pair_values.push(point.add(Interval::new(-error, error)?)?);
            }

            let width = self.steps.len().saturating_add(1);
            let mut relative = Vec::new();
            relative.try_reserve_exact(width)
                .map_err(|_| "Unknown: signed inventory prefix allocation failed")?;
            relative.resize(width, Interval::point(0.0));
            for pair in origin_index..support_last {
                relative[pair + 1] = relative[pair].add(pair_values[pair - support_first])?;
            }
            for pair in (support_first..origin_index).rev() {
                relative[pair] = relative[pair + 1].sub(pair_values[pair - support_first])?;
            }
            for target in target_first..=target_last {
                let value = relative[target];
                held = Some(held.map_or(value, |current| current.hull(value)));
            }
        }
        held.ok_or_else(|| "Unknown: signed inventory continuation support is empty".into())
    }

    /// Whether a difference between adjacent inventories of `lots` (clipped
    /// to the strip) crosses closed classes far from every boundary: its
    /// value is not known (`FarValues`).
    pub(crate) fn crosses_class(&self, lots: std::ops::RangeInclusive<i64>) -> bool {
        let first = usize::try_from(lots.start().saturating_sub(self.first_lots).max(0)).unwrap_or(usize::MAX);
        let last = usize::try_from(lots.end().saturating_sub(self.first_lots)).map_or(0, |last| last.min(self.steps.len()));
        self.cross.get(first..last).unwrap_or(&[]).iter().any(|&cross| cross)
    }

    #[cfg(test)]
    fn value_on(&self, at: (usize, f64), lots: i64) -> Result<f64> {
        Self::interpolate(at, |node, pre| self.node_value(node, lots, pre))
    }

    pub(crate) fn difference_on(&self, at: (usize, f64), low: i64) -> Result<f64> {
        let pair = self.offset(low)?;
        if pair >= self.steps.len() {
            return Err("Unknown: inventory difference outside the decision's value window".into());
        }
        if self.cross.get(pair).is_none_or(|&crosses_class| crosses_class) {
            return Err("Unknown: inventory difference crosses closed inventory classes".into());
        }
        Self::interpolate(at, |node, pre| self.node_difference(node, low, pre))
    }

    /// Enclose the exact affine read of the published binary64 nodes at
    /// the supplied share. Errors in the share's inputs are separate.
    pub(crate) fn difference_enclosure_on(&self, (node, share): (usize, f64), low: i64) -> Result<Interval> {
        let local_pair = self.offset(low)?;
        if local_pair >= self.steps.len() {
            return Err("Unknown: inventory difference outside the decision's value window".into());
        }
        if self.cross.get(local_pair).is_none_or(|&crosses_class| crosses_class) {
            return Err("Unknown: inventory difference crosses closed inventory classes".into());
        }
        let pair = self.start + local_pair;
        let difference = |node, left_limit| -> Result<Interval> {
            let node = self.global_node(node)?;
            let scores = &self.values.scores[node];
            let next = scores.get(pair + 1).ok_or("inventory difference outside publication")?;
            let value = Interval::point(*next).sub(Interval::point(scores[pair]))?;
            if left_limit {
                let cash = &self.values.settlements[node];
                value.sub(Interval::point(cash[pair + 1]).sub(Interval::point(cash[pair]))?)
            } else {
                Ok(value)
            }
        };
        let left = difference(node, false)?;
        if share == 0.0 {
            return Ok(left);
        }
        let share = Interval::new(share, share)?;
        Interval::point(1.0).sub(share)?.mul(left)?
            .add(share.mul(difference(node + 1, true)?)?)
    }

    /// Bound how much one published adjacent-inventory difference can move
    /// between the point mean read and any admissible mean in a time window
    /// contained by one affine calendar segment.
    pub(crate) fn difference_variation_on(
        &self,
        at: (usize, f64),
        lower: f64,
        upper: f64,
        low: i64,
    ) -> Result<f64> {
        if !(lower.is_finite() && upper.is_finite() && lower <= upper) {
            return Err("invalid time window for an inventory-difference read".into());
        }
        let first = self.segment(lower)?;
        let upper_segment = self.segment(upper)?;
        let (last_segment, endpoint_node) = if upper > lower
            && upper_segment.1 == 0.0
            && upper_segment.0 > 0
        {
            ((upper_segment.0 - 1, 1.0), Some(upper_segment))
        } else {
            (upper_segment, None)
        };
        if first.0 != last_segment.0 {
            return Err("Unknown: conditional time window crosses inventory-value knots".into());
        }
        let center = self.difference_enclosure_on(at, low)?;
        let mut range = self.difference_enclosure_on(first, low)?
            .hull(self.difference_enclosure_on(last_segment, low)?);
        if let Some(endpoint_node) = endpoint_node {
            range = range.hull(self.difference_enclosure_on(endpoint_node, low)?);
        }
        let variation = range.sub(center)?;
        Ok(variation.lower.abs().max(variation.upper.abs()).next_up())
    }

    /// A continuous time cell can collapse to its conditional first moment
    /// only inside a single affine segment. Its upper endpoint has no mass.
    pub(crate) fn affine_average(&self, lower: f64, upper: f64, mean: f64) -> Option<(usize, f64)> {
        if !(lower <= mean && mean <= upper) {
            return None;
        }
        let (node, share) = self.segment(lower).ok()?;
        if lower == upper {
            return Some((node, share));
        }
        let right = *self.nodes.get(node + 1)?;
        if upper > right {
            return None;
        }
        let left = self.nodes[node];
        Some((node, (mean - left) / (right - left)))
    }

    pub(crate) fn curvature_on(&self, at: (usize, f64), lots: i64) -> Result<f64> {
        let state = self.offset(lots)?;
        if state == 0 || state >= self.steps.len() {
            return Err("Unknown: inventory curvature outside the decision's value window".into());
        }
        if self.cross.get(state - 1..state + 1)
            .is_none_or(|pairs| pairs.iter().any(|&crosses_class| crosses_class))
        {
            return Err("Unknown: inventory curvature crosses closed inventory classes".into());
        }
        let width = self.reads.cross.len() - 1;
        Self::interpolate(at, |node, left_limit| {
            let node = self.global_node(node)?;
            Ok(self.reads.curvatures[node * width + self.start + state - 1][usize::from(left_limit)])
        })
    }

    fn interpolate((node, share): (usize, f64), read: impl Fn(usize, bool) -> Result<f64>) -> Result<f64> {
        let left = read(node, false)?;
        if share == 0.0 {
            return Ok(left);
        }
        Ok((1.0 - share) * left + share * read(node + 1, true)?)
    }

    /// Where `value` reads the remaining time: the node at or below it and
    /// the share of the way to the next node, zero at a node itself. Every
    /// inventory reads the same segment at one time, V(n, t) = X(node, n) +
    /// share × (X⁻(node + 1, n) − X(node, n)) with X the node's value and
    /// X⁻ its left limit (`node_value`), so a mixture of V over inventories
    /// at one time is the same read of the mixtures of the two node rows
    /// (#409: the fold over the other side's fills, `select.rs`).
    pub(crate) fn segment(&self, remaining: f64) -> Result<(usize, f64)> {
        let (&low, &high) = (self.nodes.first().ok_or("empty value strip")?, self.nodes.last().ok_or("empty value strip")?);
        if !(low <= remaining && remaining <= high) {
            return Err("Unknown: remaining time outside the decision's value window".into());
        }
        let node = self.nodes.partition_point(|&time| time <= remaining);
        if self.nodes[node - 1] == remaining {
            return Ok((node - 1, 0.0));
        }
        let (left_time, right_time) = (self.nodes[node - 1], self.nodes[node]);
        Ok((node - 1, (remaining - left_time) / (right_time - left_time)))
    }

    /// The value of `lots` at a node of the strip, or its left limit: below
    /// a settlement node the settlement has passed, so the limit is the
    /// node's score less the cash on this state's lots.
    #[cfg(test)]
    fn node_value(&self, node: usize, lots: i64, left_limit: bool) -> Result<f64> {
        let state = self.start + self.offset(lots)?;
        let node = self.global_node(node)?;
        let score = self.values.scores[node][state];
        Ok(if left_limit { score - self.values.settlements[node][state] } else { score })
    }

    pub(crate) fn node_difference(&self, node: usize, low: i64, left_limit: bool) -> Result<f64> {
        let pair = self.offset(low)?;
        if pair == self.steps.len() {
            return Err("Unknown: inventory difference outside the decision's value window".into());
        }
        let index = self.global_node(node)? * self.reads.cross.len() + self.start + pair;
        Ok(self.reads.differences[index][usize::from(left_limit)])
    }

    fn offset(&self, lots: i64) -> Result<usize> {
        usize::try_from(i128::from(lots) - i128::from(self.first_lots)).ok()
            .filter(|&state| state <= self.steps.len())
            .ok_or_else(|| "Unknown: inventory outside the decision's value window".into())
    }

    fn global_node(&self, node: usize) -> Result<usize> {
        self.nodes.get(node).map(|_| self.first + node).ok_or_else(|| "value strip node outside its window".into())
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
    pub largest_reference_drift: f64,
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
    /// The distinct reference cycles' laws (by state, cycle and allocation)
    /// refused as not one law of their cycle by the solve's consistency
    /// checks (the seconds held at the inventories
    /// against the ends' first moments, beyond their rounding): counted
    /// apart, so that a refusal is not read as another cause (#687: 5694
    /// exact laws refused per solve looked like an improvement that ended
    /// early).
    pub inconsistent_laws: usize,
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
    /// Empirical forward error of the M-matrix supersolve plus γ rounding
    /// (final design §9 and §10): an estimate from Hager's κ₁ lower bound and
    /// table interpolation/quadrature, not a strict certificate bound.
    /// Used only as a numerical tolerance gate, never to prove positive edge.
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
    /// Whether the values were published far from every boundary
    /// (`FarValues`: no calendar solved, differences only within a class).
    pub far_from_boundary: bool,
    /// The bound on the transient of the boundary below the read window
    /// (`transient::TransientBound`: v_stop, k, the cycles' length tail,
    /// ‖P_TT^k 1‖, the span, the bound and the window), the reason the
    /// values were not published far from every boundary when they were
    /// not, and under which market law the calendar's precision was set.
    #[serde(deserialize_with = "Option::deserialize")]
    pub transient: Option<super::transient::TransientBound>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub near_boundary: Option<String>,
    /// What became of each transient computed on the whole cycles below the
    /// read window (`InventoryPolicy::responses`): the terminal disposal's
    /// and the unit settlement's band, or why each was not computed. A
    /// band not computed leaves the transient its embedded chain's bound
    /// (`transient`); it is never replaced silently.
    pub response_bands: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub windows_market_parameters_sha256: Option<String>,
    /// The queue calendar's error estimate reached (`kernel::QueueCalendar::
    /// reached`): the largest error a cycle's law carries from its table
    /// reads. Empirical, not a certificate (final design §10: the
    /// collocation's interpolation remainder and time quadrature are
    /// embedded estimates; the kernel publishes their proved parts apart,
    /// `CalendarTables::proved`, and no certified remainder yet). Far from
    /// every boundary, carried from the solve that measured it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub calendar_estimate: Option<f64>,
    /// The largest value error at the clock next to the inventory (the
    /// values the gate's adjacent differences read) on that calendar. It
    /// carries the calendar's empirical part (`TruncationError::
    /// empirical_mass`), so it is an estimate, not a bound.
    #[serde(deserialize_with = "Option::deserialize")]
    pub calendar_value_error: Option<f64>,
    /// The stages that ended at their time or at the solver's resources
    /// rather than at their own end (`SolvePlan`): the queue continuation
    /// (deeper positions incomplete), the scan, the improvement, the
    /// materialization, the calendar values.
    pub budget_stops: Vec<String>,
    /// Every stage as it ran (`SolvePlan::measures`): the next solve weighs
    /// its time shares by them.
    pub stages: Vec<StageMeasure>,
}

impl ReferenceSolveReport {
    pub fn validate(&self) -> Result<()> {
        if self.budget_stops.iter().any(String::is_empty)
            || [self.residual, self.gain_residual, self.forward_error].iter().any(|value| !(value.is_finite() && *value >= 0.0))
            || !(self.condition.is_finite() && self.condition >= 1.0)
            || self.ordering.as_ref().is_some_and(|ordering| !(ordering.largest_reference_drift.is_finite()
                && ordering.largest_reference_drift >= 0.0))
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

    /// The CPU nanoseconds the solve needs at least, from the work its
    /// stages completed (R3 §16.3: the background budget follows the work
    /// done): each stage's need as its run shows it (`StageMeasure::need`),
    /// and a stage that completed nothing at least the CPU it took. Stages
    /// the solve never reached add nothing, so this bounds the need from
    /// below. None when a stage's CPU was not measured.
    pub fn cpu_need_ns(&self) -> Option<u64> {
        let seconds = self.stages.iter()
            .map(|stage| stage.need(None).or_else(|| stage.cpu()))
            .sum::<Option<f64>>()?;
        Some((seconds * 1e9).ceil() as u64)
    }

    /// Keep the coverage of an improvement that ran after this evaluation
    /// but whose policy was not kept (it did not lead the evaluated one
    /// beyond both values' errors, #660 C7): its scan, its rounds, why it
    /// ended, and its stopped stages. The quotes it scanned and valued are
    /// evidence for the published policy (a Wait no scanned quote beat),
    /// however the policy itself came from the evaluation.
    pub fn keep_improvement_coverage(&mut self, improvement: &ReferenceSolveReport) {
        self.scan_complete = improvement.scan_complete;
        self.scanned_quotes = improvement.scanned_quotes;
        self.refused_quotes = improvement.refused_quotes;
        self.improvement_rounds = improvement.improvement_rounds;
        self.improvement_stopped = improvement.improvement_stopped.clone();
        for stop in &improvement.budget_stops {
            if !self.budget_stops.contains(stop) {
                self.budget_stops.push(stop.clone());
            }
        }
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
    /// Each stage and its weight: its CPU need in seconds where the last
    /// solve measured it (`SolvePlan::new`), else its estimate at the
    /// measured rate.
    stages: Vec<(&'static str, f64)>,
    /// Each stage's own estimated work (the unit every solve publishes in
    /// `StageMeasure::estimate`, so measures of different solves compare).
    estimates: Vec<f64>,
    /// CPU seconds per unit of estimated work, from the last solve's stages
    /// that ran to their end; None without one.
    rate: Option<f64>,
    /// Whether each stage's weight is its own measured need.
    measured_need: Vec<bool>,
    next: usize,
    /// The stage begun last: when, the thread's CPU time then, and the
    /// solver work remaining then.
    open: Option<(usize, std::time::Instant, Option<u64>, usize)>,
    /// Per stage, once it ran: its wall and CPU seconds and the solver work
    /// it charged; and the share of its work it completed.
    measured: Vec<(Option<(f64, Option<f64>, f64)>, f64)>,
}

/// How the finite-horizon values of a solve treat the boundaries (#660,
/// R3 §10): the ranking precision the transient of the boundary below the
/// read window must be within for the values to be published far from
/// every boundary (`FarValues`, `transient`); the cycles' length tail the
/// bound reads (`kernel::InventoryReview::cycle_running_bound`), and the
/// model cycle's from its entry; and, near
/// a boundary, the request of the calendar the recursion needs, made once
/// (`calendar_ready`).
pub(crate) struct ValueWindows<'a> {
    pub resolution: f64,
    pub running: std::cell::RefCell<&'a mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>>>,
    /// The length tail of a cycle from its order's entry into the book, in
    /// its parts (`kernel::InventoryReview::model_cycle_tail_parts`: per
    /// time v the Keep phase's Chernoff bound, a rate it decays at past v,
    /// and the Cancel's share never answered): the window of the whole
    /// cycles' reads (`calendar::CycleWindow`), the Post's answer delay read
    /// apart.
    pub cycle_tail: std::cell::RefCell<&'a mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<(f64, f64, f64)>>>,
    /// Requests the calendar by the deadline of the stage it is needed in
    /// (the stage's values are computed after it).
    pub calendar: std::cell::RefCell<&'a mut dyn FnMut(Option<std::time::Instant>, &mut dyn SolverWork) -> Result<()>>,
    pub calendar_ready: std::cell::Cell<bool>,
    /// The calendar was requested and did not finish (`calendar`): values
    /// near a boundary are the long-run reference within the transient
    /// bound, published as their error (in the action difference's budget,
    /// R3 §7, §11).
    pub calendar_failed: std::cell::Cell<bool>,
}

/// A far-from-boundary publication's parts (`InventoryPolicy::far_test`).
#[derive(Clone)]
pub(crate) struct FarParts {
    bound: super::transient::TransientBound,
    constants: Vec<Option<f64>>,
    classes: Vec<Option<usize>>,
    /// States that wait for ever (a closed class of one Wait state): their
    /// line g t + b + d∞ is their value at every time, with no transient.
    exact: Vec<bool>,
    /// Near a boundary, where the calendar recursion may start: the
    /// settlement below the read window, each state's value there (the
    /// previous segment's long-run line and the settlement's cash on its
    /// inventory) and its error (that segment's transient bound carried
    /// there), and per state the closed class of quotes whose constant its
    /// value there lacks (`InventoryValues::unknown_constants`). None when
    /// that boundary is the operating end, or a state's constant there is
    /// neither known nor one class's.
    start: Option<FarStart>,
    /// What became of each transient computed on the whole cycles
    /// (`InventoryPolicy::responses`): its band, or why there is none
    /// (`ReferenceSolveReport::response_bands`).
    bands: Vec<String>,
}

/// A transient computed on the whole cycles (`InventoryPolicy::responses`,
/// `calendar::Band`): from `from` seconds after its boundary on, each
/// state's d = V − g t − b is within `half` of `middle`, plus `tail` per
/// second past it.
struct Response {
    from: f64,
    middle: Vec<f64>,
    half: Vec<f64>,
    tail: f64,
}

/// What every calendar recursion of one policy reads
/// (`InventoryPolicy::calendar_base`).
struct CalendarBase {
    terminal: Vec<f64>,
    holding: Vec<f64>,
    step_seconds: f64,
    window: super::calendar::CycleWindow,
}

/// Where the calendar recursion may start (`FarParts::start`).
#[derive(Clone)]
struct FarStart {
    time: f64,
    values: Vec<f64>,
    errors: Vec<f64>,
    /// States that wait for ever: their line is their value at every time.
    exact: Vec<bool>,
    unknown: Vec<Option<usize>>,
    /// Below it: the previous segment's line b + d∞ per state (g t added
    /// when read) and its transient bounds (`calendar::CalendarStart`).
    line: Vec<f64>,
    below: Vec<(f64, f64)>,
    hull: f64,
}

/// One stage of a reference solve as it ran (`SolvePlan::measures`): its
/// estimate, its wall seconds, the CPU seconds its thread received in them,
/// the solver work it charged (`SolverWork`, the unit of its estimate), and
/// the share of its work it completed (1 unless its time or the solver's
/// resources stopped it). The next solve weighs its stages by their CPU
/// (`SolvePlan::new`): the wall seconds also hold the time the stage stood
/// still for the foreground, the CPU the hypervisor withheld and the
/// preemption by the Trader's other threads, none of which is the stage's
/// own need (R3 §16.3: CPU, steal and stage time measured apart). `None`
/// where the thread's CPU clock could not be read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageMeasure {
    pub stage: String,
    pub estimate: f64,
    pub seconds: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub cpu_seconds: Option<f64>,
    pub charged: f64,
    pub completed: f64,
}

impl StageMeasure {
    /// The stage's measured CPU seconds, when they and its estimate and
    /// share are usable.
    fn cpu(&self) -> Option<f64> {
        self.cpu_seconds.filter(|cpu| cpu.is_finite() && *cpu >= 0.0)
            .filter(|_| self.estimate.is_finite() && self.estimate >= 0.0 && self.completed.is_finite())
    }

    /// The CPU seconds the whole stage needs, as far as this run shows: its
    /// CPU when it ran to its end, its CPU over the share it completed when
    /// its time or the solver's resources stopped it, at least `at_rate` (a
    /// stage that got almost no time measured almost nothing). None when it
    /// completed nothing.
    fn need(&self, at_rate: Option<f64>) -> Option<f64> {
        let cpu = self.cpu()?;
        if self.completed >= 1.0 {
            Some(cpu)
        } else if self.completed > 0.0 {
            Some((cpu / self.completed).max(at_rate.unwrap_or(0.0)))
        } else {
            None
        }
    }
}

impl SolvePlan {
    /// The plan of `stages` (each with its estimated work), weighed by the
    /// CPU the stages of the last solve took as they ran, `last` (#660 C2,
    /// C6; R3 §16.3 adaptive budget):
    /// - the rate, CPU seconds per unit of estimate, is the CPU of the last
    ///   solve's stages that ran to their end over their estimates (each
    ///   solve publishes its own estimates, never its weights, so the rate
    ///   is in one unit across solves);
    /// - a stage needs what `StageMeasure::need` reads from its last run;
    /// - any other stage needs its estimate at the rate.
    /// Without a rate the weights are the estimates. A stage's share of the
    /// wall time left is its CPU need among those of the stages still to
    /// run: at whatever rate the host delivers over the rest of the solve,
    /// each stage then gets the wall time its need takes at that rate.
    pub fn new(deadline: Option<std::time::Instant>, stages: Vec<(&'static str, f64)>, last: &[StageMeasure]) -> Result<Self> {
        if stages.is_empty() || stages.iter().any(|(_, work)| !(work.is_finite() && *work >= 0.0))
            || stages.iter().enumerate().any(|(at, (name, _))| stages[..at].iter().any(|(other, _)| other == name))
        {
            return Err("invalid reference solve plan".into());
        }
        let (seconds, estimates) = last.iter().filter(|measure| measure.completed >= 1.0)
            .filter_map(|measure| Some((measure.cpu()?, measure.estimate)))
            .fold((0.0, 0.0), |(seconds, estimates), (cpu, estimate)| (seconds + cpu, estimates + estimate));
        let rate = (seconds > 0.0 && estimates > 0.0).then(|| seconds / estimates);
        let mut weighed = Vec::with_capacity(stages.len());
        let mut measured_need = Vec::with_capacity(stages.len());
        for &(name, estimate) in &stages {
            let at_rate = rate.map(|rate| estimate * rate);
            let need = last.iter().find(|measure| measure.stage == name).and_then(|measure| measure.need(at_rate));
            measured_need.push(need.is_some() && rate.is_some());
            weighed.push((name, match (need, at_rate) {
                (Some(need), Some(_)) => need,
                (_, Some(at_rate)) => at_rate,
                (_, None) => estimate,
            }));
        }
        let measured = vec![(None, 1.0); stages.len()];
        Ok(Self {
            deadline, estimates: stages.iter().map(|(_, estimate)| *estimate).collect(), stages: weighed, rate,
            measured_need, next: 0, open: None, measured,
        })
    }

    fn close(&mut self, work: &dyn SolverWork) {
        if let Some((at, started, cpu_started, remaining)) = self.open.take() {
            let cpu = cpu_started.zip(thread_cpu_ns()).map(|(from, to)| to.saturating_sub(from) as f64 / 1e9);
            self.measured[at].0 = Some((started.elapsed().as_secs_f64(), cpu, remaining.saturating_sub(work.remaining()) as f64));
        }
    }

    /// The share of its work a stage completed (its time or the solver's
    /// resources stopped it there).
    pub fn complete(&mut self, stage: &str, share: f64) {
        if let Some(at) = self.stages.iter().position(|(name, _)| *name == stage) {
            self.measured[at].1 = share.clamp(0.0, 1.0);
        }
    }

    /// The stages that ran, as they ran (`StageMeasure`), the last closed.
    pub fn measures(&mut self, work: &dyn SolverWork) -> Vec<StageMeasure> {
        self.close(work);
        self.stages.iter().zip(&self.estimates).zip(&self.measured).filter_map(|(((name, _), estimate), (ran, completed))| ran.map(|(seconds, cpu_seconds, charged)| StageMeasure {
            stage: (*name).to_owned(), estimate: *estimate, seconds, cpu_seconds, charged, completed: *completed,
        })).collect()
    }

    /// Begin `stage`, a stage at or after the next one: the time it ends.
    pub fn begin(&mut self, stage: &str, work: &dyn SolverWork) -> Result<Option<std::time::Instant>> {
        let at = self.stages[self.next..].iter().position(|(name, _)| *name == stage)
            .map(|offset| self.next + offset).ok_or("reference solve stage out of its plan's order")?;
        self.next = at + 1;
        self.close(work);
        self.open = Some((at, std::time::Instant::now(), thread_cpu_ns(), work.remaining()));
        let total: f64 = self.stages[at..].iter().map(|(_, work)| work).sum();
        let share = if total > 0.0 { self.stages[at].1 / total } else { 1.0 / (self.stages.len() - at) as f64 };
        let now = std::time::Instant::now();
        Ok(self.deadline.map(|deadline| now + deadline.saturating_duration_since(now).mul_f64(share)))
    }

    /// Replace the estimate of a stage not yet begun, once its size is known
    /// (the scan and the improvement, after the candidates). A stage weighed
    /// by its own measured need keeps that weight.
    pub fn reestimate(&mut self, stage: &str, work: f64) -> Result<()> {
        let at = self.stages[self.next..].iter().position(|(name, _)| *name == stage)
            .map(|offset| self.next + offset).ok_or("reference solve stage already begun or not planned")?;
        if !(work.is_finite() && work >= 0.0) {
            return Err("invalid reference solve stage estimate".into());
        }
        self.estimates[at] = work;
        if !self.measured_need[at] {
            self.stages[at].1 = self.rate.map_or(work, |rate| work * rate);
        }
        Ok(())
    }

    /// Whether `stage` is planned and not yet begun.
    pub fn plans(&self, stage: &str) -> bool {
        self.stages[self.next..].iter().any(|(name, _)| *name == stage)
    }

    /// The stages and their estimated work, for the solve's log.
    pub fn stages(&self) -> &[(&'static str, f64)] {
        &self.stages
    }
}

/// `InventoryValues::statistical_residual` from the line's evaluation per
/// state (`calendar::CalendarOutput::residuals`) and, near a boundary, the
/// recursion's largest and sum over its evaluations: the largest of both,
/// and the mean over the recursion's evaluations (else over the quoting
/// states the line evaluated).
fn statistical(line: &[f64], recursion: Option<((f64, f64), usize)>) -> (f64, f64) {
    let quoting: Vec<f64> = line.iter().copied().filter(|part| *part > 0.0).collect();
    let line_largest = quoting.iter().copied().fold(0.0_f64, f64::max);
    let line_mean = if quoting.is_empty() { 0.0 } else { quoting.iter().sum::<f64>() / quoting.len() as f64 };
    let statistical = match recursion {
        Some(((largest, sum), evaluations)) if evaluations > 0 => (largest.max(line_largest), sum / evaluations as f64),
        _ => (line_largest, line_mean),
    };
    eprintln!("inventory values: statistical part of the cycles' local residual (the answer laws' resolution, published apart): largest {:.3e}, mean {:.3e}",
        statistical.0, statistical.1);
    statistical
}

/// The two horizons include the same settlement time and cash. Only the
/// portion strictly between the horizons can affect their difference.
fn funding_inclusion_difference(
    [early, late]: [u64; 2],
    anchor: u64,
    closing: u64,
    opening: u64,
) -> Result<Interval> {
    if early > late || closing > opening {
        return Err("invalid Funding inclusion support".into());
    }
    // Positive horizons use a single inclusion threshold for both reads.
    // The extra nanosecond allows the settlement instant itself to be open.
    let first_threshold = u128::from(closing);
    let last_threshold = u128::from(opening) + 1;
    // Zero includes the disposal atom when settlement can be at the end.
    // Include the first positive horizon to capture this discontinuity.
    let horizons = [early, early.max(1).min(late), late];
    let included = |time: u64, threshold| {
        if (time == 0 && closing == 0) || u128::from(time) >= threshold { 1 } else { 0 }
    };
    let mut lower = 1_i32;
    let mut upper = -1_i32;
    for time in horizons {
        // Between these thresholds neither indicator can change.
        for threshold in [first_threshold, u128::from(time) + 1, u128::from(anchor) + 1] {
            if (first_threshold..=last_threshold).contains(&threshold) {
                let difference = included(time, threshold) - included(anchor, threshold);
                lower = lower.min(difference);
                upper = upper.max(difference);
            }
        }
    }
    Interval::new(f64::from(lower), f64::from(upper))
}

fn wait_difference_interval(
    terminal: &[Option<Interval>],
    holding: &[Option<Interval>],
    funding: &[InventoryFunding],
    pair: usize,
    time: f64,
    after_settlement: bool,
) -> Option<Interval> {
    let mut difference = terminal.get(pair + 1)?.as_ref()?.sub(terminal.get(pair)?.as_ref().copied()?).ok()?;
    let holding_difference = holding.get(pair + 1)?.as_ref()?.sub(holding.get(pair)?.as_ref().copied()?).ok()?;
    difference = difference.add(holding_difference.mul(Interval::point(time)).ok()?).ok()?;
    for settlement in funding {
        let cash = settlement.cash_by_state.get(pair + 1)?.sub(*settlement.cash_by_state.get(pair)?).ok()?;
        // `remaining_seconds` is the latest settlement time in the remaining-time
        // coordinate. The earlier wall-clock endpoint has more time remaining,
        // `earliest_remaining_seconds`. A value at `time` includes this cash
        // only when the settlement is inside its forward horizon. At the
        // singleton endpoint, the calendar's after-settlement node includes it
        // and its before-settlement left limit does not.
        let paid = time > settlement.earliest_remaining_seconds
            || (after_settlement
                && time == settlement.earliest_remaining_seconds);
        let unpaid = time < settlement.remaining_seconds
            || (!after_settlement
                && time == settlement.remaining_seconds);
        if paid {
            difference = difference.add(cash).ok()?;
        } else if !unpaid {
            difference = difference.add(cash.hull(Interval::point(0.0))).ok()?;
        }
    }
    Some(difference)
}

fn interval_point_error(interval: Interval, point: f64) -> Option<f64> {
    let error = interval.sub(Interval::point(point)).ok()?;
    let bound = error.lower.abs().max(error.upper.abs());
    bound.is_finite().then_some(bound)
}

fn calendar_interpolation_rounding(left_time: f64, right_time: f64, left: f64, right: f64) -> Option<f64> {
    let duration = Interval::point(right_time).sub(Interval::point(left_time)).ok()?;
    if duration.lower <= 0.0 {
        return None;
    }
    let time_scale = left_time.abs().max(right_time.abs());
    let unit_roundoff = f64::EPSILON / 2.0;
    let least = f64::from_bits(1);

    // Both subtractions used to form the interpolation share have absolute
    // error at most u(|a| + |b|) + η. Bound their errors by one common value.
    let time_subtraction_error = Interval::point(unit_roundoff)
        .mul(Interval::point(2.0 * time_scale)).ok()?
        .add(Interval::point(least)).ok()?.upper;
    // The rounded denominator stays above this value. If it cannot be shown
    // positive, the interval is too ill-conditioned to certify here.
    let denominator = Interval::point(duration.lower)
        .sub(Interval::point(time_subtraction_error)).ok()?.lower;
    if denominator <= 0.0 {
        return None;
    }
    let share_error = Interval::point(2.0 * time_subtraction_error)
        .div_positive(Interval::point(denominator)).ok()?
        .add(
            Interval::point(unit_roundoff)
                .mul(
                    Interval::point(duration.upper)
                        .add(Interval::point(time_subtraction_error)).ok()?,
                ).ok()?
                .div_positive(Interval::point(denominator)).ok()?,
        ).ok()?
        .add(Interval::point(least)).ok()?.upper;
    let complement_error = Interval::point(share_error)
        .add(
            Interval::point(unit_roundoff)
                .mul(
                    Interval::point(2.0)
                        .add(Interval::point(share_error)).ok()?,
                ).ok()?,
        ).ok()?
        .add(Interval::point(least)).ok()?.upper;

    // The interpolator rounds 1 − share, two products, and their sum. The
    // coefficients below cover those operations plus the bounded share
    // error, relative to the exact chord of the stored endpoint values.
    let left_coefficient = Interval::point(complement_error)
        .add(
            Interval::point(2.0 * unit_roundoff)
                .mul(
                    Interval::point(1.0)
                        .add(Interval::point(complement_error)).ok()?,
                ).ok()?,
        ).ok()?.upper;
    let right_coefficient = Interval::point(share_error)
        .add(
            Interval::point(2.0 * unit_roundoff)
                .mul(
                    Interval::point(1.0)
                        .add(Interval::point(share_error)).ok()?,
                ).ok()?,
        ).ok()?.upper;
    let arithmetic = Interval::point(left_coefficient)
        .mul(Interval::point(left.abs())).ok()?
        .add(
            Interval::point(right_coefficient)
                .mul(Interval::point(right.abs())).ok()?,
        ).ok()?
        .add(Interval::point(least).mul(Interval::point(4.0)).ok()?).ok()?;
    arithmetic.upper.is_finite().then_some(arithmetic.upper)
}

impl InventoryPolicy {
    fn terminal_value_vectors(&self) -> Result<Vec<ValueVector>> {
        self.states.iter().enumerate().map(|(index, state)| {
            let mut terminal = state.disposal.clone();
            for settlement in self.funding.iter().filter(|settlement| settlement.remaining_seconds <= 0.0) {
                let cash = settlement.cash_by_state.get(index)
                    .copied()
                    .ok_or("terminal Funding does not cover the inventory lattice")?;
                terminal.profit = terminal.profit.add(cash)?;
            }
            terminal.validate()?;
            Ok(terminal)
        }).collect()
    }

    /// Values of the fixed published policy on the finite calendar (#407 K6,
    /// final design §10): from the authorized terminal disposal at t = 0,
    /// each Funding settlement paid at its own time on the inventory held
    /// then, under the published laws, by the renewal equation of each
    /// quote's cycle truncated at the calendar nodes
    /// (`calendar::calendar_values`): no sojourn law is assumed. A state that
    /// waits keeps its inventory and accrues its holding reward.
    ///
    /// Published: the calendar times the live decision can read, from the
    /// last one at or below the longest supported review window
    /// (`earliest_clock` less `window`) to `now` (final
    /// design §16.3: no repeated full payloads), each state's value and its
    /// own error at every node (`InventoryValues::value_errors`). Also
    /// returns V and ∂V/∂t at `now`, and why the recursion stopped early if
    /// it did.
    /// The far part of the values' errors (`calendar::CalendarOutput::
    /// residuals`: the line's own residual R[L], which the calendar's error
    /// system does not carry): with `residuals[0]` (as published) its error
    /// is γ t + β + h (`smdp::difference_bounds`), t from the operating end
    /// (a settlement does not change the kernel), h from −(γ t + β) there.
    /// Returns per adjacent pair the bound on its difference at one time
    /// (Σ|ΔD|ρ̄ and the class's spread of β), and per state its common
    /// rate |γ| and spread: a value's own error adds |γ| t + spread, a
    /// difference at one time only the pair's (γ t cancels in a class).
    /// Missing bounds retain the domain of the fixed-policy calculation.
    fn far_error(
        &self, laws: &[&super::smdp::ReviewLaw], solution: &super::smdp::Solution, residuals: &[Vec<f64>; 3], work: &mut dyn SolverWork,
    ) -> Result<(Vec<Option<f64>>, Vec<Option<f64>>, Vec<Option<f64>>)> {
        let count = self.states.len();
        let quoting = |at: usize| self.states[at].reference_action.is_some();
        let widest = |values: &[Option<f64>]| values.iter().flatten().copied().fold(0.0_f64, f64::max);
        let mut published = None;
        for (name, residuals) in [("as published", &residuals[0]), ("without the Cancel answer steps", &residuals[1])] {
            let (pairs, rates, spreads) = super::smdp::difference_bounds(laws, solution, residuals, work)?;
            let largest = (0..count.saturating_sub(1)).filter(|&at| quoting(at) || quoting(at + 1))
                .filter_map(|at| pairs[at].map(|bound| (bound, self.states[at].lots))).fold((0.0_f64, 0i64), |best, next| if next.0 > best.0 { next } else { best });
            eprintln!("inventory values: far error, residuals {name}: largest ρ̄ {:.3e}, Σ|ΔD|ρ̄ {:.3e} (pair at {} lots), common rate |γ| ≤ {:.3e}/s, class spread of β {:.3e}",
                (0..count).filter(|&at| quoting(at)).map(|at| residuals[at]).fold(0.0_f64, f64::max), largest.0, largest.1, widest(&rates), widest(&spreads));
            if published.is_none() {
                published = Some((pairs, rates, spreads));
            }
        }
        let (pairs, rates, spreads) = published.ok_or("inventory values lack the far error's bounds")?;
        let relative = pairs.windows(2).enumerate().map(|(at, pair)| {
            let total = (pair[0]? + spreads[at]?.max(spreads[at + 1]?)).next_up();
            total.is_finite().then_some(total)
        }).collect();
        Ok((relative, rates, spreads))
    }

    /// The widest window of times a settlement can happen in, seconds
    /// before its latest (`calendar::CalendarInputs::funding_window`).
    fn funding_window(&self) -> f64 {
        self.funding.iter().map(|cash| (cash.earliest_remaining_seconds - cash.remaining_seconds).max(0.0)).fold(0.0_f64, f64::max)
    }

    /// Bound the change in a fixed reference policy's cash over its horizon.
    /// Each settlement is paid at most once, at a reachable inventory on
    /// the policy lattice. Averaging over paths cannot exceed the sum of
    /// the worst per-settlement discrepancies.
    fn funding_cash_error(&self, work: &mut dyn SolverWork) -> Result<Interval> {
        let mut error = Interval::point(0.0);
        for settlement in &self.funding {
            work.charge(self.states.len())?;
            let mut worst = 0.0_f64;
            for (state, cash) in self.states.iter().zip(&settlement.cash_by_state) {
                let discrepancy = cash.sub(Interval::point(settlement.cash.at(state.lots)))?;
                worst = worst.max(discrepancy.lower.abs()).max(discrepancy.upper.abs());
            }
            error = error.add(Interval::point(worst))?;
        }
        Ok(error)
    }

    /// Strict local reads for adjacent states whose published action is
    /// Wait. Their finite-horizon value is terminal value plus holding flow
    /// and settled Funding, so this bypasses the empirical quote-calendar
    /// residual entirely. Timing uncertainty inside a Funding window is
    /// carried as a possible signed cash jump.
    fn strict_wait_step_errors(
        &self,
        constraints: &OperatingConstraints,
        nodes: &[f64],
        scores: &[Vec<f64>],
        settlements: &[Vec<f64>],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<Vec<Option<f64>>>> {
        let segments = nodes.len().saturating_sub(1);
        let pairs = self.states.len().saturating_sub(1);
        if scores.len() != nodes.len() || settlements.len() != nodes.len()
            || scores.iter().any(|row| row.len() != self.states.len())
            || settlements.iter().any(|row| row.len() != self.states.len())
        {
            return Err("invalid inputs for strict Wait value reads".into());
        }
        if segments == 0 || !self.states.windows(2).any(|pair| {
            pair[0].reference_action.is_none() && pair[1].reference_action.is_none()
        }) {
            return Ok(Vec::new());
        }
        let cells = segments.checked_mul(pairs).ok_or("strict Wait error table size overflow")?;
        work.charge(cells.saturating_mul(self.funding.len().saturating_add(6)))?;
        reserve_solver_items::<Vec<Option<f64>>>(work, segments)?;
        reserve_solver_items::<Option<f64>>(work, cells)?;

        let terminal: Vec<Option<Interval>> = self.states.iter().zip(&self.terminal_points)
            .map(|(state, point)| point.as_ref().and_then(|_| constraints.score(&state.disposal).ok()))
            .collect();
        let holding: Vec<Option<Interval>> = self.states.iter().map(|state| {
            state.wait_rate_bounds.map(|bounds| {
                bounds.hull(Interval::point(state.wait.0 / state.wait.1))
            })
        }).collect();
        let mut certificates = Vec::new();
        certificates.try_reserve_exact(segments)
            .map_err(|_| "Unknown: strict Wait error table allocation failed")?;

        for segment in 0..segments {
            let mut row = Vec::new();
            row.try_reserve_exact(pairs)
                .map_err(|_| "Unknown: strict Wait error row allocation failed")?;
            row.resize(pairs, None);
            let (left_time, right_time) = (nodes[segment], nodes[segment + 1]);
            for pair in 0..pairs {
                if self.states[pair].reference_action.is_some()
                    || self.states[pair + 1].reference_action.is_some()
                {
                    continue;
                }
                let point_read = |node: usize, after_settlement: bool| -> Option<f64> {
                    let mut difference = scores[node][pair + 1] - scores[node][pair];
                    if !after_settlement {
                        let cash = settlements[node][pair + 1] - settlements[node][pair];
                        difference -= cash;
                    }
                    difference.is_finite().then_some(difference)
                };
                let (Some(left_interval), Some(left_point)) = (
                    wait_difference_interval(
                        &terminal, &holding, &self.funding, pair, left_time, true,
                    ),
                    point_read(segment, true),
                ) else {
                    continue;
                };
                let (Some(right_interval), Some(right_point)) = (
                    wait_difference_interval(
                        &terminal, &holding, &self.funding, pair, right_time, false,
                    ),
                    point_read(segment + 1, false),
                ) else {
                    continue;
                };
                let (Some(left_error), Some(right_error)) = (
                    interval_point_error(left_interval, left_point),
                    interval_point_error(right_interval, right_point),
                ) else {
                    continue;
                };

                let mut uncertain_jumps = Interval::point(0.0);
                for cash in &self.funding {
                    // Include a zero-width settlement at either endpoint.
                    // The calendar stores the post-settlement value at a
                    // node, while the segment's right endpoint is otherwise
                    // checked against its pre-settlement left limit. At the
                    // final node there is no following segment to carry the
                    // post-settlement jump into the certificate.
                    if cash.earliest_remaining_seconds >= left_time
                        && cash.remaining_seconds <= right_time
                    {
                        let change = cash.cash_by_state[pair + 1].sub(cash.cash_by_state[pair])?;
                        let magnitude = change.lower.abs().max(change.upper.abs());
                        uncertain_jumps = uncertain_jumps.add(Interval::point(magnitude))?;
                    }
                }
                let rounding = calendar_interpolation_rounding(
                    left_time,
                    right_time,
                    left_point,
                    right_point,
                );
                let Some(rounding) = rounding else { continue };
                let bound = Interval::point(left_error.max(right_error))
                    .add(uncertain_jumps)?
                    .add(Interval::point(rounding))?;
                if bound.upper.is_finite() {
                    row[pair] = Some(bound.upper);
                }
            }
            certificates.push(row);
        }
        Ok(certificates)
    }

    #[allow(clippy::too_many_arguments)]
    fn finite_horizon_values(
        &self, horizon: f64, now: f64, earliest_clock: f64, window: f64, laws: &[&super::smdp::ReviewLaw],
        allocations: &[Option<super::kernel::CycleAllocation>], solution: &super::smdp::Solution,
        constraints: &OperatingConstraints, windows: &ValueWindows<'_>, parts: Option<FarParts>, far: bool, deadline: Option<std::time::Instant>, work: &mut dyn SolverWork,
    ) -> Result<(InventoryValues, Vec<f64>, Vec<f64>, Vec<Option<(f64, f64)>>, (Option<String>, f64, Option<super::transient::TransientBound>))> {
        use super::calendar::{CalendarInputs, FundingCash, calendar_values};
        let count = self.states.len();
        if !horizon.is_finite() || horizon <= 0.0 || !(now > 0.0 && now <= horizon) || laws.len() != count
            || !(0.0 <= earliest_clock && earliest_clock <= now)
            || !(window.is_finite() && window > 0.0)
        {
            return Err("invalid finite-horizon publication".into());
        }
        let low = (earliest_clock - window).max(0.0);
        reserve_solver_items::<Option<Interval>>(work, count)?;
        let strict_wait_rates = self.states.iter().map(|state| {
            if state.reference_action.is_none() {
                state.wait_rate_bounds
            } else {
                None
            }
        }).collect();
        let (far, clamp) = if far { (parts, None) } else { (None, parts) };
        if let Some(parts) = far {
            // Far from every boundary (`FarValues`, `transient`): the read
            // window starts past the transient of the boundary below it.
            let FarParts { bound, constants, classes, exact, .. } = parts;
            let error = bound.bound;
            // The far part (`far_error`), from one evaluation of the line on
            // the calendar's cycles.
            let CalendarBase { terminal, holding, step_seconds, window: cycle_window } = self.calendar_base(horizon, now, laws, constraints, windows, work)?;
            let line_inputs = CalendarInputs {
                lots: self.states.iter().map(|state| state.lots).collect(), actions: self.calendar_actions(allocations)?, holding: &holding,
                terminal: &terminal, funding: Vec::new(), funding_window: 0.0, request_weight: constraints.resources[super::reward::REQUESTS],
                capital_weight: constraints.resources[super::reward::CAPITAL_SECONDS], gain: &solution.gain, bias: &solution.bias,
                step_seconds, window: cycle_window, resolution: windows.resolution, start: None, band: None,
            };
            let residuals = super::calendar::line_residuals(&line_inputs, now, work)?;
            let (relative, common_rate, common_spread) = self.far_error(laws, solution, &residuals, work)?;
            // Per state: a state that waits for ever is its line exactly.
            let errors: Vec<f64> = exact.iter().map(|&exact| if exact { 0.0 } else { error }).collect();
            let score = |time: f64| -> Vec<f64> {
                (0..count).map(|at| solution.gain[at] * time + solution.bias[at] + constants[at].unwrap_or(0.0)).collect()
            };
            let at_now = score(now);
            eprintln!("inventory values far from every boundary: [{low:.0}, {now:.0}] s, {:.0} s past the boundary at {:.0} s; k {} (v_stop {:.3} s, running {:.3e}), unabsorbed {:.3e}, span {:.3e}, bound {error:.3e}, window {:?}; {} states with a known constant, {} without one and without one class",
                bound.elapsed, bound.boundary, bound.steps, bound.v_stop, bound.running, bound.unabsorbed, bound.span, bound.window,
                constants.iter().filter(|constant| constant.is_some()).count(),
                (0..count).filter(|&at| constants[at].is_none() && classes[at].is_none()).count());
            let values = InventoryValues {
                horizon, lots: self.states.iter().map(|state| state.lots).collect(),
                nodes: vec![low, now], scores: vec![score(low), at_now.clone()],
                terminal_values: self.terminal_value_vectors()?, errors: vec![errors.clone()],
                // Lines: no difference departs from its chord.
                segment_errors: vec![errors.clone()], pair_bands: vec![vec![0.0; count.saturating_sub(1)]],
                value_errors: vec![errors; 2], settlements: vec![vec![0.0; count]; 2],
                clock_floor: earliest_clock, reference_error: vec![0.0; count], relative,
                strict_step_errors: Vec::new(), strict_wait_rates,
                // A far value is read at any time: its gain carries the far
                // part's common rate beside its own certified error.
                common_rate: common_rate.clone(), common_spread,
                statistical_residual: statistical(&residuals[2], None),
                far: Some(FarValues {
                    constants, classes, gain: solution.gain.clone(), bias: solution.bias.clone(),
                    gain_error: solution.gain_error,
                    transient: bound.clone(), bound: error,
                }),
                unknown_constants: None,
                reads: Default::default(),
            };
            return Ok((values, at_now, solution.gain.clone(), vec![None; count], (None, 1.0, Some(bound))));
        }
        let funding = self.funding.iter().map(|settlement| {
            let cash = if settlement.cash.is_linear() {
                FundingCash::Linear(settlement.cash.per_long_lot)
            } else {
                FundingCash::Conditional(settlement.cash.clone())
            };
            (settlement.remaining_seconds, cash)
        }).collect();
        let started = clamp.as_ref().and_then(|parts| parts.start.as_ref()).filter(|start| start.time <= low);
        let unknown_constants = started.map(|start| start.unknown.clone()).filter(|unknown| unknown.iter().any(Option::is_some));
        let CalendarBase { terminal, holding, step_seconds, window: cycle_window } =
            self.calendar_base(horizon, now - started.map_or(0.0, |start| start.time), laws, constraints, windows, work)?;
        let actions = self.calendar_actions(allocations)?;
        let inputs = CalendarInputs {
            lots: self.states.iter().map(|state| state.lots).collect(), actions, holding: &holding, terminal: &terminal, funding,
            funding_window: self.funding_window(),
            request_weight: constraints.resources[super::reward::REQUESTS],
            capital_weight: constraints.resources[super::reward::CAPITAL_SECONDS],
            gain: &solution.gain, bias: &solution.bias, step_seconds, window: cycle_window.clone(), resolution: windows.resolution,
            // Near a boundary the recursion starts at the settlement below
            // the read window (the segment's transient bound carried as its
            // error), not at the operating end.
            start: started.map(|start| super::calendar::CalendarStart {
                time: start.time, values: start.values.clone(), errors: start.errors.clone(),
                line: start.line.clone(), below: start.below.clone(), exact: start.exact.clone(),
                lacking: start.unknown.iter().map(Option::is_some).collect(), hull: start.hull,
            }),
            band: None,
        };
        let mut output = calendar_values(&inputs, horizon, now, low, deadline, work)?;
        let (relative, common_rate, common_spread) = self.far_error(laws, solution, &output.residuals, work)?;
        // Each error within its trivial bound (`transient`): the transient
        // after the boundary below the read window never exceeds the span S
        // at it, so the true V is within S of the long-run line
        // A = g t + b + d∞ where d∞ is known, and a computed value's error
        // within its distance from A plus S.
        // (The parts are of the boundary below the read window: with a
        // settlement inside it the line above that is another.)
        let settled_inside = self.funding.iter().any(|cash| low < cash.remaining_seconds && cash.remaining_seconds <= now);
        if let Some(parts) = clamp.as_ref().filter(|_| !settled_inside) {
            let span = parts.bound.span;
            let mut segment = vec![f64::INFINITY; count];
            for (node, (&time, scores)) in output.nodes.iter().zip(&output.scores).enumerate() {
                let mut trivial = vec![f64::INFINITY; count];
                for at in 0..count {
                    if let Some(constant) = parts.constants[at] {
                        let line = solution.gain[at] * time + solution.bias[at] + constant;
                        trivial[at] = (scores[at] - line).abs() + span;
                        let error = &mut output.value_errors[node][at];
                        *error = error.min(trivial[at]);
                    }
                }
                if node > 0 {
                    for at in 0..count {
                        // The trivial bound is of the true value from the
                        // published chord (the line within the span); a
                        // state's own error in `segment_errors` is from its
                        // computed values inside the segment, which stand
                        // off that chord by its band less its own error
                        // (`CalendarOutput::errors`): clamped, the own
                        // error carries that distance too.
                        let off = (output.errors[node - 1][at] - output.segment_errors[node - 1][at]).max(0.0);
                        let error = &mut output.errors[node - 1][at];
                        *error = error.min(segment[at].max(trivial[at]));
                        let own = &mut output.segment_errors[node - 1][at];
                        *own = own.min(segment[at].max(trivial[at]) + off);
                    }
                }
                segment = trivial;
            }
        }
        let largest = output.value_errors.iter().flatten().copied().fold(0.0_f64, f64::max);
        eprintln!("inventory calendar values: {} times over {horizon:.0} s (cycle window {:.3} s, tail {:.3e}, {:.3e} s past it, {:.3e} with no end read); published {} nodes over [{:.0}, {now:.0}] s {step_seconds:.3} s apart, largest value error there {largest:.3e}",
            output.times, cycle_window.seconds, cycle_window.mass, cycle_window.beyond_seconds, cycle_window.unresolved,
            output.nodes.len(), output.nodes[0]);
        if output.evaluations > 0 {
            // The whole cycles' local residual by source, per evaluation
            // (#407: the error's sources, not only its size).
            let each = output.evaluations as f64;
            eprintln!("inventory calendar values: {} whole-cycle evaluations in {:.1} s; mean local residual by source: {}",
                output.evaluations, output.whole_seconds,
                super::calendar::SOURCE_NAMES.iter().zip(&output.sources).map(|(name, total)| format!("{name} {:.3e}", total / each))
                    .collect::<Vec<_>>().join(", "));
        }
        // Quote-calendar bands include empirical interpolation and
        // quadrature estimates, so they cannot publish strict certificates.
        // The analytical Wait producer covers only adjacent Wait states and
        // carries exact terminal, holding, settlement-window and rounding
        // bounds. Every other pair remains Unknown until the quote-cycle
        // remainder is enclosed by a strict proof.
        let strict_step_errors = self.strict_wait_step_errors(
            constraints,
            &output.nodes,
            &output.scores,
            &output.settlements,
            work,
        )?;
        let values = InventoryValues {
            horizon, lots: self.states.iter().map(|state| state.lots).collect(),
            nodes: output.nodes, scores: output.scores,
            terminal_values: self.terminal_value_vectors()?, errors: output.errors,
            segment_errors: output.segment_errors, pair_bands: output.pair_bands,
            value_errors: output.value_errors, settlements: output.settlements,
            clock_floor: earliest_clock,
            // Set by the caller from the reference it publishes these with.
            reference_error: vec![0.0; count], relative, common_rate, common_spread,
            strict_step_errors,
            strict_wait_rates,
            statistical_residual: statistical(&output.residuals[2], Some((output.statistical, output.evaluations))),
            far: None,
            unknown_constants,
            reads: Default::default(),
        };
        Ok((values, output.at_now, output.slope, output.advantages, (None, 1.0, None)))
    }

    /// The calendar's actions: each published quote's cycle with the
    /// allocation of its acceptance the policy is published at.
    fn calendar_actions<'a>(&'a self, allocations: &'a [Option<super::kernel::CycleAllocation>]) -> Result<Vec<super::calendar::CalendarAction<'a>>> {
        use super::calendar::CalendarAction;
        self.states.iter().zip(allocations).map(|(state, allocation)| {
            match (state.reference_action.as_ref().and_then(|quote| quote.cycle.as_deref()), allocation) {
                (Some(cycle), Some(allocation)) => Ok(CalendarAction::Quote(cycle, allocation)),
                (Some(_), None) => Err(String::from("a published quote has no allocation of its acceptance")),
                (None, _) => Ok(CalendarAction::Wait),
            }
        }).collect()
    }

    /// What every calendar recursion of the policy `laws` reads
    /// (`calendar::CalendarInputs`): the terminal disposal's scores, the
    /// holding rewards, the calendar step (each state's mean time between
    /// inventory changes under its published law, the shortest), and the
    /// window of a whole cycle's reads for a recursion over `span` seconds.
    fn calendar_base(
        &self, horizon: f64, span: f64, laws: &[&super::smdp::ReviewLaw], constraints: &OperatingConstraints, windows: &ValueWindows<'_>,
        work: &mut dyn SolverWork,
    ) -> Result<CalendarBase> {
        let terminal = self.states.iter().zip(&self.terminal_points).map(|(state, terminal)| terminal.as_ref()
            .and_then(|terminal| point_score(constraints, terminal))
            .ok_or_else(|| format!("Unknown: the terminal disposal of {} lots has no point law", state.lots)))
            .collect::<Result<Vec<f64>>>()?;
        let holding: Vec<f64> = self.states.iter().map(|state| state.wait.0 / state.wait.1).collect();
        let step_seconds = laws.iter().enumerate().filter_map(|(at, law)| {
            let moves: f64 = law.successors.iter().filter(|&&(target, _)| target != at).map(|&(_, probability)| probability).sum();
            (moves > 0.0).then(|| law.seconds / moves)
        }).fold(horizon, f64::min);
        // The window of a whole cycle's reads (`calendar::CycleWindow`): the
        // cycles' length tail at the review's step doubled to the horizon,
        // cut where its mass, over the cycles of the recursion's span,
        // moves a value by less than a quarter of what the ranking resolves
        // across the terminal disposal's range (the same quarter the
        // calendar's precision takes, `kernel::CalendarRequest`); the
        // tail's seconds past it are summed over the later times read, and
        // what is left at the last has no end read.
        let quoting = self.states.iter().any(|state| state.reference_action.is_some());
        let window = if quoting {
            let first = laws.iter().map(|law| law.seconds).fold(f64::INFINITY, f64::min);
            let mut times = Vec::new();
            let mut time = first;
            while time.is_finite() && time > 0.0 && time < horizon {
                times.push(time);
                time *= 2.0;
            }
            times.push(horizon);
            work.charge(times.len())?;
            let parts = (windows.cycle_tail.borrow_mut())(&times, work)?;
            if parts.len() != times.len() || parts.iter().any(|&(chernoff, rate, unanswered)| !(chernoff >= 0.0 && chernoff.is_finite())
                || !(rate >= 0.0 && rate.is_finite()) || !(0.0..=1.0).contains(&unanswered))
            {
                return Err("invalid cycle length tail".into());
            }
            // P(σ > v) ≤ the Chernoff bound and the share never answered,
            // within one and not above an earlier time's
            // (`kernel::InventoryReview::model_cycle_running_bound`).
            let mut tails = Vec::with_capacity(parts.len());
            for &(chernoff, _, unanswered) in &parts {
                let tail = (chernoff + unanswered).clamp(0.0, 1.0);
                tails.push(tails.last().map_or(tail, |&before: &f64| before.min(tail)));
            }
            // E[(σ − T)⁺] past the last time T: within the Chernoff bound
            // over its rate when nothing is left unanswered (the bound decays
            // as chernoff·e^{−rate (s − T)}); none where a share never ends
            // or the bound does not decay (`CycleWindow::beyond_last`).
            let &(chernoff, rate, unanswered) = parts.last().ok_or("invalid cycle length tail")?;
            let beyond_last = if tails[tails.len() - 1] <= 0.0 {
                Some(0.0)
            } else if unanswered <= 0.0 && rate > 0.0 {
                Some(chernoff.min(1.0) / rate)
            } else {
                None
            };
            let disposal_range = terminal.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                - terminal.iter().copied().fold(f64::INFINITY, f64::min);
            // Every cycle of the recursion's span leaves its tail: the
            // quarter is shared among the cycles the span holds at the
            // shortest quote's mean.
            let shortest = self.states.iter().zip(laws).filter(|(state, _)| state.reference_action.is_some())
                .map(|(_, law)| law.seconds).fold(f64::INFINITY, f64::min);
            let cycles = if shortest.is_finite() && shortest > 0.0 { (span / shortest).max(1.0) } else { 1.0 };
            let target = windows.resolution / (4.0 * disposal_range.max(windows.resolution) * cycles);
            let cut = tails.iter().position(|&tail| tail <= target).unwrap_or(tails.len() - 1);
            let beyond_seconds: f64 = (cut..times.len() - 1).map(|at| tails[at] * (times[at + 1] - times[at])).sum();
            super::calendar::CycleWindow {
                seconds: times[cut], mass: tails[cut], beyond_seconds, unresolved: tails[tails.len() - 1], beyond_last,
                tails: times.iter().copied().zip(tails.iter().copied()).collect(),
            }
        } else {
            super::calendar::CycleWindow { seconds: horizon, mass: 0.0, beyond_seconds: 0.0, unresolved: 0.0, beyond_last: Some(0.0), tails: Vec::new() }
        };
        Ok(CalendarBase { terminal, holding, step_seconds, window })
    }

    /// The transients of the policy `laws` computed on the whole cycles
    /// (#407 P0 A, `calendar::Band`), each a recursion that stops where its
    /// band is narrowest: the terminal disposal's (from the operating end
    /// with no settlement, when the published cycles carry their truncations
    /// at the calendar's nodes: the cycles that run into the end are cut
    /// there), and one settlement's per unit of cash (from a settlement
    /// paid on the long-run line; the cash the largest of `settlements`, the
    /// band divided by it). The recursion is linear and the same at every
    /// time past the end's reads, so the value at a time is the line, the
    /// terminal response there and each settlement's cash times the unit
    /// response at the time elapsed since it. Each band is requested within
    /// its share of a quarter of what the ranking resolves, one share per
    /// boundary below the read window. None where a recursion gave no band
    /// before `low` (or its error has no bound).
    #[allow(clippy::too_many_arguments)]
    fn responses(
        &self, horizon: f64, low: f64, laws: &[&super::smdp::ReviewLaw], allocations: &[Option<super::kernel::CycleAllocation>],
        solution: &super::smdp::Solution, classes: &[Option<usize>], settlements: &[(f64, f64)], constraints: &OperatingConstraints,
        windows: &ValueWindows<'_>, work: &mut dyn SolverWork,
    ) -> Result<(Option<Response>, Option<Response>, Vec<String>)> {
        use super::calendar::{BandKind, BandRequest, CalendarInputs, CalendarStart, FundingCash, calendar_values};
        let count = self.states.len();
        if !(low > 0.0) {
            return Ok((None, None, vec!["no response computed: the read window reaches the operating end, no boundary below it".into()]));
        }
        let outcomes = std::cell::RefCell::new(Vec::new());
        let CalendarBase { terminal, holding, step_seconds, window } = self.calendar_base(horizon, horizon, laws, constraints, windows, work)?;
        let width = windows.resolution / (2.0 * (settlements.len() + 1) as f64);
        let lots: Vec<i64> = self.states.iter().map(|state| state.lots).collect();
        let zeros = vec![0.0; count];
        let run = |name: &str, kind: BandKind, funding: Vec<(f64, FundingCash)>, start: Option<CalendarStart>, scale: f64, work: &mut dyn SolverWork| -> Result<Option<Response>> {
            let origin = start.as_ref().map_or(0.0, |start| start.time);
            // A unit settlement's response is solved as Φ = K Φ itself
            // (`BandKind::UnitResponse`): only its cash enters.
            let unit = kind == BandKind::UnitResponse;
            let inputs = CalendarInputs {
                lots: lots.clone(), actions: self.calendar_actions(allocations)?,
                holding: if unit { &zeros } else { &holding }, terminal: if unit { &zeros } else { &terminal }, funding,
                funding_window: self.funding_window(),
                request_weight: if unit { 0.0 } else { constraints.resources[super::reward::REQUESTS] },
                capital_weight: if unit { 0.0 } else { constraints.resources[super::reward::CAPITAL_SECONDS] },
                gain: if unit { &zeros } else { &solution.gain }, bias: if unit { &zeros } else { &solution.bias },
                step_seconds, window: window.clone(), resolution: windows.resolution, start,
                band: Some(BandRequest { groups: classes, width, kind }),
            };
            let band = match calendar_values(&inputs, horizon, low, low, None, work) {
                Ok(output) => output.band,
                Err(reason) if reason.starts_with("Unknown") => {
                    let outcome = format!("no band of the {name} response ({reason})");
                    eprintln!("inventory values: {outcome}");
                    outcomes.borrow_mut().push(outcome);
                    return Ok(None);
                }
                Err(reason) => return Err(reason),
            };
            let Some(band) = band else {
                let outcome = format!("no band of the {name} response within {:.0} s", low - origin);
                eprintln!("inventory values: {outcome}");
                outcomes.borrow_mut().push(outcome);
                return Ok(None);
            };
            let outcome = format!("band of the {name} response {:.0} s after its boundary ({} whole-cycle times): width {:.3e} (requested {width:.3e}, {}), the values' own amplitude {:.3e}, tail {:.3e}/s",
                band.time - origin, band.steps, band.width, if band.resolved { "resolved" } else { "numerically unresolved" }, band.amplitude,
                band.tail);
            eprintln!("inventory values: {outcome}");
            outcomes.borrow_mut().push(outcome);
            Ok(Some(Response {
                from: band.time - origin, middle: band.middle.iter().map(|middle| middle / scale).collect(),
                half: band.half.iter().map(|half| half / scale).collect(), tail: band.tail / scale,
            }))
        };
        // The terminal disposal's response closes the cycles that run into
        // the end: it needs every published cycle cut at the calendar's
        // nodes, which only a solved queue calendar gives (`ValueWindows::
        // calendar`; `evaluate` tests again once it is solved).
        let cycles: Vec<_> = self.states.iter().filter_map(|state| state.reference_action.as_ref().and_then(|quote| quote.cycle.as_deref())).collect();
        let uncut = cycles.iter().filter(|cycle| cycle.truncated.is_empty()).count();
        let end = if uncut == 0 {
            let funding = self.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0)
                .map(|cash| (cash.remaining_seconds, FundingCash::Conditional(cash.cash.clone())))
                .collect();
            run("terminal disposal's", BandKind::Transient, funding, None, 1.0, work)?
        } else {
            let outcome = format!("no band of the terminal disposal's response: {uncut} of {} published cycles are not cut at the calendar's nodes (no queue calendar solved yet)",
                cycles.len());
            eprintln!("inventory values: {outcome}");
            outcomes.borrow_mut().push(outcome);
            None
        };
        let largest = settlements.iter().map(|&(_, cash)| cash.abs()).fold(0.0_f64, f64::max);
        let unit = match settlements.first() {
            Some(&(time, _)) if largest > 0.0 && time < low => {
                // Φ = V_with − V_without: the cash on each state's lots at
                // the settlement, zero below it (the settlement has passed
                // there in both), exactly.
                let start = CalendarStart {
                    time,
                    values: (0..count).map(|at| largest * lots[at] as f64).collect(),
                    errors: vec![0.0; count], line: vec![0.0; count],
                    below: vec![(time - horizon, 0.0)], exact: vec![true; count], lacking: vec![false; count], hull: 0.0,
                };
                run("settlement's", BandKind::UnitResponse, vec![(time, FundingCash::Linear(largest))], Some(start), largest, work)?
            }
            _ => {
                outcomes.borrow_mut().push("no settlement's response: no settlement with cash below the read window".into());
                None
            }
        };
        Ok((end, unit, outcomes.into_inner()))
    }

    /// Whether the values of the policy `laws` (evaluated as `solution`) may
    /// be published far from every boundary (`FarValues`, `transient`): the
    /// read window [low, now] holds no settlement, and the transient of the
    /// boundary below it, bounded by the embedded chain, is within the
    /// ranking precision at its start: the parts of such a publication, and
    /// why it is near a boundary when the bound is above the precision (the
    /// calendar is solved then); and, when the read window holds a
    /// settlement (no such publication: the parts are those of the
    /// boundary below the window, for the recursion's start), which.
    ///
    /// With every cycle read whole (`whole`, #407 P0 A) the transients are
    /// also computed (`responses`): the bound is then the bands' where
    /// they are narrower, and where the terminal disposal's band holds the
    /// classes' constants are its middles.
    #[allow(clippy::too_many_arguments)]
    fn far_test(
        &self, horizon: f64, now: f64, earliest_clock: f64, window: f64, laws: &[&super::smdp::ReviewLaw],
        allocations: &[Option<super::kernel::CycleAllocation>], whole: bool,
        solution: &super::smdp::Solution, constraints: &OperatingConstraints, windows: &ValueWindows<'_>, work: &mut dyn SolverWork,
    ) -> Result<(FarParts, Option<String>, Option<String>)> {
        let count = self.states.len();
        let low = (earliest_clock - window).max(0.0);
        let inside = self.funding.iter().find(|cash| low < cash.remaining_seconds && cash.remaining_seconds <= now)
            .map(|cash| format!("a settlement at {:.0} s lies inside the read window [{low:.0}, {now:.0}] s", cash.remaining_seconds));
        work.charge(count.saturating_mul(laws.iter().map(|law| law.successors.len()).max().unwrap_or(1).max(1)).saturating_mul(4))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(8))?;
            // The closed class each state is absorbed into: its own, or for a
            // transient state the one class every path from it reaches.
            let mut classes: Vec<Option<usize>> = solution.class.clone();
            let mut reach: Vec<Option<Option<usize>>> = solution.class.iter().map(|class| class.map(Some)).collect();
            // Transient states, by the classes their successors reach, to a
            // fixed point (each pass settles at least the states one step
            // closer to a class; a cycle among transient states leaves them
            // without a single class).
            for _ in 0..count {
                let mut changed = false;
                for at in 0..count {
                    if solution.class[at].is_some() {
                        continue;
                    }
                    let mut target: Option<Option<usize>> = None;
                    let mut known = true;
                    for &(next, probability) in &laws[at].successors {
                        if probability <= 0.0 || next == at {
                            continue;
                        }
                        match (reach[next], target) {
                            (None, _) => known = false,
                            (Some(class), None) => target = Some(class),
                            (Some(class), Some(seen)) if class != seen => target = Some(None),
                            _ => {}
                        }
                    }
                    let settled = if known { target.or(Some(None)) } else { None };
                    if settled.is_some() && reach[at] != settled {
                        reach[at] = settled;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            for at in 0..count {
                if solution.class[at].is_none() {
                    classes[at] = reach[at].flatten();
                }
            }
            // The boundaries up to the read window, increasing: the operating
            // end, then each settlement at or below its start.
            let mut boundaries: Vec<(f64, Option<&crate::facts::SettlementCash>)> = vec![(0.0, None)];
            let mut settlements: Vec<&InventoryFunding> = self.funding.iter()
                .filter(|cash| 0.0 < cash.remaining_seconds && cash.remaining_seconds <= low).collect();
            settlements.sort_by(|a, b| a.remaining_seconds.total_cmp(&b.remaining_seconds));
            for cash in settlements {
                boundaries.push((cash.remaining_seconds, Some(&cash.cash)));
            }
            let mut passed: Vec<f64> = self.states.iter().map(|state| self.funding.iter()
                .filter(|cash| cash.remaining_seconds <= 0.0).map(|cash| cash.cash.at(state.lots)).sum()).collect();
            // Each state's terminal disposal, and the classes of one Wait state.
            let terminal = (0..count).map(|at| self.terminal_points[at].as_ref().and_then(|terminal| point_score(constraints, terminal))
                .ok_or_else(|| format!("Unknown: the terminal disposal of {} lots has no point law", self.states[at].lots)))
                .collect::<Result<Vec<f64>>>()?;
            let mut members = vec![0usize; count];
            for class in solution.class.iter().flatten() {
                members[*class] += 1;
            }
            let waits_for_ever = |at: usize| solution.class[at].is_some_and(|class| members[class] == 1) && self.states[at].reference_action.is_none();
            // The constants after the boundary below the read window: a state
            // that waits for ever is paid its terminal disposal and every
            // settlement from there to the end on its own inventory
            // (`FarValues`); a transient state the expectation over where it
            // is absorbed (`smdp::absorbed`).
            let constants_after = |passed: &[f64], work: &mut dyn SolverWork| -> Result<Vec<Option<f64>>> {
                let closed: Vec<Option<f64>> = (0..count).map(|at| waits_for_ever(at)
                    .then(|| terminal[at] + passed[at] - solution.bias[at])).collect();
                let (absorbed, unknown) = super::smdp::absorbed(laws, solution, &closed, work)?;
                Ok((0..count).map(|at| (unknown[at] <= f64::EPSILON).then_some(absorbed[at])).collect())
            };
            // The inventory a state is absorbed at, for the settlements' jump.
            let lots_closed: Vec<Option<f64>> = (0..count).map(|at| waits_for_ever(at).then_some(self.states[at].lots as f64)).collect();
            let (absorbed_lots, _) = super::smdp::absorbed(laws, solution, &lots_closed, work)?;
            // A cycle in flight at a boundary: its Post's request, and the
            // disposal of the inventory its lots may reach in the flight.
            let in_flight = |cash: f64| -> f64 {
                (0..count).filter_map(|at| self.states[at].reference_action.as_ref().map(|quote| {
                    let reach = |lots: i64| self.states.iter().position(|state| state.lots == lots).map(|other| terminal[other]);
                    let moved = reach(self.states[at].lots + i64::from(quote.side) * quote.lots)
                        .map_or(f64::INFINITY, |other| (other - terminal[at]).abs());
                    constraints.resources[super::reward::REQUESTS].abs() + moved + cash.abs() * quote.lots as f64
                })).fold(0.0_f64, f64::max)
            };
            let quoting: Vec<bool> = self.states.iter().map(|state| state.reference_action.is_some()).collect();
            let shortest = laws.iter().zip(&quoting).filter(|(_, quotes)| **quotes).map(|(law, _)| law.seconds).fold(f64::INFINITY, f64::min);
            let limit = if shortest.is_finite() && shortest > 0.0 { (horizon / shortest).ceil().min(u64::MAX as f64) as u64 } else { 1 };
            // The contraction is iterated until it alone is within half the
            // precision over the largest span a boundary can leave (the
            // disposal's range and a flight), or the steps the horizon holds.
            let disposal_range = terminal.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                - terminal.iter().copied().fold(f64::INFINITY, f64::min);
            let floor = windows.resolution / 2.0 / (disposal_range + in_flight(0.0)).max(windows.resolution);
            let contraction = super::transient::Contraction::of(laws, solution, &quoting, floor, limit.max(1), work)?;
            // The span at each boundary and the transient it leaves at the
            // next one, from the operating end up. A step's length exceeds v
            // with probability within the cycles' length tail and, by
            // Markov's inequality, within the longest mean cycle over v (the
            // Post's answer delay included), from any state and whatever
            // the steps before it: the steps of the real embedded chain
            // are dominated one by one, which is what the bound on their
            // sum needs (`transient`).
            let longest = (0..count).filter_map(|at| self.states[at].reference_action.as_ref().map(|quote| {
                laws[at].seconds + quote.cycle.as_deref().map_or(0.0, |cycle| 0.5 * (cycle.post.seconds.1 - cycle.post.seconds.0))
            })).fold(0.0_f64, f64::max);
            // The transients as computed on the whole cycles (`responses`).
            let linear_settlements: Vec<_> = boundaries[1..].iter().filter_map(|&(time, cash)| {
                cash.filter(|cash| cash.is_linear()).map(|cash| (time, cash.per_long_lot))
            }).collect();
            let (terminal_band, funding_band, mut bands) = if !whole {
                (None, None, vec!["no response computed: a published cycle is not read whole (a share of its commands never answered)".into()])
            } else if !quoting.iter().any(|&quotes| quotes) {
                (None, None, vec!["no response computed: no state quotes".into()])
            } else {
                self.responses(horizon, low, laws, allocations, solution, &classes, &linear_settlements, constraints, windows, work)?
            };
            // One unit response serves every settlement (R3 §10) only where
            // the recursion after each is the same one shifted in time and
            // scaled by its cash: its cash at every state is its point cash
            // per long lot times the state's lots (no cash that is not
            // linear in the inventory). The policy, its laws and the solve's
            // constraints are one for the whole horizon here; a settlement
            // that changed them would be a new segment. (Each settlement is
            // placed at its latest time, as everywhere in the calendar.)
            let linear = linear_settlements.len() == boundaries.len() - 1;
            let funding_band = funding_band.filter(|_| linear);
            if !linear {
                bands.push("conditional Funding uses inventory-specific settlement jumps".into());
            }
            let mut tail = windows.running.borrow_mut();
            let mut capped = |seconds: &[f64], work: &mut dyn SolverWork| -> Result<Vec<f64>> {
                let tails = (**tail)(seconds, work)?;
                Ok(tails.into_iter().zip(seconds).map(|(tail, &v)| if v > 0.0 { tail.min(longest / v) } else { tail }).collect())
            };
            let running: &mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>> = &mut capped;
            let mut constants = constants_after(&passed, work)?;
            // At the end V = the disposal (and its settlement); A = b + d∞.
            // Where d∞ is known, their distance; inside a closed class of
            // quotes (d∞ not known; its differences stay within their span,
            // `transient`), the range of V − b over the class.
            let deviation = |at: usize| terminal[at] + passed[at] - solution.bias[at];
            let mut class_range: std::collections::HashMap<usize, (f64, f64)> = std::collections::HashMap::new();
            for at in (0..count).filter(|&at| constants[at].is_none()) {
                if let Some(class) = solution.class[at] {
                    let entry = class_range.entry(class).or_insert((f64::INFINITY, f64::NEG_INFINITY));
                    *entry = (entry.0.min(deviation(at)), entry.1.max(deviation(at)));
                }
            }
            let mut span = (0..count).filter_map(|at| constants[at].map(|constant| (deviation(at) - constant).abs()))
                .chain(class_range.values().map(|&(low, high)| high - low))
                .fold(0.0_f64, f64::max) + in_flight(0.0);
            let terminal_span = span;
            // Per settlement, what it adds to the span at it.
            let mut increments: Vec<f64> = Vec::with_capacity(boundaries.len());
            let mixed = (0..count).any(|at| constants[at].is_none() && classes[at].is_none());
            let known: Vec<bool> = constants.iter().map(Option::is_some).collect();
            let mut start = None;
            for pair in boundaries.windows(2) {
                let ((from, _), (to, cash)) = (pair[0], pair[1]);
                let cash = cash.ok_or("missing Funding cash at a calendar boundary")?;
                let jump_by_state: Vec<_> = self.states.iter().map(|state| cash.at(state.lots)).collect();
                let carried = contraction.bound(from, to - from, span, &mut *running, work)?.bound;
                // The values at this settlement, paid: the previous segment's
                // line, within its transient carried here.
                // A closed class of quotes (and a transient state absorbed
                // into it) lacks its constant d∞: its value there is its
                // line less that one constant c, common to the class. The
                // recursion from there is linear and stays in the class, so
                // c carries unchanged to every later value of the class: a
                // difference inside it is computed exactly, one across it
                // is not known (`InventoryValues::unknown_constants`).
                start = (0..count).all(|at| constants[at].is_some() || classes[at].is_some()).then(|| {
                    let line: Vec<f64> = (0..count).map(|at| solution.bias[at] + constants[at].unwrap_or(0.0)).collect();
                    FarStart {
                        time: to,
                        values: (0..count).map(|at| solution.gain[at] * to + line[at] + jump_by_state[at]).collect(),
                        // A state that waits for ever is its line exactly, on
                        // both sides of the settlement (`transient`): no
                        // transient is carried to it.
                        errors: (0..count).map(|at| if waits_for_ever(at) { 0.0 } else { carried }).collect(),
                        exact: (0..count).map(waits_for_ever).collect(),
                        unknown: (0..count).map(|at| if constants[at].is_some() { None } else { classes[at] }).collect(),
                        line, below: vec![(from, span), (to, carried)], hull: span,
                    }
                });
                for (total, jump) in passed.iter_mut().zip(&jump_by_state) {
                    *total += jump;
                }
                constants = constants_after(&passed, work)?;
                // The settlement pays cash on the inventory held; the far
                // values pay it on the inventory where the chain is absorbed.
                let closed: Vec<_> = (0..count).map(|at| waits_for_ever(at).then_some(jump_by_state[at])).collect();
                let (absorbed_cash, unknown) = super::smdp::absorbed(laws, solution, &closed, work)?;
                let (least, greatest) = jump_by_state.iter().fold((f64::INFINITY, f64::NEG_INFINITY),
                    |(lo, hi), &jump| (lo.min(jump), hi.max(jump)));
                let swing = greatest - least;
                let jump = (0..count).map(|at| {
                    if unknown[at] <= f64::EPSILON { (jump_by_state[at] - absorbed_cash[at]).abs() }
                    else { swing }
                }).fold(0.0_f64, f64::max);
                let flight = if cash.is_linear() { in_flight(cash.per_long_lot) } else { in_flight(0.0) + swing };
                increments.push(jump + flight);
                span = carried + jump + flight;
            }
            // The bound from the bands (#407 P0 A), where they hold at
            // `time`, their tails grown to `until`, over the settlements
            // `boundaries[1..upto]`: the terminal disposal's response and
            // each settlement's (its cash times the unit response at its
            // own elapsed time) add, the recursion being linear. With the
            // terminal band and every settlement's: the bands' middles are
            // the constants (returned per state), the error their half
            // widths. Else the terminal transient is within its span as
            // carried from the end, each settlement's within the less of
            // what it adds to the span and its band about the published
            // line (a class without its constant: about the band's middle,
            // common to the class; a known constant: the band's distance
            // from it), and the constants stay as they are.
            let moving: Vec<usize> = (0..count).filter(|&at| !waits_for_ever(at)).collect();
            let banded = |time: f64, until: f64, upto: usize, running: &mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>>,
                          work: &mut dyn SolverWork| -> Result<(f64, Option<Vec<f64>>, Option<f64>)> {
                let settled = &boundaries[1..upto];
                let funded = funding_band.as_ref().filter(|band| settled.iter().all(|&(at, _)| time - at >= band.from));
                let mut banded = None;
                if let (Some(end), true) = (terminal_band.as_ref().filter(|band| time >= band.from), settled.is_empty() || funded.is_some()) {
                    let mut constants = end.middle.clone();
                    let mut errors: Vec<f64> = end.half.iter().map(|half| half + end.tail * (until - end.from)).collect();
                    if let Some(unit) = funded {
                        for &(at, cash) in settled {
                            let cash = cash.ok_or("missing Funding cash at a calendar boundary")?.per_long_lot;
                            for state in 0..count {
                                constants[state] += cash * unit.middle[state];
                                errors[state] += cash.abs() * (unit.half[state] + unit.tail * (until - at - unit.from));
                            }
                        }
                    }
                    banded = Some((moving.iter().map(|&at| errors[at]).fold(0.0_f64, f64::max), constants));
                }
                let mut error = contraction.bound(0.0, time, terminal_span, running, work)?.bound;
                for (&(at, cash), &added) in settled.iter().zip(&increments) {
                    error += match funding_band.as_ref().filter(|band| !mixed && time - at >= band.from) {
                        Some(unit) => {
                            let cash = cash.ok_or("missing Funding cash at a calendar boundary")?.per_long_lot;
                            let about = moving.iter().map(|&state| unit.half[state]
                                + if known[state] { (unit.middle[state] - absorbed_lots[state]).abs() } else { 0.0 }).fold(0.0_f64, f64::max);
                            added.min(cash.abs() * (about + unit.tail * (until - at - unit.from)))
                        }
                        None => added,
                    };
                }
                // The bands only where they are narrower than the embedded
                // chain's bound.
                Ok(match banded {
                    Some((banded, constants)) if banded < error => (banded, Some(constants), None),
                    Some((banded, _)) => (error, None, Some(banded)),
                    None => (error, None, None),
                })
            };
            // The start's error from the bands: with the constants, the
            // previous segment's line is the bands' and holds within the
            // error from where the last band before it does.
            let mut start_banded = false;
            if let (Some(start), true) = (start.as_mut(), boundaries.len() >= 2) {
                let upto = boundaries.len() - 1;
                let (to, cash) = boundaries[upto];
                let (error, banded_constants, _) = banded(to, to, upto, &mut *running, work)?;
                if let (Some(banded_constants), Some(end)) = (banded_constants, terminal_band.as_ref()) {
                    let from = boundaries[1..upto].iter().filter_map(|&(at, _)| funding_band.as_ref().map(|band| at + band.from))
                        .fold(end.from, f64::max);
                    for &at in &moving {
                        start.line[at] = solution.bias[at] + banded_constants[at];
                        let cash = cash.ok_or("missing Funding cash at a calendar boundary")?;
                        start.values[at] = solution.gain[at] * to + start.line[at] + cash.at(self.states[at].lots);
                        start.errors[at] = error;
                        start.unknown[at] = None;
                    }
                    start.below = vec![(from, error)];
                    start.hull = error;
                    start_banded = true;
                } else if error < start.below[1].1 {
                    for &at in &moving {
                        start.errors[at] = error;
                    }
                    start.below[1].1 = error;
                }
            }
            // Below the start, back to the boundary before it: the bound at
            // the elapsed times (to − from)/2^j, one per power of the
            // contraction, nonincreasing in the elapsed time (only the
            // last settlement's start is read).
            if let (Some(start), Some(&[(from, _), _]), false) = (start.as_mut(), boundaries.len().checked_sub(2).map(|at| &boundaries[at..]), start_banded) {
                let (to, hull, carried) = (start.time, start.hull, start.below[1].1);
                let mut below = vec![(from, hull)];
                for j in (1..contraction.powers.len()).rev() {
                    let elapsed = (to - from) / (1u64 << j.min(63)) as f64;
                    below.push((from + elapsed, contraction.bound(from, elapsed, hull, &mut *running, work)?.bound));
                }
                below.push((to, carried));
                for at in (0..below.len() - 1).rev() {
                    below[at].1 = below[at].1.max(below[at + 1].1);
                }
                start.below = below;
            }
            let (boundary, _) = *boundaries.last().ok_or("no boundary below the read window")?;
            let mut bound = contraction.bound(boundary, low - boundary, span, &mut *running, work)?;
            bound.window = contraction.window(span, windows.resolution, horizon - boundary, &mut *running, work)?;
            let (banded_error, banded_constants, wider) = banded(low, now, boundaries.len(), &mut *running, work)?;
            if let Some(wider) = wider {
                bands.push(format!("the bands not used at the read window: {wider:.3e}, wider than the embedded chain's bound {banded_error:.3e} carried from the end"));
            }
            // The bands also only where they are narrower than the bound
            // carried segment by segment (`bound`), not only than the chain's
            // from the end with each settlement's increment undamped.
            let banded_constants = match banded_constants {
                Some(constants) if banded_error < bound.bound => Some(constants),
                Some(_) => {
                    bands.push(format!("the bands not used at the read window: {banded_error:.3e}, not narrower than the bound carried by segment {:.3e}", bound.bound));
                    None
                }
                None => None,
            };
            let mut near = (!(bound.bound.min(banded_error) <= windows.resolution)).then(|| format!(
                "the transient {:.0} s after the boundary at {boundary:.0} s is bounded by {:.3e} (k {}, unabsorbed {:.3e}, running {:.3e}, span {:.3e}; by the bands {banded_error:.3e}), above the ranking precision {:.3e}; window {:?}",
                bound.elapsed, bound.bound, bound.steps, bound.unabsorbed, bound.running, bound.span, windows.resolution, bound.window));
            if let Some(banded_constants) = banded_constants {
                // Every transient below the read window is past its band:
                // the values are the line with the bands' middles as the
                // constants, within the bands. No recursion from the
                // boundary narrows them (its error only grows from the
                // start's, `calendar::Band`); above the ranking precision
                // they are published as they are, numerically unresolved.
                for &at in &moving {
                    constants[at] = Some(banded_constants[at]);
                }
                if let Some(reason) = near.take() {
                    eprintln!("inventory values numerically unresolved: {reason}; the bands are the narrowest the whole cycles' recursion gives");
                }
                bound.span = banded_error;
                bound.bound = banded_error;
            } else {
                bound.bound = bound.bound.min(banded_error);
            }
            let exact = (0..count).map(waits_for_ever).collect();
            Ok((FarParts { bound, constants, classes, exact, start, bands }, near, inside))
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
        review_window: f64,
        constraints: &OperatingConstraints,
        plan: &mut SolvePlan,
        work: &mut dyn SolverWork,
        mut scan: impl FnMut(i64, Option<&ReferenceQuote>, usize, &mut dyn SolverWork) -> Result<(Vec<ReferenceQuote>, Option<usize>)>,
        mut legal: impl FnMut(i64, &ReferenceQuote, &mut dyn SolverWork) -> Result<bool>,
        start: Option<&WarmStart<'_>>,
        improve: bool,
        value_windows: &ValueWindows<'_>,
        factors: &mut super::smdp::ReferenceFactorCache,
    ) -> Result<(Self, InventoryValues, OpportunityLaw, ReferenceSolveReport, Vec<ReferenceChoice>)> {
        use super::kernel::{CycleAllocation, CycleLaw, ReferenceCycle};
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
        // The queue calendar's own stage, before the first calendar values
        // (`ValueWindows::calendar`): begun only when a calendar is solved,
        // so a solve that needs none leaves it unmeasured.
        let calendar_stage = if improve { "queue calendar" } else { "evaluation queue calendar" };
        let first = self.states.first().ok_or("empty inventory lattice")?.lots;
        let index = move |lots: i64| -> Option<usize> {
            usize::try_from(i128::from(lots) - i128::from(first)).ok().filter(|&at| at < count)
        };
        // Quotes are scanned at zero inventory, which is also the preferred
        // anchor of the class that holds it.
        let anchor = index(0).ok_or("Unknown: zero inventory is outside the reference lattice")?;
        let waits: Vec<ReviewLaw> = self.states.iter().enumerate()
            .map(|(at, state)| ReviewLaw { reward: state.wait.0, seconds: state.wait.1, successors: vec![(at, 1.0)], successor_seconds: vec![state.wait.1] }).collect();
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
        // The laws refused, each once: by its state, its cycle and its
        // allocation (one law is valued again in later rounds).
        let inconsistent = std::cell::RefCell::new(std::collections::HashSet::<(usize, usize, Vec<u64>)>::new());
        let review_law = |cycle: &ReferenceCycle, law: CycleLaw, at: usize, allocation_key: &dyn Fn() -> Vec<u64>| -> Option<(ReviewLaw, f64)> {
            let mut reward = constraints.score_point(
                law.profit, 0.0, [law.requests, law.capital_seconds],
            ).ok()?;
            reward += holding[at] * law.rejected_seconds;
            let mut successors = Vec::with_capacity(law.ended.len());
            let mut successor_seconds = Vec::with_capacity(law.ended.len());
            // The Post's answer delay s_P (`kernel::PostDelay`): the cycle of
            // `rows` runs from the order's entry, the real one from the Post,
            // s_P earlier, with the state's inventory and the quote's margin
            // held meanwhile. Its time and holding are those the calendar
            // books on the same cycle (`calendar::evaluate_cycle`, its
            // `POST_DELAY` source the half width of E[s_P]'s bounds), so the
            // line g t + b solves the calendar's own cycles: a gain that
            // leaves s_P out drifts d = V − g t − b at a steady slope.
            let post = 0.5 * (cycle.post.seconds.0 + cycle.post.seconds.1);
            let accepted: f64 = law.ended.iter().sum();
            // The cycle's seconds held at its inventories are its duration
            // after its entry (the joint law's ends' first moments): a law
            // whose two disagree is not one law of the cycle. They agree up
            // to rounding: each entry mixes the rows (a product and a sum per
            // row) and each side sums its entries, so they differ by at most
            // γ_N (Σ|holding| + Σ|ended_seconds|), N = 2 (entries + 1)(rows
            // + 1), γ_N = N u / (1 − N u), u = 2⁻⁵³ (B group: 5.7e-14 against
            // a bound of the order of 1e-11; the final sums' rounding alone,
            // ε × entries × the duration, rejected exact laws).
            let held_seconds: f64 = law.holding.iter().sum();
            let ended_seconds: f64 = law.ended_seconds.iter().sum();
            let operations = 2.0 * (law.holding.len() + 1) as f64 * (cycle.rows.len() + 1) as f64;
            let rounding = operations * (f64::EPSILON / 2.0);
            let magnitude: f64 = law.holding.iter().chain(&law.ended_seconds).map(|seconds| seconds.abs()).sum();
            let tolerance = rounding / (1.0 - rounding) * magnitude;
            if !((held_seconds - ended_seconds).abs() <= tolerance) {
                eprintln!("inventory SMDP: the cycle at state {at} holds {held_seconds:.9e} s for {ended_seconds:.9e} s of ends (apart {:.3e}, rounding {tolerance:.3e})", held_seconds - ended_seconds);
                inconsistent.borrow_mut().insert((at, std::ptr::from_ref(cycle) as usize,
                    allocation_key()));
                return None;
            }
            // The rejected mass ends back at `at`, with the unfilled; each
            // successor's duration moment M_k = E[σ; F = k] (the joint law's
            // `ended_seconds`), the rejections' waits at k = 0, and s_P on
            // the accepted ends in proportion to their mass: the kernel gives
            // E[s_P; accepted] only, not its covariance with F, which moves
            // M g only between successors of different gains (none inside a
            // closed class).
            for (filled, (&ended, &seconds)) in law.ended.iter().zip(&law.holding).enumerate() {
                let target = usize::try_from(at as i64 + i64::from(cycle.side) * filled as i64).ok().filter(|&target| target < count);
                let mass = ended + if filled == 0 { law.rejected } else { 0.0 };
                // An inventory the cycle neither ends at nor passes may lie
                // outside the lattice.
                if mass > 0.0 {
                    successors.push((target?, mass));
                    let delay = if accepted > 0.0 { post * ended / accepted } else { 0.0 };
                    successor_seconds.push(law.ended_seconds[filled] + delay
                        + if filled == 0 { law.rejected_seconds } else { 0.0 });
                }
                if seconds != 0.0 {
                    reward += holding[target?] * seconds;
                }
            }
            reward += (holding[at] - capital_weight * cycle.rejection.margin) * post;
            let review = ReviewLaw { reward, seconds: law.seconds + post, successors, successor_seconds };
            review.validate(count).ok().map(|()| (review, law.requests))
        };
        // The law of a cycle at `at` that is worst under `solution`'s values
        // among the joint laws of its acceptance and its rows (final design
        // §6/§7, local partial identification: inf over the support of the
        // advantage, `ReferenceCycle::worst`). With the values fixed the
        // comparison is linear in the allocation: each row's accepted law
        // and a rejection are valued by (P g, R + P b − g τ) at `at`.
        let worst_law = |cycle: &ReferenceCycle, at: usize, solution: &Solution, work: &mut dyn SolverWork|
            -> Result<Option<(ReviewLaw, f64, CycleAllocation)>>
        {
            let rows = cycle.rows.len();
            work.charge(rows.saturating_mul(cycle.rows.first().map_or(0, |row| row.ended.len()) + 4))?;
            let mut accepted = Vec::with_capacity(rows);
            for row in 0..rows {
                let allocation_key = || {
                    let mut key = vec![0; rows + 2];
                    key[row] = 1.0_f64.to_bits();
                    key
                };
                let Some((law, _)) = cycle.accepted_row_law(row).ok()
                    .and_then(|law| review_law(cycle, law, at, &allocation_key)) else { return Ok(None) };
                accepted.push((law.expected_gain(solution), law.score(at, solution)));
            }
            let rejected = (solution.gain[at], solution.bias[at] - request_weight);
            let per_second = holding[at] - capital_weight * cycle.rejection.margin - solution.gain[at];
            let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
            let tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
            let allocation = cycle.worst(&accepted, rejected, per_second, tolerance, work)?;
            let allocation_key = || allocation.accepted.iter()
                .chain([&allocation.rejected, &allocation.rejected_seconds])
                .map(|share| share.to_bits()).collect();
            Ok(cycle.law(&allocation).ok().and_then(|law| review_law(cycle, law, at, &allocation_key))
                .map(|(law, requests)| (law, requests, allocation)))
        };
        // A fixed policy of cycles valued at its worst joint laws: the
        // allocation of each state against the policy's own values, until
        // no state's allocation lowers its (P g, R + P b − g τ) beyond the
        // evaluation's errors (policy iteration of the minimizing side over
        // its finitely many greedy allocations). `from` seeds the first
        // allocation.
        let robust = |cycles: &[Option<&ReferenceCycle>], from: &Solution, work: &mut dyn SolverWork|
            -> std::result::Result<(Solution, Vec<Option<(ReviewLaw, f64, CycleAllocation)>>), SmdpFailure>
        {
            let mut solution = from.clone();
            let mut laws: Vec<Option<(ReviewLaw, f64, CycleAllocation)>> = vec![None; count];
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
                        Some((current, _, _)) => {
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
                solution = super::smdp::evaluate_reusing_factors(&chosen, anchor, Some(&solution), Some(factors), work)?;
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
        // The longest supported review window, including the published
        // quote reviews and the Wait duration.
        let mut window = waits.iter().map(|wait| wait.seconds).fold(review_window, f64::max);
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
            let scan_end = plan.begin("quote scan", work)?;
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
                -> std::result::Result<(Solution, Vec<Option<(ReviewLaw, f64, CycleAllocation)>>), SmdpFailure>
            {
                let cycles: Vec<Option<&ReferenceCycle>> = policy.iter().map(|choice| choice.map(|k| &*quotes[k].0)).collect();
                robust(&cycles, from, work)
            };
            // Improvement stops at the end of its stage, checked at every
            // state of a round: a round that cannot finish is dropped and
            // the last evaluated policy is the one published (§9).
            let solve_end = plan.begin("policy improvement", work)?;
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
                                Ok(Some((law, _, _))) => ranked.push((Some(k), totals(&law, at))),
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
                // At least the round it was in was left to do.
                plan.complete("policy improvement", rounds as f64 / (rounds + 1) as f64);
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
            let materialize_end = plan.begin(stages[0], work)?;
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
                        window = window.max(quote.cycle.as_ref().map_or(0.0, |cycle| cycle.review_seconds));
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
            let evaluation_end = plan.begin(stages[0], work)?;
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
                                window = window.max(quote.cycle.as_ref().map_or(0.0, |cycle| cycle.review_seconds));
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
            // The share of the states with a quote reached.
            let chosen = (0..count).filter(|&at| self.states[at].reference_action.is_some() || published_laws[at].is_some()).count()
                .max(materialized + failed).max(1);
            plan.complete(stages[0], (materialized + failed) as f64 / chosen as f64);
        }
        eprintln!("inventory SMDP {}: {materialized} quotes valued at their own inventory, failed {failed} {first_failure:?}, {} ms",
            stages[0], started.elapsed().as_millis());
        // Finite-calendar values of the policy actually published, with its
        // own gain and bias as the long-run reference. A quote whose total
        // advantage over waiting at the current clock is not positive under
        // these values goes back to Wait, and the published policy is
        // evaluated again: the published policy and its values are one.
        let now = remaining.upper;
        // Far from every boundary the values are the long-run reference and
        // its transient bound (`far_test`); near one the calendar recursion
        // is solved, on the calendar requested then (once) and the published
        // quotes valued again on it (their cycles cut at its nodes).
        type Scan<'s> = dyn FnMut(i64, Option<&ReferenceQuote>, usize, &mut dyn SolverWork) -> Result<(Vec<ReferenceQuote>, Option<usize>)> + 's;
        // `stage`: the calendar values' stage; `calendar`: the queue
        // calendar's stage before it, None where that one has passed (the
        // calendar is then solved on the values' stage).
        let evaluate = |policy: &mut Self, reference: Solution, published_laws: &[Option<ReviewLaw>],
                        allocations: &[Option<CycleAllocation>],
                        plan: &mut SolvePlan, stage: &'static str, calendar: Option<&'static str>,
                        scan: &mut Scan<'_>, work: &mut dyn SolverWork| {
            let published: Vec<&ReviewLaw> = (0..count)
                .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
            eprintln!("inventory SMDP published policy: {} closed classes, gain at 0 {:.6}/s (improved {improved_gain:?}/s), residual {:.3e}, forward error {:.3e}, κ₁ {:.3e}",
                reference.anchors.len(), reference.gain[anchor], reference.residual, reference.forward_error, reference.condition);
            let whole = policy.states.iter().filter_map(|state| state.reference_action.as_ref().and_then(|quote| quote.cycle.as_deref()))
                .all(|cycle| cycle.unanswered <= 0.0 && cycle.post.never <= 0.0);
            let (mut calendar_solved, mut begun) = (None, None);
            // The calendar of the published quotes (`ValueWindows::calendar`),
            // and each one valued again on it, kept only when every one is.
            macro_rules! solve_calendar {
                () => {{
                    value_windows.calendar_ready.set(true);
                    let deadline = plan.begin(calendar.unwrap_or(stage), work)?;
                    if calendar.is_none() {
                        begun = Some(deadline);
                    }
                // The published quotes valued again on the calendar, kept
                // only when every one of them is.
                // The calendar near a boundary (`ValueWindows::calendar`
                // decides what of the stage's deadline it keeps) and the
                // recursion on it, which is what the values are: the recursion
                // runs on the solve's own budget, not a share of the stage
                // (the stages after it are small).
                let solved = (value_windows.calendar.borrow_mut())(deadline, work).and_then(|()| {
                    let mut cycles = Vec::new();
                    for at in 0..count {
                        let Some(quote) = policy.states[at].reference_action.clone() else { continue };
                        let (quotes, _) = scan(policy.states[at].lots, Some(&quote), 0, work)?;
                        let cycle = quotes.into_iter().next().and_then(|valued| valued.cycle)
                            .ok_or("Unknown: a published quote has no cycle on the calendar")?;
                        cycles.push((at, cycle));
                    }
                    Ok(cycles)
                });
                calendar_solved = Some(solved.is_ok());
                match solved {
                    Ok(cycles) => for (at, cycle) in cycles {
                        if let Some(published) = &mut policy.states[at].reference_action {
                            published.cycle = Some(cycle);
                        }
                    },
                    Err(reason) if reason.starts_with("Unknown") || solver_resource_exhausted(&reason) => {
                        eprintln!("inventory values near a boundary without a calendar ({reason}): the long-run reference within the transient bound, its error in the action difference's budget");
                        value_windows.calendar_failed.set(true);
                    }
                    Err(reason) => return Err(reason),
                }
                }};
            }
            let (parts, near, inside) = policy.far_test(horizon, now, remaining.lower, window, &published, allocations, whole, &reference, constraints, value_windows, work)?;
            let (mut parts, mut near, mut inside) = (Some(parts), near.or_else(|| inside.clone()), inside);
            // A recursion that starts at the settlement below the read window
            // reads every cycle whole (`calendar::calendar_values`): only one
            // that starts at the operating end closes cycles there, or one
            // whose command laws leave a share never answered, needs them
            // cut at the calendar's nodes.
            let low = (remaining.lower - window).max(0.0);
            let from_settlement = whole && parts.as_ref().and_then(|parts| parts.start.as_ref()).is_some_and(|start| start.time <= low);
            if let Some(reason) = &near && from_settlement {
                eprintln!("inventory values near a boundary: {reason}; the recursion starts at the settlement below the read window, every cycle read whole");
            }
            if let Some(reason) = &near && !from_settlement && !value_windows.calendar_ready.get() {
                eprintln!("inventory values near a boundary: {reason}; the calendar is solved");
                solve_calendar!();
                // The published cycles are now cut at the calendar's nodes:
                // the terminal disposal's response is computed on them
                // (`responses`), and the boundary tested again with it.
                if calendar_solved == Some(true) {
                    let (again, again_near, again_inside) = policy.far_test(horizon, now, remaining.lower, window, &published, allocations, whole,
                        &reference, constraints, value_windows, work)?;
                    if let Some(reason) = &again_near {
                        eprintln!("inventory values near a boundary on the calendar: {reason}");
                    }
                    (parts, near, inside) = (Some(again), again_near.or_else(|| again_inside.clone()), again_inside);
                }
            }
            if let (Some(solved), Some(calendar)) = (calendar_solved, calendar) {
                plan.complete(calendar, if solved { 1.0 } else { 0.0 });
            }
            let deadline = match begun {
                Some(deadline) => deadline,
                None => plan.begin(stage, work)?,
            };
            // Near a boundary without a calendar, the long-run reference and
            // the transient bound as its error.
            let far_publication = inside.is_none() && (near.is_none() || value_windows.calendar_failed.get());
            let bands = parts.as_ref().map_or_else(Vec::new, |parts| parts.bands.clone());
            let computed = policy.finite_horizon_values(
                horizon, now, remaining.lower, window, &published, allocations, &reference, constraints, value_windows, parts.clone(),
                far_publication, if far_publication { deadline } else { None }, work,
            );
            // A recursion stopped before the clock publishes nothing; the
            // long-run reference within the transient bound stands instead
            // as its error, and the stop is reported.
            let (values, at_now, slope, compared, (stopped, completed, measured)) = match (computed, parts) {
                (Err(reason), Some(parts)) if !far_publication && inside.is_none() && reason.starts_with("Unknown: calendar recursion stopped") => {
                    eprintln!("inventory values: {reason}; the long-run reference within the transient bound instead");
                    value_windows.calendar_failed.set(true);
                    let (values, at_now, slope, compared, (_, _, measured)) = policy.finite_horizon_values(
                        horizon, now, remaining.lower, window, &published, allocations, &reference, constraints, value_windows,
                        Some(parts), true, deadline, work,
                    )?;
                    (values, at_now, slope, compared, (Some(reason), 0.0, measured))
                }
                (computed, _) => computed?,
            };
            Ok::<_, String>((values, at_now, slope, compared, reference, stopped, completed, measured, (near, bands)))
        };
        // A quote's advantage at the clock over waiting at its state through
        // the same clock, and the bound on its error (#407 P0 A: one
        // conditional clock for both sides):
        //   B − h_i E[σ] + Σ_j ∫ (V_j − V_i)(t − s) K_ij(ds),
        // the infimum over the joint laws of its acceptance and its rows
        // (final design §6/§7, `ReferenceCycle::worst`: linear in the
        // allocation, so the greedy one). Where the calendar read the cycle
        // whole it is the calendar's (`calendar::CalendarOutput::
        // advantages`). Elsewhere (far from every boundary, or cut at the
        // nodes near the operating end) each value is its line at the clock,
        // V_j(t − s) = V_j(t) − s ∂V_j/∂t, each successor by its own mass and
        // its own first moment of σ, within the published errors of the
        // values that differ. A rejection is one request and the quote's
        // margin until its receipt, back at the state. A quote whose
        // successors leave its closed class where the classes' constants are
        // not known has no advantage here, and keeps its place.
        let advantages = |policy: &Self, values: &InventoryValues, at_now: &[f64], slope: &[f64], compared: &[Option<(f64, f64)>],
                          work: &mut dyn SolverWork| -> Result<Vec<Option<(f64, f64)>>>
        {
            let errors = values
                .value_errors
                .last()
                .ok_or("inventory values lack their final value-error row")?;
            let mut advantage = vec![None; count];
            for at in 0..count {
                let Some(cycle) = policy.states[at].reference_action.as_ref().and_then(|quote| quote.cycle.as_deref()) else { continue };
                let rows = cycle.rows.len();
                let width = cycle.rows.first().map_or(0, |row| row.ended.len());
                work.charge(rows.saturating_mul(2 * width + 4))?;
                let targets: Vec<Option<usize>> = (0..width)
                    .map(|filled| usize::try_from(at as i64 + i64::from(cycle.side) * filled as i64).ok().filter(|&target| target < count)).collect();
                let reached = |row: &super::kernel::CycleRow| (0..width).filter(|&k| row.ended[k] != 0.0 || row.holding[k] != 0.0)
                    .map(|k| targets[k]).collect::<Option<Vec<usize>>>();
                let mut comparable = true;
                for row in &cycle.rows {
                    let reached = reached(row).ok_or("SMDP policy quote left the lattice")?;
                    comparable &= reached.iter().all(|&target| values.comparable(target, at));
                }
                if !comparable {
                    continue;
                }
                if let Some(compared) = compared[at] {
                    advantage[at] = Some(compared);
                    continue;
                }
                let mut accepted = Vec::with_capacity(rows);
                for row in &cycle.rows {
                    let mut total = constraints.score_point(
                        row.profit, 0.0, [row.requests, row.capital_seconds],
                    )?;
                    for k in 0..width {
                        let Some(target) = targets[k] else { continue };
                        total += holding[target] * row.holding[k] + row.ended[k] * (at_now[target] - at_now[at])
                            - (slope[target] - slope[at] + holding[at]) * row.ended_seconds[k];
                    }
                    accepted.push((0.0, total));
                }
                let rejected = (0.0, -request_weight);
                let per_second = -capital_weight * cycle.rejection.margin;
                let allocation = cycle.worst(&accepted, rejected, per_second, 0.0, work)?;
                let worst = allocation.accepted.iter().zip(&accepted).map(|(mass, value)| mass * value.1).sum::<f64>()
                    + allocation.rejected * rejected.1 + per_second * allocation.rejected_seconds;
                // The mass that leaves the state reads its successor's
                // error and the state's own.
                let read: f64 = cycle.rows.iter().zip(&allocation.accepted).map(|(row, mass)| {
                    mass * (1..width).filter_map(|k| targets[k].map(|target| row.ended[k] * (errors[target] + errors[at]))).sum::<f64>()
                }).sum();
                advantage[at] = Some((worst, read));
            }
            Ok(advantage)
        };
        // The published quotes at their worst joint laws under the published
        // policy's own values (`robust`), with their expected requests.
        type Joint = (Vec<Option<ReviewLaw>>, Vec<f64>, Vec<Option<CycleAllocation>>);
        let joint = |policy: &Self, seed: &Solution, work: &mut dyn SolverWork| -> Result<(Solution, Joint)> {
            let cycles: Vec<Option<&ReferenceCycle>> = policy.states.iter()
                .map(|state| state.reference_action.as_ref().and_then(|quote| quote.cycle.as_deref())).collect();
            let (solution, laws) = robust(&cycles, seed, work)?;
            let requests = laws.iter().map(|law| law.as_ref().map_or(0.0, |law| law.1)).collect();
            let (laws, allocations) = laws.into_iter().map(|law| match law {
                Some((law, _, allocation)) => (Some(law), Some(allocation)),
                None => (None, None),
            }).unzip();
            Ok((solution, (laws, requests, allocations)))
        };
        // The allocation each published quote's law is at: the finite
        // calendar values are of the same law.
        let mut published_allocations: Vec<Option<CycleAllocation>>;
        let (solved, joint_laws) = joint(&self, &seed, work)?;
        (published_laws, published_requests, published_allocations) = joint_laws;
        let (mut values, at_now, slope, compared, mut reference, mut values_stopped, completed, mut measured_windows, (mut near_boundary, mut response_bands)) =
            evaluate(&mut self, solved, &published_laws, &published_allocations, &mut *plan, stages[1], Some(calendar_stage), &mut scan, work)?;
        plan.complete(stages[1], completed);
        let mut advantage = advantages(&self, &values, &at_now, &slope, &compared, work)?;
        // The decomposition of the best published quote's advantage and of
        // the Wait it is judged against, for the solve's log: reward, the
        // successors' values now, their decline over the action's duration,
        // the state's own value; and the terminal disposal those values end
        // in, with the settlements inside the horizon.
        let best = advantage.iter().enumerate().filter_map(|(at, advantage)| advantage.map(|advantage| (at, advantage)))
            .max_by(|left, right| left.1.0.total_cmp(&right.1.0));
        let at_zero = advantage[anchor].map(|advantage| (anchor, advantage));
        for (at, (best, error)) in best.into_iter().chain(at_zero) {
            let terminal_at = |state: usize| self.terminal_points[state].as_ref().and_then(|terminal| point_score(constraints, terminal));
            let parts = |law: &ReviewLaw| {
                let successors: f64 = law.successors.iter().map(|&(target, probability)| probability * at_now[target]).sum();
                let decline: f64 = law.successors.iter().map(|&(target, probability)| probability * slope[target] * law.seconds).sum();
                let terminal: Option<f64> = law.successors.iter()
                    .map(|&(target, probability)| terminal_at(target).map(|value| probability * value)).sum();
                format!("r {:.6e}, τ {:.3} s, Σ P V(now) {successors:.6e}, Σ P τ ∂V/∂t {decline:.6e}, Σ P G {terminal:?}",
                    law.reward, law.seconds)
            };
            if let Some(quote) = published_laws[at].as_ref() {
                let neighbour = |offset: isize| at.checked_add_signed(offset).filter(|&next| next < count)
                    .map(|next| (at_now[next] - at_now[at], terminal_at(next).zip(terminal_at(at)).map(|(next, here)| next - here)));
                eprintln!("inventory SMDP quote at {} lots: slope {:.6e}/s, gain {:.6e}/s, last nodes {:?}", self.states[at].lots, slope[at],
                    reference.gain[at], &values.nodes[values.nodes.len().saturating_sub(3)..]);
                eprintln!("inventory SMDP quote at {} lots: advantage {best:.6e} within {error:.3e}; V(now) {:.6e}, G {:?}, V−V(q) and G−G(q) at q−1 {:?} q+1 {:?}, settlements {:?}; quote {}; wait {}",
                    self.states[at].lots, at_now[at], terminal_at(at), neighbour(-1), neighbour(1),
                    self.funding.iter().map(|cash| (cash.remaining_seconds, cash.cash.at(self.states[at].lots))).collect::<Vec<_>>(),
                    parts(quote), parts(&waits[at]));
            }
        }
        // The quotes whose advantage's sign its error leaves open are
        // reported; a quote without a positive advantage waits.
        let unresolved = |advantage: &[Option<(f64, f64)>]| advantage.iter().flatten().filter(|(advantage, error)| advantage.abs() <= *error).count();
        eprintln!("inventory SMDP: {} of {} published quotes' finite-horizon advantages have a sign within their error (unresolved)",
            unresolved(&advantage), advantage.iter().flatten().count());
        let reverted: Vec<usize> = (0..count).filter(|&at| advantage[at].is_some_and(|(advantage, _)| !(advantage > 0.0))).collect();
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
            let (solved, joint_laws) = joint(&self, &reference, work)?;
            (published_laws, published_requests, published_allocations) = joint_laws;
            let (again, at_now, slope, compared, again_reference, again_stopped, completed, again_windows, (again_near, again_bands)) =
                evaluate(&mut self, solved, &published_laws, &published_allocations, &mut *plan, stages[2], None, &mut scan, work)?;
            near_boundary = again_near;
            response_bands = again_bands;
            plan.complete(stages[2], completed);
            values = again;
            reference = again_reference;
            values_stopped = again_stopped;
            measured_windows = again_windows;
            advantage = advantages(&self, &values, &at_now, &slope, &compared, work)?;
            eprintln!("inventory SMDP: {} of {} published quotes' finite-horizon advantages have a sign within their error after that (unresolved)",
                unresolved(&advantage), advantage.iter().flatten().count());
        }
        for (state, advantage) in self.states.iter_mut().zip(advantage) {
            if let (Some(quote), Some((advantage, _))) = (&mut state.reference_action, advantage) {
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
                    Ok(Some((law, _, _))) => Some((geometry, law, by_gain)),
                    Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
                    Ok(None) | Err(_) => None,
                },
                None => None,
            });
        }
        // The published choices, their reference drifts and orderings, all
        // under the published policy's own evaluation (totals in USDC).
        let published: Vec<&ReviewLaw> = (0..count)
            .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
        let numerical = reference.residual + reference.forward_error;
        let gain_scale = reference.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
        let gain_tolerance = reference.gain_residual + f64::EPSILON * gain_scale;
        work.charge(count.saturating_mul(4))?;
        let mut choices = Vec::with_capacity(count);
        // The calendar uses point settlement cash. Add the signed cash
        // support's width around that point independently of calendar and
        // clock errors, including when publishing the far-horizon fallback.
        let reference_error = Interval::point(reference.forward_error)
            .add(self.funding_cash_error(work)?)?
            .upper;
        let (mut proven, mut unproven, mut largest_reference_drift) = (0usize, Vec::new(), 0.0_f64);
        for at in 0..count {
            let law = published[at];
            let score = law.score(at, &reference);
            let published_geometry = self.states[at].reference_action.as_ref().map(&geometry_of);
            // The source's choice at this state, where its action (a quote
            // or Wait) is the published one: the change of the action's
            // total between the source's laws and this cut's, its measured
            // drift.
            let source = start.filter(|start| start.policy[at] == published_geometry).map(|start| &start.choices[at]);
            let drift = source.map(|source| (score - source.law.score(at, &reference)).abs());
            if let Some(drift) = drift {
                largest_reference_drift = largest_reference_drift.max(drift);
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
                    match (source_runner, &runner_up, drift) {
                        (None, _, _) => true,
                        (Some(then), Some(runner), Some(drift)) if then.geometry == runner.geometry => {
                            let runner_drift = (score - runner.margin - then.law.score(at, &reference)).abs();
                            largest_reference_drift = largest_reference_drift.max(runner_drift);
                            if runner.by_gain {
                                law.expected_gain(&reference) - runner.law.expected_gain(&reference) > 2.0 * gain_tolerance
                            } else {
                                runner.margin > (numerical + drift) + (numerical + runner_drift)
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
        values.reference_error.fill(reference_error);
        let ordering = (!improve).then(|| OrderingCheck { proven, unproven, largest_reference_drift });
        // The opportunity law of the published policy (`OpportunityLaw`).
        plan.begin(stages[3], work)?;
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
        values.prepare_reads(work)?;
        eprintln!("inventory SMDP opportunity law: {} quoting classes, requests per second {:?}; ordering {ordering:?}",
            opportunities.classes.len(), opportunities.classes.iter().map(|class| class.requests_per_second).collect::<Vec<_>>());
        let report = ReferenceSolveReport {
            budget_stops,
            stages: Vec::new(),
            scan_complete,
            scanned_quotes: quotes.len(),
            refused_quotes: refused, inconsistent_laws: inconsistent.borrow().len(),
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
            far_from_boundary: values.far.is_some(),
            transient: measured_windows,
            near_boundary,
            response_bands,
            windows_market_parameters_sha256: None,
            calendar_estimate: None,
            calendar_value_error: None,
        };
        factors.remember(reference);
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

#[cfg(test)]
mod adaptive_budget_tests {
    use super::*;

    fn measure(stage: &str, estimate: f64, seconds: f64, cpu_seconds: Option<f64>, completed: f64) -> StageMeasure {
        StageMeasure { stage: stage.into(), estimate, seconds, cpu_seconds, charged: estimate, completed }
    }

    /// The share of the time left the first stage of `plan` is given.
    fn first_share(plan: &mut SolvePlan, stage: &str, left: std::time::Duration) -> f64 {
        let now = std::time::Instant::now();
        let end = plan.begin(stage, &usize::MAX).unwrap().unwrap();
        end.saturating_duration_since(now).as_secs_f64() / left.as_secs_f64()
    }

    #[test]
    fn stages_are_weighed_by_their_cpu_not_their_wall_time() {
        // The scan stood still for the foreground and lost CPU to steal:
        // 9 s of its 10 s wall were not its own need.
        let last = [measure("scan", 1.0, 10.0, Some(1.0), 1.0), measure("improvement", 1.0, 1.0, Some(1.0), 1.0)];
        let left = std::time::Duration::from_secs(100);
        let mut plan = SolvePlan::new(Some(std::time::Instant::now() + left), vec![("scan", 1.0), ("improvement", 1.0)], &last).unwrap();
        let share = first_share(&mut plan, "scan", left);
        assert!((share - 0.5).abs() < 0.01, "{share}");
    }

    #[test]
    fn a_stopped_stage_needs_its_cpu_over_the_share_it_completed() {
        let last = [measure("scan", 1.0, 2.0, Some(1.0), 0.25), measure("improvement", 1.0, 1.0, Some(1.0), 1.0)];
        let left = std::time::Duration::from_secs(100);
        let mut plan = SolvePlan::new(Some(std::time::Instant::now() + left), vec![("scan", 1.0), ("improvement", 1.0)], &last).unwrap();
        let share = first_share(&mut plan, "scan", left);
        // Needs 4 CPU seconds against the improvement's 1.
        assert!((share - 0.8).abs() < 0.01, "{share}");
    }

    #[test]
    fn a_stage_without_a_cpu_reading_is_weighed_by_its_estimate() {
        let last = [measure("scan", 1.0, 10.0, None, 1.0), measure("improvement", 3.0, 1.0, None, 1.0)];
        let left = std::time::Duration::from_secs(100);
        let mut plan = SolvePlan::new(Some(std::time::Instant::now() + left), vec![("scan", 1.0), ("improvement", 3.0)], &last).unwrap();
        let share = first_share(&mut plan, "scan", left);
        assert!((share - 0.25).abs() < 0.01, "{share}");
    }

    #[test]
    fn a_plan_measures_the_cpu_of_each_stage() {
        let mut plan = SolvePlan::new(None, vec![("busy", 1.0), ("idle", 1.0)], &[]).unwrap();
        plan.begin("busy", &usize::MAX).unwrap();
        let started = std::time::Instant::now();
        let mut spin = 0u64;
        while started.elapsed() < std::time::Duration::from_millis(30) {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        plan.begin("idle", &usize::MAX).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let measures = plan.measures(&usize::MAX);
        let [busy, idle] = &measures[..] else { panic!("{measures:?}") };
        if let (Some(busy_cpu), Some(idle_cpu)) = (busy.cpu_seconds, idle.cpu_seconds) {
            assert!(busy_cpu > 0.01 && busy_cpu <= busy.seconds + 1e-3, "{busy:?}");
            assert!(idle_cpu < idle.seconds / 2.0, "{idle:?}");
        } else {
            assert!(thread_cpu_ns().is_none());
        }
    }

    #[test]
    fn a_stopped_solve_needs_at_least_what_its_completed_work_shows() {
        let report = ReferenceSolveReport {
            scan_complete: false, scanned_quotes: 0, refused_quotes: 0, inconsistent_laws: 0, warm_started_states: 0, improvement_rounds: 0,
            improvement_stopped: SolveStop::TimeBudget { round: 1 }, materialized: 0, materialize_failed: 0, classes: 1,
            residual: 0.0, gain_residual: 0.0, forward_error: 0.0, condition: 1.0, ordering: None, evaluation_failed: None,
            materialization_stopped: None, values_stopped: None, queue_law_unavailable: None, far_from_boundary: false,
            transient: None, near_boundary: None, response_bands: Vec::new(), windows_market_parameters_sha256: None, calendar_estimate: None,
            calendar_value_error: None, budget_stops: vec!["quote scan".into()],
            stages: vec![
                measure("waiting laws", 1.0, 3.0, Some(0.5), 1.0),
                measure("quote scan", 1.0, 3.0, Some(1.0), 0.5),
                measure("policy improvement", 1.0, 0.1, Some(0.25), 0.0),
            ],
        };
        assert_eq!(report.cpu_need_ns(), Some(2_750_000_000));
        let mut unmeasured = report.clone();
        unmeasured.stages[0].cpu_seconds = None;
        assert_eq!(unmeasured.cpu_need_ns(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::{InventoryBoundary, InventoryValues, OperatingConstraints, OrderingCheck};

    fn strict_wait_policy(
        quoted_state: Option<usize>,
        funding: Vec<super::InventoryFunding>,
        terminal_points: Vec<Option<super::ValueVector>>,
    ) -> super::InventoryPolicy {
        let states = [-1_i64, 0, 1]
            .into_iter()
            .enumerate()
            .map(|(index, lots)| super::InventoryState {
                lots,
                wait: (0.5 + index as f64 * 0.5, 1.0),
                wait_rate_bounds: Some(super::Interval::point(0.5 + index as f64 * 0.5)),
                disposal: super::ValueVector::zero(),
                reference_action: (quoted_state == Some(index)).then_some(super::ReferenceQuote {
                    inventory_lots: lots,
                    side: 1,
                    price_ticks: 100,
                    lots: 1,
                    advantage: 0.0,
                    cycle: None,
                }),
            })
            .collect();
        super::InventoryPolicy {
            states,
            maximum_solver_work: usize::MAX,
            funding,
            terminal_points,
        }
    }

    fn strict_wait_values(
        nodes: Vec<f64>,
        scores: Vec<Vec<f64>>,
        settlements: Vec<Vec<f64>>,
        strict_step_errors: Vec<Vec<Option<f64>>>,
    ) -> InventoryValues {
        let lots = vec![-1, 0, 1];
        let segments = nodes.len().saturating_sub(1);
        let states = lots.len();
        InventoryValues {
            horizon: *nodes.last().expect("test value calendar has a node"),
            clock_floor: nodes[0],
            lots,
            errors: vec![vec![0.0; states]; segments],
            segment_errors: vec![vec![0.0; states]; segments],
            pair_bands: vec![vec![0.0; states - 1]; segments],
            value_errors: vec![vec![0.0; states]; nodes.len()],
            reference_error: vec![0.0; states],
            relative: vec![Some(0.0); states - 1],
            common_rate: vec![Some(0.0); states],
            common_spread: vec![Some(0.0); states],
            statistical_residual: (0.0, 0.0),
            far: None,
            unknown_constants: None,
            reads: Default::default(),
            nodes,
            scores,
            terminal_values: vec![super::ValueVector::zero(); states],
            settlements,
            strict_step_errors,
            strict_wait_rates: Vec::new(),
        }
    }

    fn wait_scores(nodes: &[f64], funding: &[Vec<f64>]) -> Vec<Vec<f64>> {
        let rates = [0.5, 1.0, 1.5];
        nodes
            .iter()
            .enumerate()
            .map(|(node, &time)| {
                rates
                    .iter()
                    .enumerate()
                    .map(|(state, &rate)| rate * time + funding[node][state])
                    .collect()
            })
            .collect()
    }

    #[test]
    fn strict_wait_certificate_reaches_signed_inventory_reads() {
        let nodes = vec![1.0, 2.0, 4.0];
        let empty_funding = vec![vec![0.0; 3]; nodes.len()];
        let scores = wait_scores(&nodes, &empty_funding);
        let terminal_points = vec![Some(super::ValueVector::zero()); 3];
        let policy = strict_wait_policy(None, Vec::new(), terminal_points);
        let constraints = OperatingConstraints {
            running_risk: 0.0,
            resources: vec![0.0; 2],
        };
        let mut work = usize::MAX;
        let certificates = policy
            .strict_wait_step_errors(
                &constraints,
                &nodes,
                &scores,
                &empty_funding,
                &mut work,
            )
            .unwrap();
        assert_eq!(certificates.len(), nodes.len() - 1);
        assert!(certificates.iter().all(|segment| {
            segment.len() == 2 && segment.iter().all(Option::is_some)
        }));

        let values = strict_wait_values(
            nodes.clone(),
            scores,
            empty_funding,
            certificates,
        );
        values.prepare_reads(&mut work).unwrap();
        let strip = values.point_strip(-1..=1, 1.0, 4.0, &mut work).unwrap();
        assert!(strip.certified());
        let (error, proved) = strip.signed_error(&[(-1, -1.0), (1, 1.0)]).unwrap();
        assert!(error.is_finite() && proved);
    }

    #[test]
    fn strict_wait_certificate_covers_funding_window_jumps() {
        use super::{Interval, InventoryFunding};
        use crate::facts::SettlementCash;

        let nodes = vec![1.0, 2.0, 3.0];
        let cash_by_state = [-1.0, 0.0, 1.0]
            .into_iter()
            .map(Interval::point)
            .collect::<Vec<_>>();
        let funding = InventoryFunding {
            earliest_ns: 2,
            earliest_remaining_seconds: 2.5,
            settlement_ns: 3,
            remaining_seconds: 2.0,
            cash_by_state,
            cash: SettlementCash {
                per_long_lot: 1.0,
                conditional_per_long_lot: [(1, 1.0)].into(),
            },
        };
        let policy = strict_wait_policy(
            None,
            vec![funding],
            vec![Some(super::ValueVector::zero()); 3],
        );
        let settlements = vec![vec![0.0; 3], vec![-1.0, 0.0, 1.0], vec![-1.0, 0.0, 1.0]];
        let scores = wait_scores(&nodes, &settlements);
        let constraints = OperatingConstraints {
            running_risk: 0.0,
            resources: vec![0.0; 2],
        };
        let mut work = usize::MAX;
        let certificates = policy
            .strict_wait_step_errors(
                &constraints,
                &nodes,
                &scores,
                &settlements,
                &mut work,
            )
            .unwrap();
        assert!(certificates[1][0].is_some_and(|bound| bound >= 1.0));
        assert!(certificates[1][1].is_some_and(|bound| bound >= 1.0));
    }

    #[test]
    fn strict_wait_certificate_covers_settlement_at_the_last_node() {
        use super::{Interval, InventoryFunding};
        use crate::facts::SettlementCash;

        let nodes = vec![1.0, 2.0, 3.0];
        let cash_by_state = [
            Interval { lower: -1.2, upper: -0.8 },
            Interval::point(0.0),
            Interval { lower: 0.8, upper: 1.2 },
        ];
        let policy = strict_wait_policy(
            None,
            vec![InventoryFunding {
                earliest_ns: 3,
                earliest_remaining_seconds: 3.0,
                settlement_ns: 3,
                remaining_seconds: 3.0,
                cash_by_state: cash_by_state.to_vec(),
                cash: SettlementCash {
                    per_long_lot: 1.0,
                    conditional_per_long_lot: [(1, 1.0)].into(),
                },
            }],
            vec![Some(super::ValueVector::zero()); 3],
        );
        let settlements = vec![vec![0.0; 3], vec![0.0; 3], vec![-1.0, 0.0, 1.0]];
        let scores = wait_scores(&nodes, &settlements);
        let constraints = OperatingConstraints {
            running_risk: 0.0,
            resources: vec![0.0; 2],
        };
        let mut work = usize::MAX;
        let certificates = policy
            .strict_wait_step_errors(
                &constraints,
                &nodes,
                &scores,
                &settlements,
                &mut work,
            )
            .unwrap();
        assert!(certificates[1][0].is_some_and(|bound| bound >= 1.2));

        let values = strict_wait_values(nodes, scores, settlements, certificates);
        values.prepare_reads(&mut work).unwrap();
        let strip = values.point_strip(-1..=0, 3.0, 3.0, &mut work).unwrap();
        let at_last_node = strip.segment(3.0).unwrap();
        let computed = strip.difference_on(at_last_node, -1).unwrap();
        let true_difference = Interval::new(2.3, 2.7).unwrap();
        let actual_error = (true_difference.lower - computed)
            .abs()
            .max((true_difference.upper - computed).abs());
        let (bound, proved) = strip.signed_error(&[(-1, -1.0), (0, 1.0)]).unwrap();
        assert!(proved);
        assert!(bound >= actual_error, "bound {bound} < error {actual_error}");
    }

    #[test]
    fn missing_strict_wait_evidence_never_certifies_a_signed_read() {
        let nodes = vec![1.0, 2.0];
        let settlements = vec![vec![0.0; 3]; 2];
        let scores = wait_scores(&nodes, &settlements);
        let constraints = OperatingConstraints {
            running_risk: 0.0,
            resources: vec![0.0; 2],
        };
        let quoted = strict_wait_policy(
            Some(1),
            Vec::new(),
            vec![Some(super::ValueVector::zero()); 3],
        );
        let mut work = usize::MAX;
        let quoted_certificates = quoted
            .strict_wait_step_errors(
                &constraints,
                &nodes,
                &scores,
                &settlements,
                &mut work,
            )
            .unwrap();
        assert!(quoted_certificates.iter().flatten().all(Option::is_none));

        let missing_terminal = strict_wait_policy(
            None,
            Vec::new(),
            vec![Some(super::ValueVector::zero()), None, Some(super::ValueVector::zero())],
        );
        let terminal_certificates = missing_terminal
            .strict_wait_step_errors(
                &constraints,
                &nodes,
                &scores,
                &settlements,
                &mut work,
            )
            .unwrap();
        assert!(terminal_certificates.iter().flatten().all(Option::is_none));

        let values = strict_wait_values(
            nodes,
            scores,
            settlements,
            vec![vec![None, None]],
        );
        values.prepare_reads(&mut work).unwrap();
        let strip = values.point_strip(-1..=1, 1.0, 2.0, &mut work).unwrap();
        assert!(!strip.certified());
        assert!(!strip.signed_error(&[(-1, -1.0), (1, 1.0)]).unwrap().1);

        let one_lot = values.point_strip(0..=0, 1.0, 2.0, &mut work).unwrap();
        assert!(!one_lot.signed_error(&[(0, 0.0)]).unwrap().1);
    }

    #[test]
    fn funding_cash_envelope_covers_each_settlement_once() {
        use super::{Interval, InventoryFunding, InventoryPolicy, InventoryState, ValueVector};
        use crate::facts::SettlementCash;

        let states = [-1, 0, 1].into_iter().map(|lots| InventoryState {
            lots,
            wait: (0.0, 1.0),
            wait_rate_bounds: Some(Interval::point(0.0)),
            disposal: ValueVector::zero(),
            reference_action: None,
        }).collect();
        let settlement = |time, per_long_lot, cash_by_state| InventoryFunding {
            earliest_ns: time,
            earliest_remaining_seconds: time as f64,
            settlement_ns: time,
            remaining_seconds: time as f64,
            cash_by_state,
            cash: SettlementCash {
                per_long_lot,
                conditional_per_long_lot: [(1, 2.0 * per_long_lot)].into(),
            },
        };
        let mut policy = InventoryPolicy {
            states,
            funding: vec![
                settlement(2, 1.0, vec![
                    Interval { lower: -1.25, upper: -1.0 },
                    Interval::point(0.0),
                    Interval { lower: 1.5, upper: 2.0 },
                ]),
                settlement(1, -1.0, vec![
                    Interval { lower: 1.0, upper: 1.75 },
                    Interval::point(0.0),
                    Interval::point(-2.0),
                ]),
            ],
            maximum_solver_work: usize::MAX,
            terminal_points: vec![None; 3],
        };
        let mut work = usize::MAX;
        let error = policy.funding_cash_error(&mut work).unwrap();
        assert!(error.contains(1.25));
        assert!(error.upper < 1.25 + 1e-12);

        policy.funding.clear();
        assert_eq!(policy.funding_cash_error(&mut work).unwrap(), Interval::point(0.0));
    }

    #[test]
    fn ordering_check_round_trips_reference_drift() {
        let check = OrderingCheck {
            proven: 2,
            unproven: vec![-1],
            largest_reference_drift: 0.125,
        };
        let payload = serde_json::to_value(&check).unwrap();
        assert_eq!(payload["largest_reference_drift"], 0.125);
        assert_eq!(serde_json::from_value::<OrderingCheck>(payload).unwrap(), check);
    }

    #[test]
    fn published_reads_match_direct_time_window_scans() {
        let mut work = usize::MAX;
        let nodes: Vec<_> = (1..=17).map(|j| f64::from(j * j) / 8.0).collect();
        let scores: Vec<_> = nodes.iter().enumerate().map(|(i, &t)| {
            vec![t, t + (i * 17 % 13) as f64, 2.0 * t + (i * 7 % 11) as f64, -t]
        }).collect();
        let errors: Vec<_> = (0..16).map(|i| vec![0.01 * (i % 7) as f64, 0.0, 0.1, 0.2]).collect();
        let mut settlements = vec![vec![0.0; 4]; 17];
        for (node, per_lot) in [(3, 0.75), (8, -8.0), (16, 0.125)] {
            settlements[node] = [-2, -1, 0, 1].map(|lots| f64::from(lots) * per_lot).to_vec();
        }
        let values = InventoryValues {
            horizon: nodes[16], lots: vec![-2, -1, 0, 1], clock_floor: nodes[0],
            nodes, scores, errors: errors.clone(), segment_errors: errors,
            terminal_values: vec![super::ValueVector::zero(); 4],
            pair_bands: (0..16).map(|i| vec![0.02 * (i % 3) as f64, 0.1, 0.2]).collect(),
            value_errors: vec![vec![0.3, 0.2, 0.1, 0.0]; 17], settlements,
            reference_error: vec![0.0; 4], relative: vec![Some(0.0); 3],
            strict_step_errors: Vec::new(),
            strict_wait_rates: Vec::new(),
            common_rate: vec![Some(0.0); 4], common_spread: vec![Some(0.0); 4], statistical_residual: (0.0, 0.0),
            far: None, unknown_constants: Some(vec![None, None, Some(0), Some(0)]), reads: Default::default(),
        };
        let payload = serde_json::to_string(&values).unwrap();
        let mut exhausted = 0;
        assert!(values.prepare_reads(&mut exhausted).is_err());
        assert!(values.reads.0.get().is_none());
        values.prepare_reads(&mut work).unwrap();
        assert_eq!(serde_json::to_string(&values).unwrap(), payload);
        let recovered: InventoryValues = serde_json::from_str(&payload).unwrap();
        let boundary = InventoryBoundary {
            terminal: [-2_i64, -1, 0, 1].into_iter().map(|lots| super::InventoryTerminal {
                lots,
                disposal: super::ValueVector::zero(),
                arriving_potential_money: Interval::point(0.0),
                point: Some(super::ValueVector::zero()),
                wealth: None,
            }).collect(),
            funding: Vec::new(), maximum_solver_work: 1, poisson_tail_tolerance: 0.1,
            maximum_command_attempts: 0,
        };
        let constraints = OperatingConstraints { running_risk: 0.0, resources: vec![0.0; 2] };
        recovered.validate(&boundary, values.horizon, &constraints).unwrap();
        assert_eq!(recovered, values);
        assert!(recovered.point_strip(-2..=-1, 0.0, recovered.nodes[0], &mut work).is_err());
        assert!(recovered.same_time_difference(-1, 0, recovered.nodes[0]).is_err());
        let jump = recovered.same_time_difference(-2, -1, recovered.nodes[0]).unwrap();
        assert!(jump.contains(-0.5) && jump.contains(0.5));
        let across_funding = recovered.same_time_difference(
            -2, -1, (recovered.nodes[2] + recovered.nodes[3]) / 2.0,
        ).unwrap();
        let before_funding = (recovered.scores[3][1] - recovered.scores[3][0]) - 0.75;
        assert!(across_funding.contains(before_funding));
        for first in 0..values.nodes.len() {
            for last in first..values.nodes.len() {
                let strip = recovered.point_strip(-1..=1, values.nodes[first], values.nodes[last], &mut work).unwrap();
                assert!(!strip.certified());
                assert!(strip.crosses_class(-1..=0));
                assert!(!strip.crosses_class(0..=1));
                for pair in 1..3 {
                    let difference = |node: usize| values.scores[node][pair + 1] - values.scores[node][pair];
                    let mut chord: f64 = 0.0;
                    for node in first + 1..=last {
                        let share = (values.nodes[node] - values.nodes[first]) / (values.nodes[last] - values.nodes[first]);
                        let cash = &values.settlements[node];
                        for score in [difference(node), difference(node) - (cash[pair + 1] - cash[pair])] {
                            chord = chord.max((score - difference(first) - share * (difference(last) - difference(first))).abs());
                        }
                    }
                    let band = values.pair_bands[first..last].iter().map(|row| row[pair]).fold(0.0, f64::max);
                    let own = if first == last {
                        values.value_errors[first][pair] + values.value_errors[first][pair + 1]
                    } else {
                        values.segment_errors[first..last].iter().map(|row| row[pair] + row[pair + 1]).fold(0.0, f64::max)
                    };
                    let largest = values.scores[first..=last].iter().map(|row| row[pair].abs().max(row[pair + 1].abs())).fold(0.0, f64::max);
                    let expected = 2.0 * (band + chord) + own + 4.0 * f64::EPSILON * largest;
                    let actual = strip.steps()[pair - 1];
                    assert!((actual - expected).abs() < 1e-12, "{first}..{last}, pair {pair}: {actual} vs {expected}");
                }
            }
        }
        let strip = recovered.point_strip(-2..=1, values.nodes[7], values.nodes[8], &mut work).unwrap();
        for time in [values.nodes[7], f64::midpoint(values.nodes[7], values.nodes[8]), values.nodes[8]] {
            let at = strip.segment(time).unwrap();
            let values = [-1, 0, 1].map(|lots| strip.value_on(at, lots).unwrap());
            let down = strip.difference_on(at, -1).unwrap();
            let up = strip.difference_on(at, 0).unwrap();
            assert!((down - (values[1] - values[0])).abs() < 1e-12);
            assert!((up - (values[2] - values[1])).abs() < 1e-12);
            assert!((strip.curvature_on(at, 0).unwrap() - (down - up)).abs() < 1e-12);
        }
        let tiny = InventoryValues {
            nodes: vec![0.0, 1e-309, 2e-309, 3e-309, 4e-309],
            scores: [0.0, 1.5, 3.0, 3.5, 4.0].map(|step| vec![0.0, step]).to_vec(),
            terminal_values: vec![super::ValueVector::zero(); 2],
            lots: vec![0, 1], errors: vec![vec![0.0; 2]; 4],
            segment_errors: vec![vec![0.0; 2]; 4], value_errors: vec![vec![0.0; 2]; 5],
            pair_bands: vec![vec![0.0]; 4], settlements: vec![vec![0.0; 2]; 5], relative: vec![Some(0.0)],
            reads: Default::default(), unknown_constants: None, ..values
        };
        tiny.prepare_reads(&mut work).unwrap();
        let strip = tiny.point_strip(0..=1, 0.0, 4e-309, &mut work).unwrap();
        assert!((strip.steps()[0] - 2.0).abs() < 1e-12);
    }

    /// #683 review B1: the far part of the error (the line's own residual,
    /// a non-homogeneous term the extremal principle does not hold) grows
    /// with the time left: a value's own error adds |γ| t, so it is larger
    /// at 20 s than at 10 s, while a difference at one time carries only
    /// the pair's relative part.
    #[test]
    fn the_far_error_grows_with_the_time_left() {
        let lots = vec![-1, 0, 1, 2];
        let scores = |time: f64| vec![1.0 + time, 2.0 + time, 3.0 + time, 4.0 + time];
        let errors = vec![0.0; 4];
        let at = |clock: f64, now: f64| InventoryValues {
            horizon: 20.0, lots: lots.clone(), nodes: vec![0.0, now], scores: vec![scores(0.0), scores(now)],
            terminal_values: vec![super::ValueVector::zero(); 4],
            errors: vec![errors.clone()], segment_errors: vec![errors.clone()], pair_bands: vec![vec![0.0; errors.len() - 1]],
            value_errors: vec![errors.clone(), errors.clone()],
            settlements: vec![vec![0.0; 4]; 2], clock_floor: clock, reference_error: vec![0.0; 4],
            strict_step_errors: Vec::new(),
            strict_wait_rates: Vec::new(),
            relative: vec![Some(1.0e-3); 3], common_rate: vec![Some(1.0e-2); 4], common_spread: vec![Some(5.0e-3); 4], statistical_residual: (0.0, 0.0), far: None, unknown_constants: None,
            reads: Default::default(),
        };
        let (early, late) = (at(10.0, 10.0), at(20.0, 20.0));
        let (early_error, late_error) = (early.clock_error(0).unwrap(), late.clock_error(0).unwrap());
        assert!((early_error - (1.0e-2 * 10.0 + 5.0e-3)).abs() < 1e-15, "{early_error}");
        assert!((late_error - (1.0e-2 * 20.0 + 5.0e-3)).abs() < 1e-15, "{late_error}");
        // A difference at one time: the pair's relative part, no |γ| t.
        late.prepare_reads(&mut usize::MAX).unwrap();
        let strip = late.point_strip(-1..=2, 15.0, 20.0, &mut usize::MAX).unwrap();
        let step = strip.step_error(0..=1);
        assert!(step >= 1.0e-3 && step < 1.0e-2, "{step}");
    }

    /// #669 review: a difference V(n + 1) − V(n) carries only its own two
    /// states' errors. A far state with a large calendar error (its cells,
    /// its truncation) no longer enters every pair's D as twice the largest
    /// band over all states.
    #[test]
    fn a_difference_carries_its_own_states_errors_only() {
        let lots = vec![-1, 0, 1, 2];
        let scores = |time: f64| vec![1.0 + time, 2.0 + time, 3.0 + time, 4.0 + time];
        let (small, large) = (1.0e-6, 1.0);
        let errors = vec![small, small, small, large];
        let values = InventoryValues {
            horizon: 20.0, lots, nodes: vec![0.0, 10.0, 20.0], scores: vec![scores(0.0), scores(10.0), scores(20.0)],
            terminal_values: vec![super::ValueVector::zero(); 4],
            errors: vec![errors.clone(), errors.clone()], segment_errors: vec![errors.clone(), errors.clone()],
            pair_bands: vec![vec![0.0; errors.len() - 1]; 2], value_errors: vec![errors.clone(), errors.clone(), errors],
            settlements: vec![vec![0.0; 4]; 3], clock_floor: 10.0, reference_error: vec![0.0; 4], relative: vec![Some(0.0); 3], common_rate: vec![Some(0.0); 4], common_spread: vec![Some(0.0); 4], statistical_residual: (0.0, 0.0), far: None, unknown_constants: None,
            strict_step_errors: Vec::new(),
            strict_wait_rates: Vec::new(),
            reads: Default::default(),
        };
        values.prepare_reads(&mut usize::MAX).unwrap();
        let strip = values.point_strip(-1..=2, 5.0, 15.0, &mut usize::MAX).unwrap();
        // D = 2·(the difference's band + chord) + each state's own value
        // error once + reference + rounding (`point_strip`). The scores are
        // affine with equal slopes: no band and no chord. Each near pair
        // carries its two small errors.
        let near = strip.step_error(-1..=1);
        assert!(near <= 2.0 * small + 1e-12, "{near}");
        // The pair (1, 2) carries the large error of state 2 once and the
        // small one of state 1 once: nothing less, and not the near states'
        // or a multiple of its own.
        let far = strip.step_error(1..=2);
        assert!(far >= large + small && far <= large + small + 1e-12, "{far}");
    }

    /// #407 P0 B: a common level B of every value cancels in a signed
    /// successor measure of mass zero, and each pair's error counts by the
    /// mass that crosses it: at B = 0, 49.68 and 10⁶ the bound is the same
    /// (no Dmax × reads), and a measure that crosses only near pairs never
    /// reads the far state's large error.
    #[test]
    fn a_signed_measure_reads_each_pair_by_its_crossing_mass() {
        let (small, large) = (1.0e-6, 1.0);
        let errors = vec![small, small, small, large];
        let mut bounds = Vec::new();
        for level in [0.0, 49.68, 1.0e6] {
            let scores = |time: f64| vec![level + 1.0 + time, level + 2.0 + time, level + 3.0 + time, level + 4.0 + time];
            let values = InventoryValues {
                horizon: 20.0, lots: vec![-1, 0, 1, 2], nodes: vec![0.0, 10.0, 20.0],
                scores: vec![scores(0.0), scores(10.0), scores(20.0)],
                terminal_values: vec![super::ValueVector::zero(); 4],
                errors: vec![errors.clone(), errors.clone()], segment_errors: vec![errors.clone(), errors.clone()],
                pair_bands: vec![vec![0.0; errors.len() - 1]; 2], value_errors: vec![errors.clone(), errors.clone(), errors.clone()],
                settlements: vec![vec![0.0; 4]; 3], clock_floor: 10.0, reference_error: vec![0.0; 4], relative: vec![Some(0.0); 3], common_rate: vec![Some(0.0); 4], common_spread: vec![Some(0.0); 4], statistical_residual: (0.0, 0.0), far: None, unknown_constants: None,
                strict_step_errors: Vec::new(),
                strict_wait_rates: Vec::new(),
                reads: Default::default(),
            };
            values.prepare_reads(&mut usize::MAX).unwrap();
            let strip = values.point_strip(-1..=2, 5.0, 15.0, &mut usize::MAX).unwrap();
            // ½ moves from −1 to 1 lots: it crosses the pairs (−1, 0) and (0, 1).
            let (near, _) = strip.signed_error(&[(-1, -0.5), (1, 0.5)]).unwrap();
            assert!((near - 0.5 * (strip.step_error(-1..=0) + strip.step_error(0..=1))).abs() <= 1e-15);
            assert!(near < 1e-5, "{near}");
            // Mass to the far state crosses its pair once, by that mass.
            let (far, _) = strip.signed_error(&[(0, -0.25), (2, 0.25)]).unwrap();
            assert!((far - 0.25 * (strip.step_error(0..=1) + strip.step_error(1..=2))).abs() <= 1e-12 * far);
            assert!(strip.signed_error(&[(0, 0.5)]).is_err());
            assert!(strip.signed_error(&[(0, -0.5), (3, 0.5)]).is_err());
            bounds.push(near);
        }
        // The rounding of the larger scores aside, the level does not enter.
        assert!(bounds.iter().all(|&bound| (bound - bounds[0]).abs() <= 1e-8), "{bounds:?}");
    }
}
