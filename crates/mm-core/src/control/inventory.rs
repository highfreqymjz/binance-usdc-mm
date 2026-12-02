use super::interval::Interval;
use super::reward::{CAPITAL_SECONDS, MixtureScratch, OperatingConstraints, REQUESTS, ValueVector, validate_mixture_mass_iter};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, HashMap}, ops::Range, sync::{Arc, RwLock}};

/// Operation limits and host-aware admission for rebuildable solver buffers.
/// Plain work counters remain usable by independent numerical callers.
pub trait SolverWork {
    fn remaining(&self) -> usize;
    fn constrain(&mut self, maximum: usize);
    fn charge(&mut self, amount: usize) -> Result<()>;
    fn reserve(&mut self, additional_bytes: usize) -> Result<()>;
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
        (self.check)(additional_bytes)
            .map_err(|reason| format!("Unknown: inventory solver resource admission stopped: {reason} ({additional_bytes} bytes)"))?;
        self.check_time()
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

/// Largest Poisson mean per uniformized step: below -ln(f64::MIN_POSITIVE)
/// (about 708.4), exp(-mean) is a normal binary64 with full relative precision.
/// Bisection passes of a joint renewal ratio (two ends of at most 64 steps).
const RATIO_PASSES: usize = 128;

const MAXIMUM_STEP_POISSON_MEAN: f64 = 708.0;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryJump {
    pub target_lots: i64,
    pub rate_per_second: Interval,
}

fn visit_jump_rate_differences(
    candidate: &[InventoryJump], baseline: &[InventoryJump],
    mut visit: impl FnMut(i64, Interval) -> Result<()>,
) -> Result<()> {
    let mut candidate = candidate.iter().peekable();
    let mut baseline = baseline.iter().peekable();
    let zero = Interval::point(0.0);
    while let Some(target) = candidate.peek().map(|jump| jump.target_lots)
        .into_iter().chain(baseline.peek().map(|jump| jump.target_lots)).min()
    {
        let rate_at = |jumps: &mut std::iter::Peekable<std::slice::Iter<'_, InventoryJump>>| {
            if jumps.peek().is_some_and(|jump| jump.target_lots == target) {
                jumps.next().map_or(zero, |jump| jump.rate_per_second)
            } else {
                zero
            }
        };
        let change = rate_at(&mut candidate).sub(rate_at(&mut baseline))?;
        if change != zero {
            visit(target, change)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct InventoryReviewLaw {
    source_ns: u64,
    operating_end_ns: u64,
    review_end_ns: u64,
    deadline_seconds: Interval,
    probabilities: Vec<Interval>,
    timing: Vec<InventoryReviewTiming>,
    reviews_per_second: Interval,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct InventoryReviewTiming {
    pub expected_seconds: Interval,
    pub support_seconds: Interval,
    pub at_deadline: bool,
}

impl InventoryReviewLaw {
    pub(crate) fn new(
        rows: impl Iterator<Item = (Interval, InventoryReviewTiming)> + Clone,
        reviews_per_second: Interval,
        source_ns: u64,
        operating_end_ns: u64,
        review_end_ns: u64,
        deadline_seconds: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<Arc<Self>> {
        reviews_per_second.validate()?;
        if reviews_per_second.lower <= 0.0 || review_end_ns <= source_ns || review_end_ns > operating_end_ns {
            return Err("invalid original inventory review clock or frequency".into());
        }
        deadline_seconds.validate()?;
        if deadline_seconds.lower <= 0.0
            || deadline_seconds.upper != (review_end_ns - source_ns) as f64 / 1e9
        {
            return Err("invalid original inventory review deadline support".into());
        }
        let count = rows.clone().count();
        reserve_solver_buffers(work, &[
            (count, std::mem::size_of::<Interval>()),
            (count, std::mem::size_of::<InventoryReviewTiming>()),
            (1, std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>()),
        ])?;
        work.charge(count)?;
        let mut retained = Vec::with_capacity(count);
        let mut timing = Vec::with_capacity(count);
        let mut deadline_seen = false;
        for (probability, row) in rows {
            let InventoryReviewTiming { expected_seconds, support_seconds, at_deadline } = row;
            expected_seconds.validate()?;
            support_seconds.validate()?;
            if support_seconds.lower < 0.0 || expected_seconds.lower < support_seconds.lower
                || expected_seconds.upper > support_seconds.upper
                || support_seconds.upper > deadline_seconds.upper
                || (at_deadline && (deadline_seen || support_seconds != deadline_seconds
                    || expected_seconds != deadline_seconds))
            {
                return Err("invalid original inventory review timing".into());
            }
            deadline_seen |= at_deadline;
            retained.push(probability);
            timing.push(row);
        }
        validate_mixture_mass_iter(retained.iter().map(|&p| (p, ())))?;
        Ok(Arc::new(Self {
            source_ns, operating_end_ns, review_end_ns, deadline_seconds,
            probabilities: retained, timing, reviews_per_second,
        }))
    }

    pub(crate) fn matches_source(&self, now_ns: u64, operating_end_ns: u64, deadline_seconds: Interval) -> bool {
        self.source_ns == now_ns && self.operating_end_ns == operating_end_ns
            && self.deadline_seconds == deadline_seconds
    }

    pub(crate) fn review_end_ns(&self) -> u64 {
        self.review_end_ns
    }

    pub(crate) fn deadline_seconds(&self) -> Interval {
        self.deadline_seconds
    }

    pub(crate) fn successor_remaining(&self, row: InventoryReviewTiming) -> Result<Interval> {
        if self.deadline_seconds.lower != self.deadline_seconds.upper {
            return Err("regional review law has no single source clock".into());
        }
        if row.at_deadline {
            if row.support_seconds != self.deadline_seconds || row.expected_seconds != self.deadline_seconds {
                return Err("original review deadline row does not match its committed clock".into());
            }
            return Ok(self.deadline_remaining());
        }
        self.regional_successor_remaining(row, self.source_remaining())
    }

    pub(crate) fn source_remaining(&self) -> Interval {
        Interval::point((self.operating_end_ns - self.source_ns) as f64 / 1e9)
    }

    fn deadline_remaining(&self) -> Interval {
        Interval::point((self.operating_end_ns - self.review_end_ns) as f64 / 1e9)
    }

    pub(crate) fn covers_source_remaining(&self, remaining: Interval) -> bool {
        if remaining.upper != self.source_remaining().upper {
            return false;
        }
        if self.review_end_ns == self.operating_end_ns {
            return remaining == self.deadline_seconds;
        }
        if self.deadline_seconds.lower != self.deadline_seconds.upper {
            // The deadline stays on the calendar while the source moves.
            // The latest source must still be inside the shortest modeled window.
            return Interval::point(remaining.lower).sub(self.deadline_remaining())
                .is_ok_and(|elapsed| elapsed.lower >= self.deadline_seconds.lower);
        }
        remaining.lower >= self.deadline_seconds.upper
    }

    pub(crate) fn regional_successor_remaining(
        &self, row: InventoryReviewTiming, remaining: Interval,
    ) -> Result<Interval> {
        if row.at_deadline && (self.review_end_ns == self.operating_end_ns
            || self.deadline_seconds.lower != self.deadline_seconds.upper)
        {
            return Ok(self.deadline_remaining());
        }
        remaining.sub(row.support_seconds)?.clamp(0.0, remaining.upper)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct InventoryScoredOutcome {
    probability: Interval,
    signed_fill_lots: (i64, i64),
    score: Interval,
    fill_score: Option<usize>,
    path_score: Option<Interval>,
}

/// One public trade executes at one price on one resting side.
/// Sorted capacities carry suffix envelopes over all feasible price blocks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InventoryFillExecutionBand {
    pub maximum_lots: i64,
    pub net_per_lot: Interval,
}

/// Keep rewards retain their common realized fill coordinate.
/// Residual orders and whole-row risk remain in the fixed enclosure.
pub(crate) struct InventoryFillReward {
    pub inventory_lots: i64,
    pub mark_change_money: Interval,
    pub execution_bands: Arc<Vec<InventoryFillExecutionBand>>,
    pub fee_slack_per_lot: Interval,
    pub fixed: ValueVector,
}

#[derive(Debug, Clone, PartialEq)]
struct InventoryFillScore {
    inventory_lots: i64,
    mark_change_money: Interval,
    execution_bands: Arc<Vec<InventoryFillExecutionBand>>,
    fee_slack_per_lot: Interval,
    fixed: Interval,
}

impl InventoryFillReward {
    fn scored(&self, constraints: &OperatingConstraints) -> Result<InventoryFillScore> {
        for coefficient in [self.mark_change_money, self.fee_slack_per_lot] {
            coefficient.validate()?;
        }
        if self.fee_slack_per_lot.lower < 0.0 {
            return Err("invalid fill-conditioned reward coefficient".into());
        }
        for band in self.execution_bands.iter() {
            band.net_per_lot.validate()?;
            if band.maximum_lots <= 0 {
                return Err("invalid fill-conditioned execution capacity".into());
            }
        }
        if self.execution_bands.windows(2).any(|pair| {
            pair[0].maximum_lots > pair[1].maximum_lots
                || pair[0].net_per_lot.lower > pair[1].net_per_lot.lower
                || pair[0].net_per_lot.upper < pair[1].net_per_lot.upper
        }) {
            return Err("invalid fill-conditioned execution suffix envelope".into());
        }
        Ok(InventoryFillScore {
            inventory_lots: self.inventory_lots,
            mark_change_money: self.mark_change_money,
            execution_bands: Arc::clone(&self.execution_bands),
            fee_slack_per_lot: self.fee_slack_per_lot,
            fixed: constraints.score(&self.fixed)?,
        })
    }
}

impl InventoryFillScore {
    fn evaluation_work(&self) -> usize {
        1 + (usize::BITS - self.execution_bands.len().leading_zeros()) as usize
    }

    fn evaluate(&self, fill: i64) -> Result<Interval> {
        let after = i128::from(self.inventory_lots) + i128::from(fill);
        let quantity = Interval::from_integer(i128::from(fill).abs());
        let slack = quantity.mul(self.fee_slack_per_lot)?.upper;
        let execution = if fill == 0 {
            Interval::point(0.0)
        } else {
            let lots = fill.checked_abs().ok_or("fill-conditioned quantity overflow")?;
            let index = self.execution_bands.partition_point(|band| band.maximum_lots < lots);
            let band = self.execution_bands.get(index)
                .ok_or("fill-conditioned quantity exceeds every execution price block")?;
            quantity.mul(band.net_per_lot)?
        };
        Interval::from_integer(after).mul(self.mark_change_money)?
            .add(execution)?
            .add(Interval::new(-slack, slack)?)?
            .add(self.fixed)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InventoryReviewScores {
    weights: [f64; 3],
    law: Arc<InventoryReviewLaw>,
    row_scores: Vec<Interval>,
    row_ends: Vec<usize>,
    outcomes: Vec<InventoryScoredOutcome>,
    has_path_score: bool,
    fill_scores: Vec<InventoryFillScore>,
    fill_tails: Vec<Option<InventoryFillTails>>,
}

/// Conditional tails of a single order sharing one qualified FIFO process.
/// Unknown Mark/fill dependence remains in the row's reward enclosure.
#[derive(Debug, Clone)]
pub(crate) struct InventoryFillTails {
    pub side: i8,
    pub maximum_lots: usize,
    /// The kernel only appends. Published descriptors keep their own support
    /// length while sharing the immutable values already in this sequence.
    pub tails: Arc<RwLock<Vec<Interval>>>,
}

impl PartialEq for InventoryFillTails {
    fn eq(&self, other: &Self) -> bool {
        self.side == other.side && self.maximum_lots == other.maximum_lots
            && Arc::ptr_eq(&self.tails, &other.tails)
    }
}

impl InventoryFillTails {
    fn jump_probability(&self, change: i64) -> Result<Interval> {
        let quantity = i128::from(change) * i128::from(self.side);
        if quantity < 0 || quantity > self.maximum_lots as i128 {
            return Ok(Interval::point(0.0));
        }
        let tails = self.tails.read().map_err(|_| "FIFO tail cache is poisoned")?;
        if tails.len() < self.maximum_lots {
            return Err("FIFO jump exceeds its available tail prefix".into());
        }
        let quantity = usize::try_from(quantity).map_err(|_| "FIFO jump quantity overflow")?;
        let current = if quantity == 0 { Interval::point(1.0) } else { tails[quantity - 1] };
        // The descriptor fixes F=min(Q, service). Later appends belong to
        // larger orders and cannot change this order's final atom at Q.
        let next = if quantity == self.maximum_lots { Interval::point(0.0) } else { tails[quantity] };
        current.sub(next)?.probability()
    }
}

struct InventoryFillContinuation {
    // Retain the source so its address cannot be reused by another law.
    source: Arc<RwLock<Vec<Interval>>>,
    // H(q+dk)-H(q), accumulated expected continuation through k.
    values: Vec<(Interval, Interval)>,
}

#[derive(Default)]
struct InventoryFillContinuationCache {
    prefixes: HashMap<(usize, i64, i8), InventoryFillContinuation>,
}

impl InventoryFillContinuationCache {
    fn additional(&self, law: &InventoryFillTails, origin: i64) -> usize {
        let key = (Arc::as_ptr(&law.tails) as usize, origin, law.side);
        let retained = self.prefixes.get(&key).map_or(0, |prefix| prefix.values.len());
        law.maximum_lots.saturating_sub(retained)
    }

    fn evaluate(
        &mut self, law: &InventoryFillTails, origin: i64, work: &mut dyn SolverWork,
        successor_difference: &mut impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        work.charge(1)?;
        let key = (Arc::as_ptr(&law.tails) as usize, origin, law.side);
        if !self.prefixes.contains_key(&key) {
            reserve_solver_items::<((usize, i64, i8), InventoryFillContinuation)>(work, 2)?;
            self.prefixes.try_reserve(1)
                .map_err(|error| format!("FIFO continuation cache allocation failed: {error}"))?;
            self.prefixes.insert(key, InventoryFillContinuation {
                source: Arc::clone(&law.tails), values: Vec::new(),
            });
        }
        let prefix = self.prefixes.get_mut(&key).ok_or("FIFO continuation cache is missing")?;
        let tails = prefix.source.read().map_err(|_| "FIFO tail cache is poisoned")?;
        if tails.len() < law.maximum_lots {
            return Err("FIFO continuation exceeds its available tail prefix".into());
        }
        let additional = law.maximum_lots.saturating_sub(prefix.values.len());
        work.charge(additional.saturating_mul(4))?;
        reserve_solver_items::<(Interval, Interval)>(work, additional)?;
        prefix.values.try_reserve_exact(additional)
            .map_err(|error| format!("FIFO continuation prefix allocation failed: {error}"))?;
        let (mut previous, mut value) = prefix.values.last().copied()
            .unwrap_or((Interval::point(0.0), Interval::point(0.0)));
        for (index, &tail) in tails.iter().enumerate()
            .take(law.maximum_lots).skip(prefix.values.len())
        {
            let target = i64::try_from(i128::from(origin)
                + i128::from(law.side) * (index as i128 + 1)).map_err(|_| "FIFO successor overflow")?;
            let difference = successor_difference(target, work)?;
            value = value.add(tail.mul(difference.sub(previous)?)?)?;
            previous = difference;
            prefix.values.push((difference, value));
        }
        Ok(law.maximum_lots.checked_sub(1)
            .map_or(Interval::point(0.0), |index| prefix.values[index].1))
    }
}

/// Every use shares one origin, H, time domain and set of shadow prices.
/// Create a new scratch when any of those operands changes.
#[derive(Default)]
pub(super) struct InventoryComparisonScratch {
    mixture: MixtureScratch,
    left_scores: Vec<Interval>,
    right_scores: Vec<Interval>,
    branches: Vec<(Interval, Interval)>,
    continuation: InventoryContinuationQuery,
    quantity_prefix: InventoryQuantityPrefix,
    fill_continuation: InventoryFillContinuationCache,
}

thread_local! {
    /// Diagnostic: the stages of the last live comparison (paired flow,
    /// coarse advantage, joint refinements).
    pub(super) static COMPARISON_STAGES: std::cell::RefCell<Vec<(&'static str, Interval)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn record_stage(name: &'static str, value: Interval) {
    COMPARISON_STAGES.with(|stages| stages.borrow_mut().push((name, value)));
}

/// Telescoping continuation sums on the two signed quantity axes. Every
/// retained term binds both the conditional tail rate and the marginal H.
/// Matching these operands permits reuse across sizes even when command
/// geometries have separate evidence. A changed operand invalidates its suffix.
#[derive(Default)]
struct InventoryQuantityPrefix {
    origin: Option<i64>,
    last_jump_advantage: Option<Interval>,
    sides: [Vec<(i64, Interval, Interval, Interval)>; 2],
    paired_rates: Vec<(i64, Interval, Interval)>,
    tails: Vec<(i64, Interval, Interval)>,
}

impl InventoryQuantityPrefix {
    fn evaluate(&mut self, origin: i64) -> Result<Interval> {
        if self.origin != Some(origin) {
            for side in &mut self.sides { side.clear(); }
            self.origin = Some(origin);
        }
        let mut result = Interval::point(0.0);
        let first_at_origin = self.paired_rates.partition_point(|&(target, _, _)| target < origin);
        let first_above_origin = self.paired_rates.partition_point(|&(target, _, _)| target <= origin);
        let below = &self.paired_rates[..first_at_origin];
        let above = &self.paired_rates[first_above_origin..];
        for (index, rates) in [below, above].into_iter().enumerate() {
            // Between successive jump targets the tail rate is constant.
            // Telescope H across that entire interval, preserving sparse
            // support even when its endpoints are many inventory lots apart.
            let tails = &mut self.tails;
            tails.clear();
            tails.try_reserve_exact(rates.len())
                .map_err(|error| format!("quantity tail allocation failed: {error}"))?;
            tails.extend_from_slice(rates);
            if index == 0 { tails.reverse(); }
            for k in (0..tails.len().saturating_sub(1)).rev() {
                tails[k].1 = tails[k].1.add(tails[k + 1].1)?;
            }
            let prefix = &mut self.sides[index];
            if prefix.capacity() < tails.len() {
                prefix.try_reserve_exact(tails.len() - prefix.len())
                    .map_err(|error| format!("quantity prefix allocation failed: {error}"))?;
            }
            let mut prior_h = Interval::point(0.0);
            let mut total = Interval::point(0.0);
            for (k, &(target, tail, h)) in tails.iter().enumerate() {
                let marginal = h.sub(prior_h)?;
                prior_h = h;
                if let Some(&(saved_target, saved_tail, saved_marginal, saved_total)) = prefix.get(k)
                    && target == saved_target && tail == saved_tail && marginal == saved_marginal
                {
                    total = saved_total;
                    continue;
                }
                prefix.truncate(k);
                total = total.add(tail.mul(marginal)?)?;
                prefix.push((target, tail, marginal, total));
            }
            // Keep a longer certified prefix for the next larger candidate.
            // Each term is rechecked before its accumulated value is consumed.
            result = result.add(total)?;
        }
        Ok(result)
    }
}

/// Scalar extrema of paired successor differences and conditional rewards.
/// Pure continuation tiles are shared across both actions. Reward tiles are
/// additionally keyed by their immutable descriptor within this comparison.
#[derive(Default)]
struct InventoryContinuationQuery {
    first_fill: i64,
    tiles: HashMap<(usize, usize, usize), Interval>,
}

impl InventoryContinuationQuery {
    fn reset(&mut self, first_fill: i64, work: &mut dyn SolverWork) -> Result<()> {
        work.charge(self.tiles.capacity())?;
        self.first_fill = first_fill;
        self.tiles.clear();
        Ok(())
    }

    fn evaluate(
        &mut self, origin: i64, support: (i64, i64), score: Option<&InventoryFillScore>,
        work: &mut dyn SolverWork,
        successor_difference: &mut impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        let start = usize::try_from(i128::from(support.0) - i128::from(self.first_fill))
            .map_err(|_| "inventory continuation support index overflow")?;
        let end = usize::try_from(i128::from(support.1) - i128::from(self.first_fill) + 1)
            .map_err(|_| "inventory continuation support index overflow")?;
        let mut value: Option<Interval> = None;
        for block in dyadic_blocks(start..end) {
            let delta = self.tile(origin, block, score, work, successor_difference)?;
            value = Some(value.map_or(delta, |prior| prior.hull(delta)));
        }
        value.ok_or_else(|| "empty inventory outcome support".into())
    }

    fn tile(
        &mut self, origin: i64, range: Range<usize>, score: Option<&InventoryFillScore>,
        work: &mut dyn SolverWork,
        successor_difference: &mut impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        work.charge(1)?;
        // Descriptors are immutable during a comparison. Reset discards these
        // identity keys before either review or its allocations can change.
        let score_identity = score.map_or(0, |score| score as *const InventoryFillScore as usize);
        let key = (score_identity, range.start, range.end);
        if let Some(&value) = self.tiles.get(&key) {
            return Ok(value);
        }
        let value = if range.len() <= 4 {
            work.charge(range.len())?;
            let mut value: Option<Interval> = None;
            for index in range.clone() {
                let fill = i64::try_from(i128::from(self.first_fill) + index as i128)
                    .map_err(|_| "inventory continuation fill overflow")?;
                let successor = origin.checked_add(fill).ok_or("reference inventory overflow")?;
                let delta = if fill == 0 { Interval::point(0.0) }
                    else { successor_difference(successor, work)? };
                let delta = if let Some(score) = score {
                    work.charge(score.evaluation_work())?;
                    score.evaluate(fill)?.add(delta)?
                } else { delta };
                value = Some(value.map_or(delta, |prior| prior.hull(delta)));
            }
            value.ok_or("empty inventory continuation tile")?
        } else {
            let middle = range.start + range.len() / 2;
            let left = self.tile(origin, range.start..middle, score, work, successor_difference)?;
            left.hull(self.tile(origin, middle..range.end, score, work, successor_difference)?)
        };
        if range.len() > 4 {
            if self.tiles.len() == self.tiles.capacity() {
                let capacity = self.tiles.len().checked_add(1)
                    .and_then(|count| count.checked_mul(4)).ok_or("inventory cache size overflow")?;
                reserve_solver_items::<((usize, usize, usize), Interval)>(work, capacity)?;
                self.tiles.try_reserve(1)
                    .map_err(|error| format!("inventory continuation cache allocation failed: {error}"))?;
            }
            self.tiles.insert(key, value);
        }
        Ok(value)
    }
}

impl InventoryReviewScores {
    fn validate(&self) -> Result<()> {
        if self.row_scores.len() != self.law.probabilities.len()
            || self.fill_tails.len() != self.row_scores.len()
            || self.row_ends.len() != self.row_scores.len()
            || self.row_ends.last().copied() != Some(self.outcomes.len())
            || self.row_ends.first().is_none_or(|&end| end == 0)
            || self.row_ends.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("inventory review score dimension mismatch".into());
        }
        for score in &self.row_scores { score.validate()?; }
        for law in self.fill_tails.iter().flatten() {
            let tails = law.tails.read().map_err(|_| "FIFO tail cache is poisoned")?;
            if !matches!(law.side, -1 | 1) || law.maximum_lots == 0
                || law.maximum_lots > tails.len()
            {
                return Err("invalid FIFO continuation domain".into());
            }
            // The sole producer validates each tail before appending. Check
            // this descriptor's endpoints without rescanning its shared prefix.
            tails[0].probability()?;
            tails[law.maximum_lots - 1].probability()?;
        }
        for outcome in &self.outcomes {
            outcome.probability.validate()?;
            outcome.score.validate()?;
            if let Some(path) = outcome.path_score { path.validate()?; }
            if outcome.probability.lower < 0.0 || outcome.probability.upper > 1.0
                || outcome.signed_fill_lots.0 > outcome.signed_fill_lots.1
                || outcome.fill_score.is_some_and(|index| index >= self.fill_scores.len())
            {
                return Err("invalid inventory scored outcome".into());
            }
        }
        if self.weights.iter().any(|weight| !weight.is_finite() || *weight < 0.0) {
            return Err("invalid candidate scalar shadow prices".into());
        }
        Ok(())
    }

    /// Keep each private outcome's reward and successor in one conditional
    /// mixture before optimizing the common public event probabilities.
    fn scores_with_continuation(
        &self,
        origin: i64,
        origin_score: Interval,
        scratch: &mut MixtureScratch,
        scores: &mut Vec<Interval>,
        branches: &mut Vec<(Interval, Interval)>,
        continuation: &mut InventoryContinuationQuery,
        fill_continuation: &mut InventoryFillContinuationCache,
        prefix_only: bool,
        work: &mut dyn SolverWork,
        continuation_difference: &mut impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<()> {
        scores.clear();
        scores.reserve_exact(self.row_ends.len());
        let maximum_branches = self.row_ends.iter().scan(0, |start, &end| {
            let count = end - *start;
            *start = end;
            Some(count)
        }).max().unwrap_or(0);
        branches.clear();
        branches.reserve_exact(maximum_branches);
        let mut start = 0;
        for (row, &end) in self.row_ends.iter().enumerate() {
            let expected = self.fill_tails[row].as_ref().map(|tails| {
                self.row_scores[row].add(
                    fill_continuation.evaluate(tails, origin, work, continuation_difference)?,
                )
            }).transpose()?;
            if prefix_only && let Some(expected) = expected {
                scores.push(expected);
                start = end;
                continue;
            }
            branches.clear();
            for outcome in &self.outcomes[start..end] {
                if outcome.probability.upper == 0.0 {
                    continue;
                }
                let value = if let Some(path_score) = outcome.path_score {
                    // The unresolved whole path already includes the order
                    // obligations, its later inventory and terminal settlement.
                    path_score.sub(origin_score)?
                } else {
                    let fill_score = outcome.fill_score.map(|index| &self.fill_scores[index]);
                    let delta = continuation.evaluate(origin, outcome.signed_fill_lots, fill_score,
                        work, continuation_difference)?;
                    if fill_score.is_some() { delta } else { outcome.score.add(delta)? }
                };
                branches.push((outcome.probability, value));
            }
            let mut value = scratch.interval(branches.iter().copied())?;
            if let Some(expected) = expected {
                value = value.clamp(expected.lower, expected.upper)?;
            }
            scores.push(value);
            start = end;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum InventoryRate {
    Vector(ValueVector),
    ReviewedVector { value: ValueVector, review: InventoryReviewScores },
    /// Branch rewards scored before mixing for candidate comparisons.
    Scalar {
        value: Interval,
        review: InventoryReviewScores,
    },
}

impl InventoryState {
    /// Diagnostic: the scored reward flow and the jump rates of this state.
    pub(crate) fn summary(&self, constraints: &OperatingConstraints) -> String {
        let flow = self.rate.score(constraints).map_or_else(|error| error.to_string(), |score| format!("{score:?}"));
        let components = self.rate.components().map(|vector| format!(
            "profit {:?} risk {:?} notional {:?} resources {:?}",
            vector.profit, vector.running_risk, vector.maker_notional, vector.resources,
        ));
        let jumps = self.jumps.iter().take(6)
            .map(|jump| (jump.target_lots, jump.rate_per_second.lower, jump.rate_per_second.upper))
            .collect::<Vec<_>>();
        format!("lots {} flow {flow} {components:?} jumps {} {jumps:?}", self.lots, self.jumps.len())
    }
}

impl InventoryRate {
    fn vector(&self) -> Result<&ValueVector> {
        self.components().ok_or_else(|| "inventory propagation requires materialized reward components".into())
    }

    fn components(&self) -> Option<&ValueVector> {
        match self {
            Self::Vector(value) | Self::ReviewedVector { value, .. } => Some(value),
            Self::Scalar { .. } => None,
        }
    }

    fn score(&self, constraints: &OperatingConstraints) -> Result<Interval> {
        match self {
            Self::Vector(value) | Self::ReviewedVector { value, .. } => constraints.score(value),
            Self::Scalar { value, review } => {
                constraints.validate()?;
                if review.weights != [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]] {
                    return Err("candidate scalar shadow prices changed".into());
                }
                value.validate()?;
                Ok(*value)
            }
        }
    }

    fn review(&self) -> Option<&InventoryReviewScores> {
        match self {
            Self::ReviewedVector { review, .. } | Self::Scalar { review, .. } => Some(review),
            Self::Vector(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InventoryState {
    pub(crate) lots: i64,
    jumps: Vec<InventoryJump>,
    pub(crate) rate: InventoryRate,
    pub(crate) disposal: ValueVector,
    pub(crate) reference_action: Option<ReferenceQuote>,
    original_review: Option<Arc<InventoryOriginalReview>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct InventoryOriginalReview {
    law: Arc<InventoryReviewLaw>,
    /// Source-time domain used to value time-dependent successor obligations.
    reward_source_remaining: Option<Interval>,
    row_ends: Vec<usize>,
    outcomes: Vec<InventoryReviewOutcome>,
}

/// Original-kernel residuals on the frozen publication market cut. This
/// diagnostic includes a terminal deadline when this review reaches T. It
/// does not certify the terminal region across future market states.
#[derive(Debug, Clone, Serialize)]
pub struct InventoryRenewalResidual {
    pub policy_sha256: String,
    pub provisional_inventory_values_sha256: String,
    pub remaining_seconds: Interval,
    pub review_end_ns: u64,
    pub terminal_deadline_probability: Interval,
    pub inventory_lots: (i64, i64),
    pub expected_review_seconds: Interval,
    pub residual: ValueVector,
    pub residual_per_second: ValueVector,
    /// Original-kernel selected Post versus waiting at the live inventory,
    /// under the same provisional continuation and the same review clock.
    pub live_post_advantage: Option<InventoryOriginalPostAdvantage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InventoryOriginalPostAdvantage {
    pub inventory_lots: i64,
    pub side: i8,
    pub price_ticks: i64,
    pub quote_lots: i64,
    pub original_review_advantage_per_second: ValueVector,
}

struct InventoryResidualEvaluation {
    review_end_ns: u64,
    terminal_deadline_probability: Interval,
    expected_review_seconds: Interval,
    residual: ValueVector,
    residual_per_second: ValueVector,
    live_original_value: Option<ValueVector>,
}

fn review_value_per_second(value: &ValueVector, duration: Interval) -> Result<ValueVector> {
    Ok(ValueVector {
        maker_notional: value.maker_notional.div_positive(duration)?,
        profit: value.profit.div_positive(duration)?,
        running_risk: value.running_risk.div_positive(duration)?,
        resources: [value.resources[REQUESTS].div_positive(duration)?,
            value.resources[CAPITAL_SECONDS].div_positive(duration)?],
    })
}

/// A passive quote selected for one inventory coordinate by the Learner.
/// Prices are expressed in venue ticks and quantity in exchange lots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceQuote {
    /// Inventory coordinate at which the quote was selected.
    pub inventory_lots: i64,
    pub side: i8,
    pub price_ticks: i64,
    pub lots: i64,
    /// Advantage over waiting using the final published inventory values, per second.
    pub improvement_per_second: Interval,
    /// Worst paired advantage against every evaluated alternative and waiting.
    #[serde(deserialize_with = "Option::deserialize")]
    pub ranking_margin_per_second: Option<Interval>,
}

/// Conditional outcome at the next review cut under one reference action.
/// Step rewards and order continuation are kept separate until valuation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct InventoryReviewOutcome {
    pub probability: Interval,
    pub signed_fill_lots: (i64, i64),
    /// Net fill support at any intermediate cut, when established by the
    /// original execution branch. Includes both the origin and successor.
    pub signed_fill_prefix_lots: Option<(i64, i64)>,
    pub reward: ValueVector,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_residual: Option<ValueVector>,
    pub path_score: Option<Interval>,
    /// Whole-path wealth already includes every successor contribution.
    pub path_value: Option<Arc<InventoryReviewPath>>,
}

impl InventoryReviewOutcome {
    fn value_at_review(&self) -> Result<ValueVector> {
        match &self.order_residual {
            Some(residual) => self.reward.add(residual),
            None => Ok(self.reward.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct InventoryReviewPath {
    pub conditional_evidence_sha256: Option<String>,
    pub remaining_seconds: Interval,
    pub per_second: ValueVector,
    pub before_end_jumps: ValueVector,
    /// Disposal and the initial request are included once.
    pub fixed: ValueVector,
}

impl InventoryReviewPath {
    pub(crate) fn evaluate(&self, remaining: Interval) -> Result<ValueVector> {
        remaining.validate()?;
        if remaining.lower < self.remaining_seconds.lower || remaining.upper > self.remaining_seconds.upper {
            return Err("Unknown: unresolved command path does not cover the review region".into());
        }
        let value = self.per_second.scale(remaining)?.add(&self.fixed)?;
        if remaining.upper == 0.0 {
            return Ok(value);
        }
        let jumps = if remaining.lower == 0.0 {
            self.before_end_jumps.hull(&ValueVector::zero())?
        } else {
            self.before_end_jumps.clone()
        };
        value.add(&jumps)
    }
}

pub(crate) struct InventoryReviewRow {
    pub probability: Interval,
    pub outcomes: Vec<InventoryReviewOutcome>,
    pub fill_reward: Option<InventoryFillReward>,
    pub fill_tails: Option<InventoryFillTails>,
}

impl InventoryState {
    pub(super) fn waiting(lots: i64, rate: ValueVector, disposal: ValueVector) -> Self {
        Self { lots, jumps: Vec::new(), rate: InventoryRate::Vector(rate), disposal, reference_action: None, original_review: None }
    }

    pub(crate) fn bind_original_waiting_review(
        &mut self, law: &Arc<InventoryReviewLaw>, rewards: Vec<ValueVector>, work: &mut dyn SolverWork,
    ) -> Result<()> {
        if rewards.len() != law.probabilities.len() {
            return Err("waiting rewards differ from the original public review".into());
        }
        reserve_solver_buffers(work, &[
            (rewards.len(), std::mem::size_of::<usize>()),
            (rewards.len(), std::mem::size_of::<InventoryReviewOutcome>()),
            (1, std::mem::size_of::<InventoryOriginalReview>() + 2 * std::mem::size_of::<usize>()),
        ])?;
        work.charge(rewards.len())?;
        let row_ends = (1..=rewards.len()).collect();
        let outcomes = rewards.into_iter().map(|reward| InventoryReviewOutcome {
            probability: Interval::point(1.0), signed_fill_lots: (0, 0), reward,
            signed_fill_prefix_lots: Some((0, 0)),
            order_residual: None,
            path_score: None, path_value: None,
        }).collect();
        self.original_review = Some(Arc::new(InventoryOriginalReview {
            law: Arc::clone(law), reward_source_remaining: None, row_ends, outcomes,
        }));
        Ok(())
    }

    pub(crate) fn bind_waiting_review(
        &mut self, law: &Arc<InventoryReviewLaw>, row_scores: Vec<Interval>, constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<()> {
        constraints.validate()?;
        reserve_solver_buffers(work, &[
            (row_scores.len(), std::mem::size_of::<usize>()),
            (row_scores.len(), std::mem::size_of::<InventoryScoredOutcome>()),
            (row_scores.len(), std::mem::size_of::<Option<InventoryFillTails>>()),
        ])?;
        work.charge(row_scores.len())?;
        let row_ends = (1..=row_scores.len()).collect();
        let outcomes = row_scores.iter().map(|&score| InventoryScoredOutcome {
            probability: Interval::point(1.0), signed_fill_lots: (0, 0), score, fill_score: None, path_score: None,
        }).collect();
        let review = InventoryReviewScores {
            weights: [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]],
            law: Arc::clone(law), row_scores, row_ends, outcomes, has_path_score: false, fill_scores: Vec::new(),
            fill_tails: vec![None; law.probabilities.len()],
        };
        review.validate()?;
        self.rate = InventoryRate::ReviewedVector { value: self.rate.vector()?.clone(), review };
        Ok(())
    }

    /// Freeze a renewal approximation at the current market cut. Each
    /// transition uses expected occurrences per review divided by expected
    /// review duration. All step rewards enter the running flow once.
    pub(crate) fn from_review_scored(
        lots: i64,
        lattice: &std::ops::RangeInclusive<i64>,
        rows: &[InventoryReviewRow],
        law: &Arc<InventoryReviewLaw>,
        reward_source_remaining: Interval,
        disposal: ValueVector,
        constraints: Option<&OperatingConstraints>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if rows.len() != law.probabilities.len()
            || rows.iter().zip(&law.probabilities).any(|(row, probability)| row.probability != *probability)
        {
            return Err("inventory review rows differ from their shared public law".into());
        }
        for row in rows.iter().filter(|row| row.fill_tails.is_some()) {
            let tails = row.fill_tails.as_ref().ok_or("missing FIFO continuation tails")?;
            let maximum = i64::try_from(tails.maximum_lots).map_err(|_| "FIFO quantity support overflow")?;
            let support = match tails.side {
                1 => (0, maximum),
                -1 => (-maximum, 0),
                _ => return Err("invalid FIFO continuation side".into()),
            };
            if !matches!(row.outcomes.as_slice(), [outcome]
                if outcome.probability == Interval::point(1.0) && outcome.signed_fill_lots == support)
            {
                return Err("FIFO continuation must cover the entire conditional order law".into());
            }
        }
        let reviews_per_second = law.reviews_per_second;
        let outcome_count = rows.iter().map(|row| row.outcomes.len()).sum::<usize>();
        charge(work, outcome_count.saturating_add(rows.len()))?;
        reserve_solver_items::<ValueVector>(work, outcome_count.checked_add(rows.len())
            .and_then(|count| count.checked_mul(4)).ok_or("inventory allocation size overflow")?)?;
        // Every conditional row and the outer public law require endpoint
        // mixtures. Admit all reward columns before evaluating this candidate.
        let columns = if constraints.is_some() { 1 } else { 3 + super::reward::RESOURCE_COUNT };
        let mixture_work = std::iter::once(rows.len()).chain(rows.iter().map(|row| row.outcomes.len()))
            .try_fold(0usize, |total, count| {
                let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
                count.checked_mul(2 * levels as usize + 10)
                    .and_then(|units| units.checked_mul(columns))
                    .and_then(|units| total.checked_add(units))
                    .ok_or("inventory reward mixture work overflow")
            })?;
        work.charge(mixture_work)?;
        let maximum_outcomes = rows.iter().map(|row| row.outcomes.len()).max().unwrap_or(0);
        let mixture_capacity = maximum_outcomes.max(rows.len())
            .saturating_mul(2);
        reserve_solver_buffers(work, &[
            (mixture_capacity, std::mem::size_of::<(Interval, f64)>()),
            (mixture_capacity, std::mem::size_of::<f64>()),
            (mixture_capacity, std::mem::size_of::<(Interval, Interval)>()),
        ])?;
        let mut scratch = MixtureScratch::default();
        let point_scan = POINT_SCAN.with(std::cell::Cell::get);
        let rate = if let Some(constraints) = constraints {
            constraints.validate()?;
            let fill_score_count = rows.iter().filter(|row| row.fill_reward.is_some()).count();
            work.charge(fill_score_count)?;
            for reward in rows.iter().filter_map(|row| row.fill_reward.as_ref()) {
                work.charge(reward.execution_bands.len().saturating_mul(2))?;
            }
            reserve_solver_buffers(work, &[
                (rows.len(), std::mem::size_of::<Interval>()),
                (rows.len(), std::mem::size_of::<usize>()),
                (rows.len(), std::mem::size_of::<Option<InventoryFillTails>>()),
                (outcome_count, std::mem::size_of::<InventoryScoredOutcome>()),
                (fill_score_count, std::mem::size_of::<InventoryFillScore>()),
            ])?;
            let mut scores = Vec::with_capacity(rows.len());
            let mut row_ends = Vec::with_capacity(rows.len());
            let mut outcomes = Vec::with_capacity(outcome_count);
            let mut fill_scores = Vec::with_capacity(fill_score_count);
            let mut has_path_score = false;
            let mut branches = Vec::new();
            for row in rows {
                branches.clear();
                let fill_score = if let Some(reward) = &row.fill_reward {
                    if reward.inventory_lots != lots {
                        return Err("fill-conditioned reward changes inventory origin".into());
                    }
                    let index = fill_scores.len();
                    fill_scores.push(reward.scored(constraints)?);
                    Some(index)
                } else { None };
                for outcome in &row.outcomes {
                    let score = constraints.score(&outcome.value_at_review()?)?;
                    has_path_score |= outcome.probability.upper > 0.0 && outcome.path_score.is_some();
                    branches.push((outcome.probability, score));
                    outcomes.push(InventoryScoredOutcome {
                        probability: outcome.probability, signed_fill_lots: outcome.signed_fill_lots, score, fill_score, path_score: outcome.path_score,
                    });
                }
                scores.push(if point_scan { Interval::point(0.0) } else { scratch.interval(branches.iter().copied())? });
                row_ends.push(outcomes.len());
            }
            if point_scan {
                return Ok(Self { lots, jumps: Vec::new(), rate: InventoryRate::Scalar {
                    value: Interval::point(0.0),
                    review: InventoryReviewScores {
                        weights: [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]],
                        law: Arc::clone(law), row_scores: scores, row_ends, outcomes, has_path_score, fill_scores,
                        fill_tails: rows.iter().map(|row| row.fill_tails.clone()).collect(),
                    },
                }, disposal, reference_action: None, original_review: None });
            }
            let separate = scratch.interval(law.probabilities.iter().copied().zip(scores.iter().copied()))?.mul(reviews_per_second)?;
            let joint_rows = law.probabilities.iter().copied().zip(scores.iter().copied()).zip(&law.timing)
                .map(|((p, score), timing)| (p, score, timing.expected_seconds)).collect::<Vec<_>>();
            work.charge(joint_rows.len().saturating_mul(RATIO_PASSES))?;
            let value = match scratch.ratio(&joint_rows) {
                Ok(joint) => joint.clamp(separate.lower, separate.upper)?,
                Err(_) => separate,
            };
            InventoryRate::Scalar {
                value,
                review: InventoryReviewScores {
                    weights: [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]],
                    law: Arc::clone(law), row_scores: scores, row_ends, outcomes, has_path_score, fill_scores,
                    fill_tails: rows.iter().map(|row| row.fill_tails.clone()).collect(),
                },
            }
        } else {
            let mut rewards = Vec::with_capacity(rows.len());
            reserve_solver_items::<(Interval, ValueVector)>(work, maximum_outcomes)?;
            let mut conditional = Vec::new();
            conditional.try_reserve_exact(maximum_outcomes)
                .map_err(|_| "conditional review reward allocation failed")?;
            for row in rows {
                conditional.clear();
                for outcome in &row.outcomes {
                    conditional.push((outcome.probability, outcome.value_at_review()?));
                }
                let values = conditional.iter().map(|(probability, value)| (*probability, value));
                rewards.push((row.probability, ValueVector::conditional_mixture_with(values, &mut scratch)?));
            }
            let separate = ValueVector::conditional_mixture_with(
                rewards.iter().map(|(probability, reward)| (*probability, reward)), &mut scratch,
            )?.scale(reviews_per_second)?;
            work.charge(rewards.len().saturating_mul(RATIO_PASSES * 5))?;
            let mut joint = |component: fn(&ValueVector) -> Interval, separate: Interval| -> Result<Interval> {
                let rows = rewards.iter().zip(&law.timing)
                    .map(|((p, reward), timing)| (*p, component(reward), timing.expected_seconds)).collect::<Vec<_>>();
                Ok(match scratch.ratio(&rows) {
                    Ok(joint) => joint.clamp(separate.lower, separate.upper)?,
                    Err(_) => separate,
                })
            };
            InventoryRate::Vector(ValueVector {
                maker_notional: joint(|v| v.maker_notional, separate.maker_notional)?,
                profit: joint(|v| v.profit, separate.profit)?,
                running_risk: joint(|v| v.running_risk, separate.running_risk)?,
                resources: [
                    joint(|v| v.resources[REQUESTS], separate.resources[REQUESTS])?,
                    joint(|v| v.resources[CAPITAL_SECONDS], separate.resources[CAPITAL_SECONDS])?,
                ],
            })
        };

        // Between consecutive support endpoints the support-only laws have
        // the same required, optional and excluded branches.
        let boundary_count = outcome_count.saturating_mul(2);
        let boundary_levels = usize::BITS - boundary_count.leading_zeros();
        work.charge(boundary_count.saturating_mul(boundary_levels as usize + 1))?;
        reserve_solver_items::<(i128, i128)>(work, boundary_count.saturating_mul(4))?;
        let mut boundaries = BTreeMap::<i128, i128>::new();
        let live_outcomes = rows.iter().filter(|row| row.probability.upper > 0.0)
            .flat_map(|row| &row.outcomes).filter(|outcome| outcome.probability.upper > 0.0);
        for outcome in live_outcomes {
            let (low, high) = outcome.signed_fill_lots;
            let start = lots.checked_add(low).ok_or("reference inventory overflow")?;
            let end = lots.checked_add(high).ok_or("reference inventory overflow")?;
            if start > end || !lattice.contains(&start) || !lattice.contains(&end) {
                return Err("Unknown: reference review exceeds inventory lattice".into());
            }
            *boundaries.entry(i128::from(low)).or_default() += 1;
            *boundaries.entry(i128::from(high) + 1).or_default() -= 1;
        }
        let mut jumps = Vec::new();
        reserve_solver_buffers(work, &[
            (rows.len(), std::mem::size_of::<(Interval, Interval)>()),
            (rows.len(), std::mem::size_of::<(Interval, f64)>()),
            (rows.len(), std::mem::size_of::<f64>()),
        ])?;
        let mut events = Vec::with_capacity(rows.len());
        let varying_tails = rows.iter().any(|row| row.fill_tails.is_some());
        let sorting_levels = usize::BITS - rows.len().saturating_sub(1).leading_zeros();
        let jump_work = rows.len().checked_mul(2 * sorting_levels as usize + 10)
            .and_then(|count| count.checked_add(outcome_count))
            .ok_or("inventory jump work overflow")?;
        let mut ratio_rows = Vec::with_capacity(rows.len());
        let mut rate_at = |change, work: &mut dyn SolverWork| -> Result<Interval> {
            charge(work, jump_work.saturating_mul(RATIO_PASSES))?;
            events.clear();
            ratio_rows.clear();
            for (row, timing) in rows.iter().zip(&law.timing) {
                let mut probability = jump_probability(&row.outcomes, change)?;
                if let Some(tails) = &row.fill_tails {
                    let shared = tails.jump_probability(change)?;
                    probability = probability.clamp(shared.lower, shared.upper)?;
                }
                events.push((row.probability, probability));
                ratio_rows.push((row.probability, probability, timing.expected_seconds));
            }
            // Jumps per second: expected jumps per review over the expected
            // review length, bounded jointly over the same review law.
            let separate = scratch.interval(events.iter().copied())?.probability()?.mul(reviews_per_second)?;
            let rate = match scratch.ratio(&ratio_rows) {
                Ok(joint) => joint.clamp(separate.lower.max(0.0), separate.upper)?,
                Err(_) => separate,
            };
            if rate.upper > 10.0 {
                static LOGGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    let rows = ratio_rows.iter().map(|(p, a, b)| format!(
                        "p[{:.3e},{:.3e}] a[{:.3e},{:.3e}] b[{:.3e},{:.3e}]", p.lower, p.upper, a.lower, a.upper, b.lower, b.upper,
                    )).collect::<Vec<_>>().join("; ");
                    eprintln!("inventory jump rate {change}: [{:.3e},{:.3e}] separate [{:.3e},{:.3e}] rows {}",
                        rate.lower, rate.upper, separate.lower, separate.upper, rows);
                }
            }
            Ok(rate)
        };
        let mut active = 0i128;
        let mut boundaries = boundaries.into_iter().peekable();
        while let Some((start, delta)) = boundaries.next() {
            active += delta;
            let Some(&(end, _)) = boundaries.peek() else { break };
            if active == 0 || (start == 0 && end == 1) {
                continue;
            }
            let change = i64::try_from(start).map_err(|_| "reference inventory overflow")?;
            // Support-only laws are constant between endpoints. Shared FIFO
            // atoms vary at every quantity through T_k-T_(k+1).
            let constant_rate = if varying_tails { None } else { Some(rate_at(change, work)?) };
            if constant_rate.is_some_and(|intensity| intensity.upper == 0.0) {
                continue;
            }
            let width = end - start - if start <= 0 && end > 0 { 1 } else { 0 };
            let width = usize::try_from(width).map_err(|_| "reference fill support exceeds work budget")?;
            charge(work, width)?;
            reserve_solver_items::<InventoryJump>(work, jumps.len().saturating_add(width))?;
            for offset in (start..end).filter(|&offset| offset != 0) {
                let change = i64::try_from(offset).map_err(|_| "reference inventory overflow")?;
                let intensity = match constant_rate {
                    Some(intensity) => intensity,
                    None => rate_at(change, work)?,
                };
                if intensity.upper == 0.0 { continue }
                let rate_per_second = Interval::new(intensity.lower.max(0.0), intensity.upper)?;
                let target_lots = i64::try_from(i128::from(lots) + offset)
                    .map_err(|_| "reference inventory overflow")?;
                jumps.push(InventoryJump { target_lots, rate_per_second });
            }
        }
        // Retain original vectors only for materialized policy rows. The
        // streamed scalar candidates keep their existing compact representation.
        let original_review = if constraints.is_none() {
            reserve_solver_buffers(work, &[
                (rows.len(), std::mem::size_of::<usize>()),
                (outcome_count, std::mem::size_of::<InventoryReviewOutcome>()),
                (1, std::mem::size_of::<InventoryOriginalReview>() + 2 * std::mem::size_of::<usize>()),
            ])?;
            work.charge(outcome_count)?;
            let mut outcomes = Vec::with_capacity(outcome_count);
            let mut row_ends = Vec::with_capacity(rows.len());
            for row in rows {
                outcomes.extend(row.outcomes.iter().cloned());
                row_ends.push(outcomes.len());
            }
            Some(Arc::new(InventoryOriginalReview {
                law: Arc::clone(law), reward_source_remaining: Some(reward_source_remaining), row_ends, outcomes,
            }))
        } else { None };
        Ok(Self { lots, jumps, rate, disposal, reference_action: None, original_review })
    }
}

/// The simplex can put at most the feasible mass on outcomes permitting the
/// jump, and must put at least the feasible mass on outcomes requiring it.
fn jump_probability(outcomes: &[InventoryReviewOutcome], change: i64) -> Result<Interval> {
    let zero = Interval::point(0.0);
    let one = Interval::point(1.0);
    let (mut required, mut optional, mut excluded) = (zero, zero, zero);
    for outcome in outcomes {
        let (low, high) = outcome.signed_fill_lots;
        let bucket = if low == change && high == change {
            &mut required
        } else if (low..=high).contains(&change) {
            &mut optional
        } else {
            &mut excluded
        };
        *bucket = bucket.add(outcome.probability)?;
    }
    // Conditional branch probabilities were validated when mixing the rewards.
    let lower = required.lower.max(one.sub(optional.add(excluded)?)?.lower).max(0.0);
    let upper = required.add(optional)?.upper.min(one.sub(excluded)?.upper).min(1.0);
    Interval::new(lower, upper)
}

impl InventoryState {
    fn exit_rate(&self) -> Result<Interval> {
        Interval::sum(self.jumps.iter().map(|jump| jump.rate_per_second))
    }

    fn validate_in(&self, lattice: &[InventoryState]) -> Result<()> {
        match &self.rate {
            InventoryRate::Vector(value) => value.validate()?,
            InventoryRate::ReviewedVector { value, review } => {
                value.validate()?;
                review.validate()?;
            }
            InventoryRate::Scalar { value, review } => {
                value.validate()?;
                review.validate()?;
            }
        }
        self.disposal.validate()?;
        if self.jumps.windows(2).any(|pair| pair[0].target_lots >= pair[1].target_lots) {
            return Err("inventory generator targets must be sorted and unique".into());
        }
        for jump in &self.jumps {
            jump.rate_per_second.validate()?;
            if jump.rate_per_second.lower < 0.0 || jump.rate_per_second.upper <= 0.0
                || jump.target_lots == self.lots
                || lattice.binary_search_by_key(&jump.target_lots, |row| row.lots).is_err()
            {
                return Err("invalid inventory generator jump".into());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn advantage_rate(
        &self,
        incumbent: &Self,
        origin: Interval,
        constraints: &OperatingConstraints,
        mut successor: impl FnMut(i64) -> Result<Interval>,
    ) -> Result<Interval> {
        self.advantage_rate_paired(incumbent, constraints, &mut InventoryComparisonScratch::default(), |target| successor(target)?.sub(origin))
    }

    fn prepare_quantity_prefix(&self, incumbent: &Self, work: &mut dyn SolverWork) -> Result<()> {
        let count = self.jumps.len().saturating_add(incumbent.jumps.len());
        work.charge(count.saturating_mul(10))?;
        reserve_solver_buffers(work, &[
            (count, std::mem::size_of::<(i64, Interval, Interval, Interval)>()),
            (count, std::mem::size_of::<(i64, Interval, Interval)>()),
            (count, std::mem::size_of::<(i64, Interval, Interval)>()),
        ])
    }

    pub(super) fn prepare_comparison(&self, incumbent: &Self, work: &mut dyn SolverWork) -> Result<()> {
        self.prepare_quantity_prefix(incumbent, work)?;
        let mut units = self.jumps.len().checked_add(incumbent.jumps.len())
            .and_then(|count| count.checked_add(1)).ok_or("inventory comparison work overflow")?;
        if let (Some(left), Some(right)) = (self.rate.review(), incumbent.rate.review())
            && Arc::ptr_eq(&left.law, &right.law)
        {
            let count = left.law.probabilities.len();
            let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
            let sorting = count.saturating_mul(2 * levels as usize + 6);
            units = units.saturating_add(sorting);
            reserve_solver_buffers(work, &[
                (count, std::mem::size_of::<(Interval, f64)>()),
                (count, std::mem::size_of::<f64>()),
            ])?;
        }
        work.charge(units)
    }

    fn prepare_joint_comparison(
        &self, incumbent: &Self, constraints: &OperatingConstraints,
        scratch: &InventoryComparisonScratch, prefix_only: bool, work: &mut dyn SolverWork,
    ) -> Result<bool> {
        let Some((left, right)) = self.common_review(incumbent, constraints) else { return Ok(false) };
        let sorting_work = |count: usize| -> Result<usize> {
            let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
            count.checked_mul(2 * levels as usize + 6).ok_or_else(|| "inventory comparison work overflow".into())
        };
        let mut units = sorting_work(left.row_scores.len())?;
        let mut query_units = 0usize;
        let mut query_blocks = 0usize;
        let mut first_fill = i64::MAX;
        let mut last_fill = i64::MIN;
        let mut maximum_branches = 0;
        let mut scored_scan_units = 0usize;
        let mut maximum_evaluation_work = 0usize;
        for score in left.fill_scores.iter().chain(&right.fill_scores) {
            let evaluation_work = score.evaluation_work();
            scored_scan_units = scored_scan_units.saturating_add(2usize.saturating_add(evaluation_work));
            maximum_evaluation_work = maximum_evaluation_work.max(evaluation_work);
        }
        for review in [left, right] {
            let mut start = 0;
            for (row, &end) in review.row_ends.iter().enumerate() {
                let outcomes = &review.outcomes[start..end];
                let count = end - start;
                start = end;
                if prefix_only && review.fill_tails[row].is_some() { continue }
                maximum_branches = maximum_branches.max(count);
                units = units.saturating_add(sorting_work(count)?);
                for outcome in outcomes {
                    if outcome.probability.upper == 0.0 { continue }
                    if outcome.path_score.is_some() {
                        units = units.saturating_add(3);
                    }
                    let width = i128::from(outcome.signed_fill_lots.1) - i128::from(outcome.signed_fill_lots.0) + 1;
                    let width = usize::try_from(width).map_err(|_| "inventory outcome support exceeds work budget")?;
                    // Include scalar reward evaluation at each leaf when the
                    // reward is conditioned on the same realized fill.
                    let evaluation_work = outcome.fill_score.map_or(0, |index| review.fill_scores[index].evaluation_work());
                    let per_fill = 2usize.saturating_add(evaluation_work);
                    query_units = query_units.saturating_add(width.saturating_mul(per_fill));
                    let levels = width.checked_ilog2().ok_or("empty inventory outcome support")? as usize;
                    query_blocks = query_blocks.saturating_add(2 * levels + 1);
                    first_fill = first_fill.min(outcome.signed_fill_lots.0);
                    last_fill = last_fill.max(outcome.signed_fill_lots.1);
                }
            }
        }
        // Reward-conditioned tiles have distinct immutable descriptor keys.
        // Include all contexts, one scalar evaluation per leaf and repeated
        // short roots in the shared construction bound.
        let span = usize::try_from(i128::from(last_fill) - i128::from(first_fill) + 1)
            .unwrap_or(usize::MAX);
        let root_work = 1usize.saturating_add(4usize.saturating_mul(1usize.saturating_add(maximum_evaluation_work)));
        let shared_query_units = span.saturating_mul(2usize.saturating_add(scored_scan_units))
            .saturating_add(query_blocks.saturating_mul(root_work));
        let tail_units = left.fill_tails.iter().chain(&right.fill_tails)
            .flatten().try_fold(0usize, |total, tails| {
                scratch.fill_continuation.additional(tails, self.lots).checked_mul(4)
                    .and_then(|count| count.checked_add(1))
                    .and_then(|count| total.checked_add(count))
                    .ok_or("FIFO continuation work overflow")
            })?;
        query_units = query_units.min(shared_query_units).saturating_add(scratch.continuation.tiles.capacity())
            .saturating_add(tail_units);
        if units.saturating_add(query_units) > work.remaining() {
            return Ok(false);
        }
        work.charge(units)?;
        let endpoints = maximum_branches.max(left.row_scores.len());
        reserve_solver_buffers(work, &[
            (left.row_scores.len(), 2 * std::mem::size_of::<Interval>()),
            (maximum_branches, std::mem::size_of::<(Interval, Interval)>()),
            (endpoints, std::mem::size_of::<(Interval, f64)>()),
            (endpoints, std::mem::size_of::<f64>()),
        ])?;
        Ok(true)
    }

    fn common_review<'a>(
        &'a self, incumbent: &'a Self, constraints: &OperatingConstraints,
    ) -> Option<(&'a InventoryReviewScores, &'a InventoryReviewScores)> {
        let left = self.rate.review()?;
        let right = incumbent.rate.review()?;
        (Arc::ptr_eq(&left.law, &right.law) && left.weights == right.weights
            && left.weights == [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]])
            .then_some((left, right))
    }

    /// Bounds the uncoupled mass of the live inventory proxy. Under a shared
    /// public row the proxy uses the same time domain for both outcomes.
    pub(super) fn replacement_uncoupled_mass_upper(
        &self, incumbent: &Self, constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let Some((left, right)) = self.common_review(incumbent, constraints) else {
            return Ok(1.0);
        };
        let scan_work = left.outcomes.len().saturating_add(right.outcomes.len()).saturating_mul(2);
        if scan_work > work.remaining() {
            return Ok(1.0);
        }
        work.charge(scan_work)?;
        let atom = |outcome: &InventoryScoredOutcome| {
            if outcome.path_score.is_some() {
                Some((true, 0))
            } else {
                let (low, high) = outcome.signed_fill_lots;
                (low == high).then_some((false, low))
            }
        };
        let certain_atom = |outcomes: &[InventoryScoredOutcome]| {
            let mut positive = outcomes.iter().filter(|outcome| outcome.probability.upper > 0.0);
            let first = atom(positive.next()?)?;
            positive.all(|outcome| atom(outcome) == Some(first)).then_some(first)
        };
        let mass_at = |outcomes: &[InventoryScoredOutcome], fixed| -> Result<f64> {
            let mass = outcomes.iter().filter(|outcome| atom(outcome) == Some(fixed))
                .try_fold(Interval::point(0.0), |sum, outcome| {
                    sum.add(Interval::point(outcome.probability.lower))
                })?;
            Ok(mass.lower.max(0.0))
        };
        let (mut left_start, mut right_start) = (0, 0);
        let mut common = Interval::point(0.0);
        let mut minimum = 1.0_f64;
        for ((&left_end, &right_end), &probability) in left.row_ends.iter().zip(&right.row_ends)
            .zip(&left.law.probabilities)
        {
            let left_row = &left.outcomes[left_start..left_end];
            let right_row = &right.outcomes[right_start..right_end];
            left_start = left_end;
            right_start = right_end;
            let overlap = match (certain_atom(left_row), certain_atom(right_row)) {
                (Some(a), Some(b)) => if a == b { 1.0 } else { 0.0 },
                (Some(fixed), None) => mass_at(right_row, fixed)?,
                (None, Some(fixed)) => mass_at(left_row, fixed)?,
                (None, None) => 0.0,
            };
            minimum = minimum.min(overlap);
            common = common.add(probability.mul(Interval::point(overlap))?)?;
        }
        Ok(Interval::point(1.0).sub(Interval::point(common.lower.max(minimum)))?.probability()?.upper)
    }

    fn joint_advantage_rate(
        &self, incumbent: &Self, constraints: &OperatingConstraints, scratch: &mut InventoryComparisonScratch, origin_score: Interval,
        prefix_only: bool, work: &mut dyn SolverWork,
        mut continuation_difference: impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        if self.lots != incumbent.lots {
            return Err("inventory comparison requires a common origin".into());
        }
        let (left, right) = self.common_review(incumbent, constraints)
            .ok_or("joint inventory comparison lacks a common public law")?;
        let first_fill = left.outcomes.iter().chain(&right.outcomes)
            .filter(|outcome| outcome.probability.upper > 0.0)
            .map(|outcome| outcome.signed_fill_lots.0).min()
            .ok_or("empty inventory outcome support")?;
        // Reward descriptors can change between candidates. Clear their
        // tiles while retaining FIFO sums on this scratch's fixed H basis.
        scratch.continuation.reset(first_fill, work)?;
        left.scores_with_continuation(self.lots, origin_score, &mut scratch.mixture, &mut scratch.left_scores,
            &mut scratch.branches, &mut scratch.continuation, &mut scratch.fill_continuation,
            prefix_only, work, &mut continuation_difference)?;
        right.scores_with_continuation(self.lots, origin_score, &mut scratch.mixture, &mut scratch.right_scores,
            &mut scratch.branches, &mut scratch.continuation, &mut scratch.fill_continuation,
            prefix_only, work, &mut continuation_difference)?;
        let separate = scratch.mixture.difference(left.law.probabilities.iter().copied()
            .zip(scratch.left_scores.iter().copied().zip(scratch.right_scores.iter().copied()))
            .map(|(p, (a, b))| (p, a, b)))?.mul(left.law.reviews_per_second)?;
        charge(work, left.law.probabilities.len().saturating_mul(RATIO_PASSES))?;
        joint_paired_rate(&left.law, &scratch.left_scores, &scratch.right_scores, separate, &mut scratch.mixture)
    }

    pub(super) fn compare_review(
        &self, incumbent: &Self, constraints: &OperatingConstraints, scratch: &mut InventoryComparisonScratch, origin_score: Interval,
        work: &mut dyn SolverWork,
        continuation_difference: impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<(Interval, Option<Interval>)> {
        scratch.quantity_prefix.last_jump_advantage = None;
        let score = self.compare_review_until(
            incumbent, constraints, scratch, origin_score, work, None, continuation_difference,
        )?;
        Ok((score, scratch.quantity_prefix.last_jump_advantage))
    }

    pub(super) fn compare_review_until(
        &self, incumbent: &Self, constraints: &OperatingConstraints, scratch: &mut InventoryComparisonScratch, origin_score: Interval,
        work: &mut dyn SolverWork, sufficient: Option<&dyn Fn(Interval) -> bool>,
        mut continuation_difference: impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        if self.lots != incumbent.lots {
            return Err("inventory comparison requires a common origin".into());
        }
        if let Some(sufficient) = sufficient
            && self.common_review(incumbent, constraints).is_some()
        {
            let units = self.jumps.len().checked_add(incumbent.jumps.len())
                .and_then(|n| n.checked_add(1)).ok_or("inventory comparison work overflow")?;
            work.charge(units)?;
            let flow = self.rate.score(constraints)?.sub(incumbent.rate.score(constraints)?)?;
            self.prepare_quantity_prefix(incumbent, work)?;
            let bound = self.advantage_with_flow(incumbent, flow, &mut scratch.quantity_prefix, |target| continuation_difference(target, work))?;
            if sufficient(bound) {
                return Ok(bound);
            }
        }
        self.prepare_comparison(incumbent, work)?;
        let coarse = self.advantage_rate_paired(incumbent, constraints, scratch,
            |target| continuation_difference(target, work))?;
        record_stage("coarse", coarse);
        if sufficient.is_some_and(|enough| enough(coarse)) {
            return Ok(coarse);
        }
        self.refine_joint_comparison(incumbent, constraints, scratch, origin_score, coarse, work, continuation_difference)
    }

    fn refine_joint_comparison(
        &self, incumbent: &Self, constraints: &OperatingConstraints, scratch: &mut InventoryComparisonScratch, origin_score: Interval,
        mut coarse: Interval, work: &mut dyn SolverWork,
        mut continuation_difference: impl FnMut(i64, &mut dyn SolverWork) -> Result<Interval>,
    ) -> Result<Interval> {
        if !coarse.contains(0.0) || !self.has_continuation_uncertainty(incumbent) {
            return Ok(coarse);
        }
        let shared_fill = self.common_review(incumbent, constraints).is_some_and(|(left, right)| {
            left.fill_tails.iter().chain(&right.fill_tails).any(Option::is_some)
        });
        if shared_fill && self.prepare_joint_comparison(incumbent, constraints, scratch, true, work)? {
            let prefix = self.joint_advantage_rate(incumbent, constraints, scratch, origin_score,
                true, work, &mut continuation_difference)?;
            record_stage("shared-fill joint", prefix);
            coarse = coarse.clamp(prefix.lower, prefix.upper)?;
            if !coarse.contains(0.0) { return Ok(coarse) }
        }
        if !self.prepare_joint_comparison(incumbent, constraints, scratch, false, work)? {
            return Ok(coarse);
        }
        let joint = self.joint_advantage_rate(incumbent, constraints, scratch, origin_score,
            false, work, &mut continuation_difference)?;
        record_stage("joint", joint);
        coarse.clamp(joint.lower, joint.upper)
    }

    fn has_continuation_uncertainty(&self, other: &Self) -> bool {
        [self, other].iter().any(|state| !state.jumps.is_empty()
            || state.rate.review().is_some_and(|review| review.has_path_score))
    }

    pub(super) fn advantage_rate_paired(
        &self,
        incumbent: &Self,
        constraints: &OperatingConstraints,
        scratch: &mut InventoryComparisonScratch,
        continuation_difference: impl FnMut(i64) -> Result<Interval>,
    ) -> Result<Interval> {
        let flow = self.paired_flow_difference(incumbent, constraints, &mut scratch.mixture)?;
        self.advantage_with_flow(incumbent, flow, &mut scratch.quantity_prefix, continuation_difference)
    }

    fn paired_flow_difference(
        &self,
        incumbent: &Self,
        constraints: &OperatingConstraints,
        scratch: &mut MixtureScratch,
    ) -> Result<Interval> {
        if self.lots != incumbent.lots {
            return Err("inventory comparison requires a common origin".into());
        }
        let mut advantage = match (self.rate.components(), incumbent.rate.components()) {
            (Some(left), Some(right)) => constraints.score(&left.sub(right)?)?,
            _ => self.rate.score(constraints)?.sub(incumbent.rate.score(constraints)?)?,
        };
        if let (Some(left), Some(right)) = (self.rate.review(), incumbent.rate.review())
            && Arc::ptr_eq(&left.law, &right.law)
            && left.weights == right.weights
            && left.weights == [constraints.running_risk, constraints.resources[REQUESTS], constraints.resources[CAPITAL_SECONDS]]
        {
            if left.row_scores.len() != left.law.probabilities.len() || right.row_scores.len() != left.law.probabilities.len() {
                return Err("inventory paired review dimension mismatch".into());
            }
            let separate = scratch.difference(left.law.probabilities.iter().copied()
                .zip(left.row_scores.iter().copied().zip(right.row_scores.iter().copied()))
                .map(|(p, (a, b))| (p, a, b)))?.mul(left.law.reviews_per_second)?;
            let paired = joint_paired_rate(&left.law, &left.row_scores, &right.row_scores, separate, scratch)?;
            advantage = advantage.clamp(paired.lower, paired.upper)?;
        }
        Ok(advantage)
    }

    fn advantage_with_flow(
        &self,
        incumbent: &Self,
        mut advantage: Interval,
        prefix: &mut InventoryQuantityPrefix,
        mut continuation_difference: impl FnMut(i64) -> Result<Interval>,
    ) -> Result<Interval> {
        let flow = advantage;
        record_stage("flow", flow);
        let capacity = self.jumps.len().saturating_add(incumbent.jumps.len());
        prefix.paired_rates.clear();
        prefix.paired_rates.try_reserve_exact(capacity)
            .map_err(|error| format!("paired rate allocation failed: {error}"))?;
        visit_jump_rate_differences(&self.jumps, &incumbent.jumps, |target, rate_difference| {
            let difference = continuation_difference(target)?;
            prefix.paired_rates.push((target, rate_difference, difference));
            advantage = advantage.add(rate_difference.mul(difference)?)?;
            Ok(())
        })?;
        let jump_advantage = prefix.evaluate(self.lots)?;
        record_stage("paired jumps", advantage.sub(flow).unwrap_or(advantage));
        record_stage("telescoped jumps", jump_advantage);
        prefix.last_jump_advantage = Some(jump_advantage);
        let telescoped = flow.add(jump_advantage)?;
        advantage.clamp(telescoped.lower, telescoped.upper)
    }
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
    pub model_error: ValueVector,
}

pub struct InventoryPolicy {
    states: Vec<InventoryState>,
    poisson_tail_tolerance: f64,
    maximum_solver_work: usize,
    maximum_command_attempts: u128,
    time_value_tolerance: ValueVector,
    funding: Vec<InventoryFunding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenInventoryPolicy {
    rows: Vec<FrozenInventoryRow>,
    /// Best bid and ask ticks at the solve cut; live execution keeps each
    /// quote's distance from its own side's touch (#485).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    touch_ticks: Option<[i64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenInventoryRow {
    lots: i64,
    action: FrozenInventoryAction,
    /// SMDP advantage of the action over waiting, per second.
    #[serde(default, skip_serializing_if = "is_zero")]
    improvement_per_second: f64,
    rate: ValueVector,
    jumps: Vec<InventoryJump>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum FrozenInventoryAction {
    Wait,
    Post { side: i8, price_ticks: i64, lots: i64 },
}

/// Rows without an SMDP advantage serialize as before #579, so existing
/// checkpoints keep their canonical bytes.
fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

impl FrozenInventoryPolicy {
    pub(crate) fn actions(&self) -> impl Iterator<Item = (i64, FrozenInventoryAction)> + '_ {
        self.rows.iter().map(|row| (row.lots, row.action))
    }

    /// The policy's quote at `lots`, re-anchored to the current touch at the
    /// same distance from its own side's touch as at the solve cut, with its
    /// SMDP advantage per second. None for Wait or without a solve touch.
    pub(crate) fn current_quote(&self, lots: i64, touch_ticks: [i64; 2]) -> Option<(i8, i64, i64, f64)> {
        let solved = self.touch_ticks?;
        let row = self.rows.iter().find(|row| row.lots == lots)?;
        let FrozenInventoryAction::Post { side, price_ticks, lots } = row.action else { return None };
        let price = if side > 0 {
            touch_ticks[0] - (solved[0] - price_ticks)
        } else {
            touch_ticks[1] + (price_ticks - solved[1])
        };
        Some((side, price, lots, row.improvement_per_second))
    }

    pub(crate) fn validate(&self, lattice: &[i64]) -> Result<()> {
        if self.rows.is_empty() || self.rows.len() != lattice.len() {
            return Err("frozen policy does not cover the inventory lattice".into());
        }
        for (row, &lots) in self.rows.iter().zip(lattice) {
            if row.lots != lots {
                return Err("frozen policy inventory differs from the solved lattice".into());
            }
            row.rate.validate()?;
            if let FrozenInventoryAction::Post { side, price_ticks, lots } = row.action
                && (!matches!(side, -1 | 1) || price_ticks <= 0 || lots <= 0)
            {
                return Err("invalid frozen reference quote".into());
            }
            if row.jumps.windows(2).any(|pair| pair[0].target_lots >= pair[1].target_lots) {
                return Err("frozen policy jump targets must be sorted and unique".into());
            }
            for jump in &row.jumps {
                jump.rate_per_second.validate()?;
                if jump.rate_per_second.lower < 0.0 || jump.rate_per_second.upper <= 0.0
                    || jump.target_lots == row.lots || lattice.binary_search(&jump.target_lots).is_err()
                {
                    return Err("invalid frozen policy jump".into());
                }
            }
        }
        Ok(())
    }

    /// Bounds the score change between two frozen policies on a common schedule.
    pub(crate) fn perturbation(
        &self, updated: &[InventoryState], values: &InventoryValues,
        source_boundary: &InventoryBoundary, updated_boundary: &InventoryBoundary,
        constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        work.charge(self.rows.len())?;
        self.validate(values.lots())?;
        if updated.len() != self.rows.len() || !source_boundary.same_schedule(updated_boundary) {
            return Err("frozen policy perturbation requires the source lattice".into());
        }
        let zero = Interval::point(0.0);
        reserve_solver_items::<Interval>(work, values.bands.len())?;
        let mut forcing = vec![zero; values.bands.len()];
        for (index, (source, next)) in self.rows.iter().zip(updated).enumerate() {
            if source.lots != next.lots {
                return Err("candidate generator differs from the frozen inventory lattice".into());
            }
            next.validate_in(updated)?;
            let flow = constraints.score(&next.rate.vector()?.sub(&source.rate)?)?;
            let size = source.jumps.len().saturating_add(next.jumps.len());
            work.charge(size)?;
            let mut deltas = Vec::new();
            reserve_solver_items::<(usize, Interval)>(work, size)?;
            deltas.try_reserve_exact(size).map_err(|error| error.to_string())?;
            visit_jump_rate_differences(&next.jumps, &source.jumps, |lots, change| {
                let target = values.lots.binary_search(&lots)
                    .map_err(|_| "frozen jump leaves the source lattice")?;
                deltas.push((target, change));
                Ok(())
            })?;
            for (bound, band) in forcing.iter_mut().zip(&values.bands) {
                work.charge(deltas.len().saturating_add(1))?;
                let residual = deltas.iter().try_fold(flow, |residual, &(target, change)| {
                    let difference = constraints.score(&band[target].sub(&band[index])?)?;
                    residual.add(change.mul(difference)?)
                })?;
                *bound = bound.hull(residual);
            }
        }
        let mut error = zero;
        if source_boundary.terminal != updated_boundary.terminal {
            for (old, new) in source_boundary.terminal.iter().zip(&updated_boundary.terminal) {
                work.charge(1)?;
                error = error.hull(constraints.score(&new.disposal.sub(&old.disposal)?)?);
            }
        }
        // Include zero at each cash boundary for horizons at or after settlement.
        for (old, new) in source_boundary.funding.iter().zip(&updated_boundary.funding) {
            if old.cash_by_state == new.cash_by_state {
                continue;
            }
            let mut cash_change = zero;
            for (&before, &after) in old.cash_by_state.iter().zip(&new.cash_by_state) {
                work.charge(1)?;
                cash_change = cash_change.hull(after.sub(before)?);
            }
            error = error.add(cash_change)?;
        }
        forcing.into_iter().zip(values.nodes.windows(2)).try_fold(error, |error, (rate, time)| {
            let duration = Interval::point(time[1]).sub(Interval::point(time[0]))?;
            error.add(rate.mul(Interval::new(0.0, duration.upper)?)?)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryValues {
    horizon: f64,
    lots: Vec<i64>,
    nodes: Vec<f64>,
    /// Values exactly at nodes, after any settlement at the current cut.
    points: Vec<Vec<ValueVector>>,
    /// Enclosures on the open intervals between adjacent nodes.
    bands: Vec<Vec<ValueVector>>,
}

/// Range extrema reused within a single decision over one published lattice.
pub(super) struct InventoryQuery<'a> {
    values: &'a InventoryValues,
    tiles: HashMap<(bool, usize, usize, usize, usize), ValueVector>,
    tile_limit: usize,
}

impl<'a> InventoryQuery<'a> {
    pub(super) fn new(values: &'a InventoryValues) -> Self {
        // One entry per source cell at most. A miss beyond this limit still
        // combines cached descendants and the remaining source cells.
        let tile_limit = values.points.len().saturating_add(values.bands.len())
            .saturating_mul(values.lots.len());
        Self { values, tiles: HashMap::new(), tile_limit }
    }

    #[cfg(test)]
    pub(super) fn evaluate(&mut self, inventory: (i64, i64), remaining: Interval) -> Result<ValueVector> {
        let mut work = usize::MAX;
        self.evaluate_with_work(inventory, remaining, &mut work)
    }

    pub(super) fn evaluate_with_work(
        &mut self, inventory: (i64, i64), remaining: Interval, work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        let (points, bands) = self.values.time_slices(remaining)?;
        self.evaluate_slices_with_work(inventory, points, bands, work)
    }

    fn evaluate_slices_with_work(
        &mut self, inventory: (i64, i64), points: Range<usize>, bands: Range<usize>, work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        let (start, end) = self.values.covered_indices(inventory)?;
        let lots = start..end + 1;
        let mut result = None;
        for (is_band, times) in [(false, points), (true, bands)] {
            if times.len().saturating_mul(lots.len()) <= 4 {
                charge(work, times.len().saturating_mul(lots.len()))?;
                let source = if is_band { &self.values.bands } else { &self.values.points };
                if let Some(value) = rectangle_hull(source, times, lots.clone())? {
                    include_hull(&mut result, &value)?;
                }
                continue;
            }
            for time in dyadic_blocks(times) {
                for lot in dyadic_blocks(lots.clone()) {
                    include_hull(&mut result, &self.tile(is_band, time.clone(), lot, work)?)?;
                }
            }
        }
        result.ok_or_else(|| "Unknown: inventory query has no time coverage".into())
    }

    /// Split the successor query at each frozen cash jump. Review cash is
    /// paired only with the successor slices that exclude that future cash.
    fn successor_through_funding(
        &mut self, inventory: (i64, i64), prefix_inventory: (i64, i64), next: Interval,
        funding: &[InventoryFunding], source: Interval, work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        let (first, last) = self.values.covered_indices(prefix_inventory)?;
        let mut settled = Interval::point(0.0);
        let mut result = None;
        let mut upper = next.upper;
        for cash in funding.iter().rev() {
            work.charge(1)?;
            let boundary = cash.remaining_seconds;
            if cash.earliest_ns < cash.settlement_ns
                && ((source.lower <= cash.earliest_remaining_seconds && source.upper > boundary)
                    || (next.lower <= cash.earliest_remaining_seconds && next.upper > boundary))
            {
                return Err("Unknown: original review overlaps an uncertain Funding boundary".into());
            }
            if upper > boundary {
                let (mut points, bands) = self.values.time_slices(Interval::new(boundary, upper)?)?;
                // The boundary node is post-settlement. Only the open band
                // above it includes this cash in the frozen continuation.
                points.start += 1;
                let mut value = self.evaluate_slices_with_work(inventory, points, bands, work)?;
                value.profit = value.profit.add(settled)?;
                include_hull(&mut result, &value)?;
                upper = boundary;
            }
            let mut payments = cash.cash_by_state.get(first..=last)
                .ok_or("Unknown: Funding has no cash bounds for the branch's inventory at settlement")?
                .iter().copied();
            work.charge(last - first + 1)?;
            let payment = payments.next().ok_or("empty Funding inventory support")?;
            let mut payment = payments.fold(payment, Interval::hull);
            if source.lower <= cash.earliest_remaining_seconds {
                // Some source cuts are already on the settled side.
                payment = payment.hull(Interval::point(0.0));
            }
            settled = settled.add(payment)?;
        }
        let mut value = self.evaluate_with_work(inventory, Interval::new(next.lower, upper)?, work)?;
        value.profit = value.profit.add(settled)?;
        include_hull(&mut result, &value)?;
        result.ok_or_else(|| "Unknown: Funding successor lacks time coverage".into())
    }

    fn tile(
        &mut self, is_band: bool, times: Range<usize>, lots: Range<usize>, work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        charge(work, 1)?;
        let key = (is_band, times.start, times.end, lots.start, lots.end);
        if let Some(value) = self.tiles.get(&key) {
            return Ok(value.clone());
        }
        let area = times.len().saturating_mul(lots.len());
        let value = if area <= 4 {
            charge(work, area)?;
            let source = if is_band { &self.values.bands } else { &self.values.points };
            rectangle_hull(source, times, lots)?.ok_or("empty inventory query tile")?
        } else if times.len() >= lots.len() {
            let middle = times.start + times.len() / 2;
            let left = self.tile(is_band, times.start..middle, lots.clone(), work)?;
            left.hull(&self.tile(is_band, middle..times.end, lots, work)?)?
        } else {
            let middle = lots.start + lots.len() / 2;
            let left = self.tile(is_band, times.clone(), lots.start..middle, work)?;
            left.hull(&self.tile(is_band, times, middle..lots.end, work)?)?
        };
        // Descendant tiles remain reusable even after the bounded cache fills.
        if area > 1 && self.tiles.len() < self.tile_limit {
            if self.tiles.len() == self.tiles.capacity() {
                let capacity = self.tiles.len().checked_add(1)
                    .and_then(|count| count.checked_mul(4)).ok_or("inventory cache size overflow")?;
                reserve_solver_items::<((bool, usize, usize, usize, usize), ValueVector)>(work, capacity)?;
                self.tiles.try_reserve(1)
                    .map_err(|error| format!("inventory cache allocation failed: {error}"))?;
            }
            self.tiles.insert(key, value.clone());
        }
        Ok(value)
    }

}

fn dyadic_blocks(mut range: Range<usize>) -> impl Iterator<Item = Range<usize>> {
    std::iter::from_fn(move || {
        let length = range.len();
        if length == 0 {
            return None;
        }
        let size = 1 << range.start.trailing_zeros().min(length.ilog2());
        let start = range.start;
        range.start += size;
        Some(start..range.start)
    })
}

fn include_hull(result: &mut Option<ValueVector>, value: &ValueVector) -> Result<()> {
    *result = Some(match result.take() {
        Some(previous) => previous.hull(value)?,
        None => value.clone(),
    });
    Ok(())
}

fn rectangle_hull(
    source: &[Vec<ValueVector>],
    times: Range<usize>,
    lots: Range<usize>,
) -> Result<Option<ValueVector>> {
    let mut result = None;
    for row in &source[times] {
        for value in &row[lots.clone()] {
            include_hull(&mut result, value)?;
        }
    }
    Ok(result)
}

/// The uniformized generator acting on value vectors. A fill moves inventory
/// only to the targets in its state's jump list, so one application costs
/// the generator's entries (n plus all jumps), never n^2. No transition
/// matrix power is formed: powers of a banded generator double their
/// bandwidth, and the Poisson tail makes every entry of a dense power nonzero.
struct SparsePropagation {
    intensity: f64,
    /// Row r owns entries row_ends[r]..row_ends[r + 1], diagonal first.
    row_ends: Vec<usize>,
    targets: Vec<usize>,
    probabilities: Vec<Interval>,
    rates: Vec<ValueVector>,
    /// Componentwise hull of zero and every state's flow rate.
    rate_hull: ValueVector,
    /// Scalar work of one traversal of the generator entries.
    stride: usize,
}

/// Value buffers shared by every propagation step of one solve.
struct SparseScratch {
    terminal: Vec<ValueVector>,
    rate_term: Vec<ValueVector>,
    cumulative: Vec<ValueVector>,
    next: Vec<ValueVector>,
    mixture: MixtureScratch,
    /// Per refinement depth, the last step enclosure and its flow part.
    flows: Vec<Option<(Interval, Vec<ValueVector>)>>,
    /// The last extrapolated stretch's step enclosure and flow part.
    stretch_flow: Option<(Interval, Vec<ValueVector>)>,
}

/// Reward components in a fixed order, for per-component endpoint bounds.
fn value_parts(value: &ValueVector) -> [Interval; 5] {
    [value.maker_notional, value.profit, value.running_risk, value.resources[REQUESTS], value.resources[CAPITAL_SECONDS]]
}

fn from_parts(parts: [Interval; 5]) -> ValueVector {
    let [maker_notional, profit, running_risk, requests, capital] = parts;
    ValueVector { maker_notional, profit, running_risk, resources: [requests, capital] }
}

/// Bounds on the initial time derivative of the exact lower and upper
/// endpoint semigroups started from the published endpoint vectors.
///
/// Per component, the lower endpoint follows a robust value function l(h)
/// whose step map T is monotone and commutes with adding a constant to every
/// state (each admissible kernel is stochastic). Started from the point
/// vector u <= l(h), the exact trajectory T_s(u) is a lower bound for l(h+s),
/// and min_q of its derivative never decreases: T_s(x) - T_s(y) >= min(x - y).
/// Hence l(h+s) >= u + s * min_q (r + G u)_q, minimizing over admissible
/// rates G. The upper endpoint is symmetric with maxima.
struct EndpointDrift {
    lower_minimum: [f64; 5],
    lower_span: [f64; 5],
    upper_maximum: [f64; 5],
    upper_span: [f64; 5],
}

impl SparsePropagation {
    fn row(&self, index: usize) -> impl Iterator<Item = (Interval, usize)> + Clone + '_ {
        let entries = self.row_ends[index]..self.row_ends[index + 1];
        self.probabilities[entries.clone()].iter().copied().zip(self.targets[entries].iter().copied())
    }

    /// input <- P input, row by row as a conditional mixture over the row's
    /// support. Row masses are validated once when the rows are built, and
    /// every input value is a validated enclosure from the solve.
    fn apply(&self, input: &mut Vec<ValueVector>, next: &mut Vec<ValueVector>, mixture: &mut MixtureScratch) -> Result<()> {
        for (index, value) in next.iter_mut().enumerate() {
            *value = ValueVector::validated_conditional_mixture(
                self.row(index).map(|(probability, target)| (probability, &input[target])), mixture,
            )?;
        }
        std::mem::swap(input, next);
        Ok(())
    }
}

fn charge(work: &mut dyn SolverWork, amount: usize) -> Result<()> {
    work.charge(amount)
}

struct PoissonWeights {
    terms: Vec<(Interval, Interval)>,
    tail: Interval,
}

impl PoissonWeights {
    fn new(duration: Interval, intensity: f64, tolerance: f64, work: &mut dyn SolverWork) -> Result<Self> {
        let mean = duration.mul(Interval::point(intensity))?;
        let one = Interval::point(1.0);
        let mut weight = Interval::point(0.0).sub(mean)?.exp()?.probability()?;
        let mut terms = Vec::new();
        loop {
            charge(work, 1)?;
            if terms.len() == terms.capacity() {
                let capacity = terms.len().saturating_mul(2).max(4);
                reserve_solver_items::<(Interval, Interval)>(work, capacity)?;
                terms.try_reserve_exact(capacity - terms.len())
                    .map_err(|error| format!("inventory solver allocation failed: {error}"))?;
            }
            let holding_count = Interval::point((terms.len() + 1) as f64);
            terms.push((weight, duration.mul(weight)?.div_positive(holding_count)?));
            weight = weight.mul(mean)?.div_positive(holding_count)?.probability()?;
            // Start at the first omitted mass. Every subsequent mass ratio
            // is at most mean/(k+2) after retaining terms 0 through k.
            let ratio = mean.div_positive(Interval::point((terms.len() + 1) as f64))?;
            if ratio.upper < 1.0 {
                let upper = weight.div_positive(one.sub(ratio)?)?.upper;
                if upper <= tolerance {
                    return Ok(Self { terms, tail: Interval::new(0.0, upper)? });
                }
            }
        }
    }
}

impl InventoryBoundary {
    pub(crate) fn same_schedule(&self, other: &Self) -> bool {
        self.terminal.iter().map(|row| row.lots).eq(other.terminal.iter().map(|row| row.lots))
            && self.funding.iter().map(|cash| {
                (cash.earliest_ns, cash.settlement_ns, cash.earliest_remaining_seconds, cash.remaining_seconds)
            }).eq(other.funding.iter().map(|cash| {
                (cash.earliest_ns, cash.settlement_ns, cash.earliest_remaining_seconds, cash.remaining_seconds)
            }))
    }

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
        charge(work, states.len())?;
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
        charge(work, indices.len().saturating_mul(self.funding.len()))?;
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
            })
        }).collect::<Result<Vec<_>>>()?;
        let policy = InventoryPolicy {
            states,
            poisson_tail_tolerance: self.poisson_tail_tolerance,
            maximum_solver_work: self.maximum_solver_work,
            maximum_command_attempts: self.maximum_command_attempts,
            time_value_tolerance: self.time_value_tolerance.clone(),
            funding,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.model_error.validate()?;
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
        self.states.iter().try_for_each(|state| state.validate_in(&self.states))
    }

    /// The uniformized generator in row-compressed form, with the flow rates
    /// its Poisson series accumulates. Built once per solve.
    fn sparse_propagation(&self, intensity: f64, work: &mut dyn SolverWork) -> Result<SparsePropagation> {
        let n = self.states.len();
        let entries = self.states.iter().try_fold(n, |sum, state| sum.checked_add(state.jumps.len()))
            .ok_or("inventory work overflow")?;
        charge(work, entries)?;
        reserve_solver_buffers(work, &[
            (n + 1, std::mem::size_of::<usize>()),
            (entries, std::mem::size_of::<(usize, Interval)>()),
            (n, std::mem::size_of::<ValueVector>()),
        ])?;
        let lambda = Interval::point(intensity);
        let mut row_ends = Vec::with_capacity(n + 1);
        let mut targets = Vec::with_capacity(entries);
        let mut probabilities = Vec::with_capacity(entries);
        row_ends.push(0);
        for (index, state) in self.states.iter().enumerate() {
            let exit = state.exit_rate()?;
            targets.push(index);
            probabilities.push(Interval::point(1.0).sub(exit.div_positive(lambda)?)?.probability()?);
            for jump in &state.jumps {
                targets.push(self.states.binary_search_by_key(&jump.target_lots, |state| state.lots)
                    .map_err(|_| "inventory jump outside lattice")?);
                probabilities.push(jump.rate_per_second.div_positive(lambda)?.probability()?);
            }
            row_ends.push(targets.len());
            let row = row_ends[index]..targets.len();
            validate_mixture_mass_iter(probabilities[row].iter().map(|&probability| (probability, ())))?;
        }
        let rates = self.states.iter().map(|state| state.rate.vector().cloned()).collect::<Result<Vec<_>>>()?;
        let rate_hull = rates.iter().try_fold(ValueVector::zero(), |bound, value| bound.hull(value))?;
        Ok(SparsePropagation { intensity, row_ends, targets, probabilities, rates, rate_hull, stride: entries })
    }

    /// Reserve the solve's step buffers once. Mixture scratch grows at most
    /// to twice the longest generator row.
    fn sparse_scratch(sparse: &SparsePropagation, work: &mut dyn SolverWork) -> Result<SparseScratch> {
        let n = sparse.rates.len();
        let row = sparse.row_ends.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or(0);
        reserve_solver_buffers(work, &[
            (n, std::mem::size_of::<[ValueVector; 4]>()),
            (row, std::mem::size_of::<[(Interval, f64); 2]>()),
            (row, std::mem::size_of::<[f64; 2]>()),
        ])?;
        Ok(SparseScratch {
            terminal: Vec::with_capacity(n),
            rate_term: Vec::with_capacity(n),
            cumulative: Vec::with_capacity(n),
            next: vec![ValueVector::zero(); n],
            mixture: MixtureScratch::default(),
            flows: Vec::new(),
            stretch_flow: None,
        })
    }

    /// The flow part of one step, sum_k flow_weight_k sum_{j<=k} P^j r. It
    /// does not depend on the values, so steps of equal length share it.
    fn step_flow(
        sparse: &SparsePropagation, scratch: &mut SparseScratch, weights: &PoissonWeights, work: &mut dyn SolverWork,
    ) -> Result<Vec<ValueVector>> {
        reserve_solver_items::<ValueVector>(work, sparse.rates.len())?;
        let SparseScratch { rate_term, cumulative, next, mixture, .. } = scratch;
        rate_term.clear();
        rate_term.extend_from_slice(&sparse.rates);
        cumulative.clear();
        cumulative.extend_from_slice(&sparse.rates);
        let mut flow = vec![ValueVector::zero(); sparse.rates.len()];
        for (k, &(_, flow_weight)) in weights.terms.iter().enumerate() {
            charge(work, sparse.stride.saturating_mul(2))?;
            for (value, cumulative) in flow.iter_mut().zip(cumulative.iter()) {
                *value = value.add(&cumulative.scale(flow_weight)?)?;
            }
            if k + 1 == weights.terms.len() {
                break;
            }
            sparse.apply(rate_term, next, mixture)?;
            for (sum, rate) in cumulative.iter_mut().zip(rate_term.iter()) {
                *sum = sum.add(rate)?;
            }
        }
        Ok(flow)
    }

    /// values <- exp(duration L) values + flow: the truncated Poisson series
    /// of uniformized terminal terms, the step's flow part, and an enclosure
    /// of the omitted Poisson mass.
    fn sparse_action(
        sparse: &SparsePropagation, scratch: &mut SparseScratch, duration: Interval, weights: &PoissonWeights,
        flow: &[ValueVector], values: &mut [ValueVector], work: &mut dyn SolverWork,
    ) -> Result<()> {
        let tail_bound = values.iter().try_fold(ValueVector::zero(), |bound, value| bound.hull(value))?
            .add(&sparse.rate_hull.scale(duration)?)?;
        let SparseScratch { terminal, next, mixture, .. } = scratch;
        terminal.clear();
        terminal.extend_from_slice(values);
        values.fill(ValueVector::zero());
        for (k, &(weight, _)) in weights.terms.iter().enumerate() {
            charge(work, sparse.stride)?;
            for (value, terminal) in values.iter_mut().zip(terminal.iter()) {
                *value = value.add(&terminal.scale(weight)?)?;
            }
            if k + 1 == weights.terms.len() {
                break;
            }
            sparse.apply(terminal, next, mixture)?;
        }
        let remainder = tail_bound.scale(weights.tail)?;
        for (value, flow) in values.iter_mut().zip(flow) { *value = value.add(flow)?.add(&remainder)?; }
        Ok(())
    }

    /// The value after `steps` equal uniformized steps across [start, end].
    /// Splits at one refinement depth have nearly equal step lengths; the
    /// flow part is reused whenever the step enclosure is bitwise equal.
    #[allow(clippy::too_many_arguments)]
    fn propagate(
        &self, start: f64, end: f64, values: &[ValueVector], steps: usize, depth: usize,
        sparse: &SparsePropagation, scratch: &mut SparseScratch, work: &mut dyn SolverWork,
    ) -> Result<Vec<ValueVector>> {
        let step = Interval::point(end).sub(Interval::point(start))?.div_positive(Interval::point(steps as f64))?;
        let weights = PoissonWeights::new(step, sparse.intensity, self.poisson_tail_tolerance, work)?;
        if scratch.flows.len() <= depth {
            reserve_solver_items::<Option<(Interval, Vec<ValueVector>)>>(work, depth + 1)?;
            scratch.flows.resize_with(depth + 1, || None);
        }
        let flow = match scratch.flows[depth].take() {
            Some((cached, flow)) if cached == step => flow,
            _ => Self::step_flow(sparse, scratch, &weights, work)?,
        };
        let mut next = values.to_vec();
        for _ in 0..steps {
            Self::sparse_action(sparse, scratch, step, &weights, &flow, &mut next, work)?;
        }
        scratch.flows[depth] = Some((step, flow));
        Ok(next)
    }

    /// Endpoint drift bounds from the lower and upper endpoint point vectors.
    fn endpoint_drift(&self, sparse: &SparsePropagation, values: &[ValueVector], work: &mut dyn SolverWork) -> Result<EndpointDrift> {
        charge(work, sparse.stride.saturating_mul(2))?;
        let endpoint = |value: &ValueVector, upper: bool| from_parts(value_parts(value)
            .map(|part| Interval::point(if upper { part.upper } else { part.lower })));
        let mut drift = EndpointDrift {
            lower_minimum: [f64::INFINITY; 5], lower_span: [0.0; 5],
            upper_maximum: [f64::NEG_INFINITY; 5], upper_span: [0.0; 5],
        };
        let mut lower_maximum = [f64::NEG_INFINITY; 5];
        let mut upper_minimum = [f64::INFINITY; 5];
        for (index, (state, value)) in self.states.iter().zip(values).enumerate() {
            let targets = &sparse.targets[sparse.row_ends[index] + 1..sparse.row_ends[index + 1]];
            for upper in [false, true] {
                let origin = endpoint(value, upper);
                // Interval rates make each jump term an enclosure over every admissible rate.
                let rate = state.jumps.iter().zip(targets).try_fold(state.rate.vector()?.clone(), |rate, (jump, &target)| {
                    rate.add(&endpoint(&values[target], upper).sub(&origin)?.scale(jump.rate_per_second)?)
                })?;
                for (component, part) in value_parts(&rate).into_iter().enumerate() {
                    if upper {
                        drift.upper_maximum[component] = drift.upper_maximum[component].max(part.upper);
                        upper_minimum[component] = upper_minimum[component].min(part.upper);
                    } else {
                        drift.lower_minimum[component] = drift.lower_minimum[component].min(part.lower);
                        lower_maximum[component] = lower_maximum[component].max(part.lower);
                    }
                }
            }
        }
        for component in 0..5 {
            drift.lower_span[component] = lower_maximum[component] - drift.lower_minimum[component];
            drift.upper_span[component] = drift.upper_maximum[component] - upper_minimum[component];
        }
        Ok(drift)
    }

    /// Enclosure of H over [h, h + length] from the drift bounds at h.
    fn drift_band(values: &[ValueVector], drift: &EndpointDrift, length: Interval) -> Result<Vec<ValueVector>> {
        let span = Interval::new(0.0, length.upper)?;
        values.iter().map(|value| {
            let mut parts = value_parts(value);
            for (component, part) in parts.iter_mut().enumerate() {
                let lower = Interval::point(part.lower).add(span.mul(Interval::point(drift.lower_minimum[component]))?)?.lower;
                let upper = Interval::point(part.upper).add(span.mul(Interval::point(drift.upper_maximum[component]))?)?.upper;
                *part = Interval::new(lower, upper)?;
            }
            Ok(from_parts(parts))
        }).collect()
    }

    /// Enclosure of H over one propagated step [h, h + duration]: the
    /// contraction of the global derivative hull, the chord bound from the
    /// curvature hull, and the endpoint drift bounds, intersected.
    fn segment_band(
        &self, sparse: &SparsePropagation, values: &[ValueVector], next: &[ValueVector], duration: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<ValueVector>> {
        charge(work, self.states.len())?;
        // dH/dh = exp(hL)(LH(0)+r). A stochastic semigroup contracts
        // the componentwise global hull of the initial derivative.
        // Jump targets are the generator row after its diagonal entry.
        let jump_targets = |index: usize| &sparse.targets[sparse.row_ends[index] + 1..sparse.row_ends[index + 1]];
        let derivatives = self.states.iter().zip(values).enumerate().map(|(index, (state, value))| {
            state.jumps.iter().zip(jump_targets(index)).try_fold(state.rate.vector()?.clone(), |flow, (jump, &target)| {
                flow.add(&values[target].sub(value)?.scale(jump.rate_per_second)?)
            })
        }).collect::<Result<Vec<_>>>()?;
        // H''(h) = exp(hL)LH'(0). The chord error is bounded by h^2/8
        // times the curvature magnitude, and vanishes for affine value paths.
        let curvatures = self.states.iter().zip(&derivatives).enumerate().map(|(index, (state, origin))| {
            state.jumps.iter().zip(jump_targets(index)).try_fold(ValueVector::zero(), |sum, (jump, &target)| {
                sum.add(&derivatives[target].sub(origin)?.scale(jump.rate_per_second)?)
            })
        }).collect::<Result<Vec<_>>>()?;
        // Row q of exp(hL) mixes only states reachable from q, so its
        // derivative and curvature lie in the hulls over that set. Use the
        // lattice interval enclosing it (a superset, hence still valid); a
        // waiting state reaches only itself and keeps an affine path.
        let n = self.states.len();
        charge(work, n.saturating_mul(4))?;
        let mut reach = (0..n).map(|index| (index, index)).collect::<Vec<_>>();
        loop {
            let mut changed = false;
            for index in 0..n {
                let (mut low, mut high) = reach[index];
                for &target in jump_targets(index) {
                    low = low.min(reach[target].0);
                    high = high.max(reach[target].1);
                }
                if (low, high) != reach[index] {
                    reach[index] = (low, high);
                    changed = true;
                }
            }
            if !changed { break }
            charge(work, n)?;
        }
        let derivative_hulls = RangeHull::new(&derivatives)?;
        let curvature_hulls = RangeHull::new(&curvatures)?;
        let chord_factor = duration.mul(duration)?.scale(0.125)?.upper;
        let flow_time = Interval::new(0.0, duration.upper)?;
        let chord_time = Interval::new(-chord_factor, chord_factor)?;
        let drift = self.endpoint_drift(sparse, values, work)?;
        let drift_bands = Self::drift_band(values, &drift, duration)?;
        values.iter().zip(next).zip(&drift_bands).zip(&reach).map(|(((left, right), drift_band), &(low, high))| {
            let flow = derivative_hulls.hull(low, high)?.hull(&ValueVector::zero())?.scale(flow_time)?;
            let chord_error = curvature_hulls.hull(low, high)?.hull(&ValueVector::zero())?.scale(chord_time)?;
            left.add(&flow)?.intersect(&left.hull(right)?.add(&chord_error)?)?.intersect(drift_band)
        }).collect()
    }

    /// Propagate a Funding-free stretch outside every query window. Steps
    /// continue until the endpoint drift bounds carried over the remaining
    /// length are within the time tolerance; the rest of the stretch is then
    /// covered by those bounds and by the monotone one-step bounds, and only
    /// the stretch end and one band over the stretch are published.
    #[allow(clippy::too_many_arguments)]
    fn extrapolated_segment(
        &self, end: f64, values: Vec<ValueVector>, step: Interval, steps: usize, sparse: &SparsePropagation,
        scratch: &mut SparseScratch, work: &mut dyn SolverWork, output: &mut InventoryValues,
    ) -> Result<Vec<ValueVector>> {
        reserve_solver_items::<ValueVector>(work, values.len().saturating_mul(8))?;
        let weights = PoissonWeights::new(step, sparse.intensity, self.poisson_tail_tolerance, work)?;
        // Funding periods of equal length share their step and its flow part.
        let flow = match scratch.stretch_flow.take() {
            Some((cached, flow)) if cached == step => flow,
            _ => Self::step_flow(sparse, scratch, &weights, work)?,
        };
        let tolerance = value_parts(&self.time_value_tolerance);
        let mut current = values;
        let mut previous: Option<Vec<ValueVector>> = None;
        let mut band: Option<Vec<ValueVector>> = None;
        let include = |band: &mut Option<Vec<ValueVector>>, part: Vec<ValueVector>| -> Result<()> {
            *band = Some(match band.take() {
                None => part,
                Some(prior) => prior.iter().zip(&part).map(|(left, right)| left.hull(right)).collect::<Result<_>>()?,
            });
            Ok(())
        };
        let mut taken = 0usize;
        let next = loop {
            let left = steps - taken;
            if left == 0 {
                break current;
            }
            if let Some(previous) = &previous {
                // The one-step increments of the computed endpoints settle to
                // a common drift; their spread times the steps still to come
                // is what the monotone bound gives away against stepping on.
                let increments = Self::step_drift(&current, previous)?;
                if (0..5).all(|component| {
                    (left as f64) * (increments.lower_span[component] + increments.upper_span[component])
                        <= tolerance[component].upper
                }) {
                    // The exact remaining length is left times the exact step.
                    let length = step.mul(Interval::point(left as f64))?;
                    let drift = self.endpoint_drift(sparse, &current, work)?;
                    include(&mut band, Self::drift_band(&current, &drift, length)?)?;
                    break Self::extrapolate(&current, &drift, &increments, length, left)?;
                }
            }
            charge(work, sparse.stride)?;
            let mut next = current.clone();
            Self::sparse_action(sparse, scratch, step, &weights, &flow, &mut next, work)?;
            include(&mut band, self.segment_band(sparse, &current, &next, step, work)?)?;
            previous = Some(std::mem::replace(&mut current, next));
            taken += 1;
        };
        scratch.stretch_flow = Some((step, flow));
        output.nodes.push(end);
        output.points.push(next.clone());
        output.bands.push(band.ok_or("inventory stretch published no band")?);
        Ok(next)
    }

    /// Per component, the least lower-endpoint and greatest upper-endpoint
    /// one-step increments across states, with their spreads.
    fn step_drift(current: &[ValueVector], previous: &[ValueVector]) -> Result<EndpointDrift> {
        let mut drift = EndpointDrift {
            lower_minimum: [f64::INFINITY; 5], lower_span: [0.0; 5],
            upper_maximum: [f64::NEG_INFINITY; 5], upper_span: [0.0; 5],
        };
        let mut lower_maximum = [f64::NEG_INFINITY; 5];
        let mut upper_minimum = [f64::INFINITY; 5];
        for (now, before) in current.iter().zip(previous) {
            for (component, (now, before)) in value_parts(now).into_iter().zip(value_parts(before)).enumerate() {
                let lower = Interval::point(now.lower).sub(Interval::point(before.lower))?;
                let upper = Interval::point(now.upper).sub(Interval::point(before.upper))?;
                drift.lower_minimum[component] = drift.lower_minimum[component].min(lower.lower);
                lower_maximum[component] = lower_maximum[component].max(lower.upper);
                drift.upper_maximum[component] = drift.upper_maximum[component].max(upper.upper);
                upper_minimum[component] = upper_minimum[component].min(upper.lower);
            }
        }
        for component in 0..5 {
            drift.lower_span[component] = lower_maximum[component] - drift.lower_minimum[component];
            drift.upper_span[component] = drift.upper_maximum[component] - upper_minimum[component];
        }
        Ok(drift)
    }

    /// Endpoint bounds `left` steps after the current cut. With u0 the lower
    /// endpoints one step earlier and u1 the current ones, the computed step
    /// gives u1 <= T(u0) for the exact step map T of the lower endpoint, so
    /// T(u1) >= T(u0 + a) = T(u0) + a >= u1 + a for a = min_q (u1 - u0)_q, and
    /// by induction l(h + k step) >= u1 + k a (MacQueen). The drift bound
    /// u1 + length * min_q (r + G u1)_q is a second valid lower bound; the
    /// larger is kept. Upper endpoints are symmetric.
    fn extrapolate(
        current: &[ValueVector], drift: &EndpointDrift, increments: &EndpointDrift, length: Interval, left: usize,
    ) -> Result<Vec<ValueVector>> {
        let count = Interval::point(left as f64);
        current.iter().map(|value| {
            let mut parts = value_parts(value);
            for (component, part) in parts.iter_mut().enumerate() {
                let start = |endpoint: f64| Interval::point(endpoint);
                let lower = start(part.lower).add(length.mul(start(drift.lower_minimum[component]))?)?.lower
                    .max(start(part.lower).add(count.mul(start(increments.lower_minimum[component]))?)?.lower);
                let upper = start(part.upper).add(length.mul(start(drift.upper_maximum[component]))?)?.upper
                    .min(start(part.upper).add(count.mul(start(increments.upper_maximum[component]))?)?.upper);
                *part = Interval::new(lower, upper)?;
            }
            Ok(from_parts(parts))
        }).collect()
    }

    /// Equal uniformized steps across a duration enclosure. Uniformization is
    /// exact for any step length; the step is halved only until exp(-mean) is
    /// a normal binary64, so the first series weight keeps full relative
    /// precision. Longer steps need fewer Poisson terms per unit of mean
    /// (about 18 at mean 1, 1.3 at 700).
    fn uniform_steps(duration: Interval, intensity: f64) -> Result<(Interval, usize)> {
        let mut length = duration.upper;
        let mut steps = 1usize;
        while length * intensity > MAXIMUM_STEP_POISSON_MEAN {
            length *= 0.5;
            steps = steps.checked_mul(2).ok_or("inventory step count overflow")?;
        }
        Ok((duration.div_positive(Interval::point(steps as f64))?, steps))
    }

    /// Consecutive Funding periods outside every query window. Every period
    /// is propagated with one common duration enclosure D (the hull of the
    /// periods) and the hull C of their settlement cash, so each computed
    /// period map lies below psi(x) = min over d in D of T_d(x) + min C and
    /// above its upper counterpart, for every period at once. Both are
    /// monotone and commute with constant shifts, so once two consecutive
    /// period-end vectors are known the MacQueen bounds carry the endpoints
    /// over the remaining periods: l(t_p + k) >= u_p + k a with
    /// a = min_q (u_p - u_{p-1})_q. Published nodes stay before their own
    /// settlement, whose cash interval is removed from the period-end bound.
    #[allow(clippy::too_many_arguments)]
    fn periodic_run(
        &self, times: &[f64], cashes: &[&InventoryFunding], values: Vec<ValueVector>, sparse: &SparsePropagation,
        scratch: &mut SparseScratch, work: &mut dyn SolverWork, output: &mut InventoryValues,
    ) -> Result<Vec<ValueVector>> {
        let periods = cashes.len();
        if times.len() != periods + 1 || periods == 0 {
            return Err("invalid inventory Funding period run".into());
        }
        let mut duration: Option<Interval> = None;
        for pair in times.windows(2) {
            let length = Interval::point(pair[1]).sub(Interval::point(pair[0]))?;
            duration = Some(duration.map_or(length, |prior| prior.hull(length)));
        }
        let duration = duration.ok_or("empty inventory Funding period run")?;
        let (step, steps) = Self::uniform_steps(duration, sparse.intensity)?;
        charge(work, periods.saturating_mul(self.states.len()))?;
        reserve_solver_items::<Interval>(work, self.states.len())?;
        let cash = (0..self.states.len()).map(|state| {
            let mut hull: Option<Interval> = None;
            for settlement in cashes {
                let cash = *settlement.cash_by_state.get(state).ok_or("Funding has no cash for an inventory state")?;
                hull = Some(hull.map_or(cash, |prior| prior.hull(cash)));
            }
            hull.ok_or_else(|| "empty Funding cash hull".into())
        }).collect::<Result<Vec<_>>>()?;
        let tolerance = value_parts(&self.time_value_tolerance);
        let mut current = values;
        let mut previous: Option<Vec<ValueVector>> = None;
        for period in 0..periods {
            let left = periods - period;
            if let Some(previous) = &previous {
                let increments = Self::step_drift(&current, previous)?;
                if (0..5).all(|component| {
                    (left as f64) * (increments.lower_span[component] + increments.upper_span[component])
                        <= tolerance[component].upper
                }) {
                    let drift = self.endpoint_drift(sparse, &current, work)?;
                    let mut settled = current.clone();
                    for skipped in 1..=left {
                        work.charge(self.states.len())?;
                        reserve_solver_items::<ValueVector>(work, self.states.len().saturating_mul(2))?;
                        let band = Self::shifted_drift_band(&current, &increments, &drift, skipped - 1, duration)?;
                        settled = Self::shifted(&current, &increments, skipped)?;
                        let mut point = settled.clone();
                        for (value, cash) in point.iter_mut().zip(&cashes[period + skipped - 1].cash_by_state) {
                            value.profit = value.profit.sub(*cash)?;
                        }
                        output.nodes.push(times[period + skipped]);
                        output.points.push(point);
                        output.bands.push(band);
                    }
                    return Ok(settled);
                }
            }
            let mut next = self.extrapolated_segment(times[period + 1], current.clone(), step, steps, sparse, scratch, work, output)?;
            for (value, cash) in next.iter_mut().zip(&cash) {
                value.profit = value.profit.add(*cash)?;
            }
            previous = Some(std::mem::replace(&mut current, next));
        }
        Ok(current)
    }

    /// The MacQueen endpoint bounds `count` steps after the current cut.
    fn shifted(current: &[ValueVector], increments: &EndpointDrift, count: usize) -> Result<Vec<ValueVector>> {
        let count = Interval::point(count as f64);
        current.iter().map(|value| {
            let mut parts = value_parts(value);
            for (component, part) in parts.iter_mut().enumerate() {
                let lower = Interval::point(part.lower).add(count.mul(Interval::point(increments.lower_minimum[component]))?)?.lower;
                let upper = Interval::point(part.upper).add(count.mul(Interval::point(increments.upper_maximum[component]))?)?.upper;
                *part = Interval::new(lower, upper)?;
            }
            Ok(from_parts(parts))
        }).collect()
    }

    /// Enclosure of H through one period that starts `count` periods after
    /// the current cut. The exact endpoint trajectories from u + count a and
    /// from mu + count b are shifts of those from u and mu, so the drift
    /// bounds computed at the current cut apply unchanged.
    fn shifted_drift_band(
        current: &[ValueVector], increments: &EndpointDrift, drift: &EndpointDrift, count: usize, length: Interval,
    ) -> Result<Vec<ValueVector>> {
        let count = Interval::point(count as f64);
        let span = Interval::new(0.0, length.upper)?;
        current.iter().map(|value| {
            let mut parts = value_parts(value);
            for (component, part) in parts.iter_mut().enumerate() {
                let lower = Interval::point(part.lower)
                    .add(count.mul(Interval::point(increments.lower_minimum[component]))?)?
                    .add(span.mul(Interval::point(drift.lower_minimum[component]))?)?.lower;
                let upper = Interval::point(part.upper)
                    .add(count.mul(Interval::point(increments.upper_maximum[component]))?)?
                    .add(span.mul(Interval::point(drift.upper_maximum[component]))?)?.upper;
                *part = Interval::new(lower, upper)?;
            }
            Ok(from_parts(parts))
        }).collect()
    }

    /// Remaining times the reference improvement and its consumers query:
    /// the source domain and every successor up to one review deadline earlier.
    fn query_window(&self, remaining: Interval) -> Result<Interval> {
        let deadline = self.states.iter().flat_map(|state| {
            state.original_review.iter().map(|review| review.law.deadline_seconds.upper)
                .chain(state.rate.review().map(|review| review.law.deadline_seconds.upper))
        }).fold(0.0_f64, f64::max);
        let lower = Interval::point(remaining.lower).sub(Interval::point(deadline))?.lower.max(0.0);
        Interval::new(lower, remaining.upper)
    }

    /// One synchronous local improvement over the publication's remaining-time domain.
    /// Each row of alternatives contains other qualified actions for the
    /// corresponding inventory, with the same terminal disposal contract.
    #[cfg(test)]
    pub fn solve_reference(
        self,
        horizon: f64,
        remaining: Interval,
        alternatives: Vec<Vec<InventoryState>>,
        constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<(Self, InventoryValues)> {
        if alternatives.len() != self.states.len() {
            return Err("inventory reference alternatives do not match the state lattice".into());
        }
        let coordinates = self.states.iter().map(|state| state.lots).collect::<Vec<_>>();
        self.improve_reference(horizon, remaining, constraints, work, |_, _, _, _| Ok((ValueVector::zero(), ())),
            |state, selected, offset, _| {
                if let Some(selected) = selected {
                    return Ok((vec![selected.clone()], None));
                }
                let index = coordinates.binary_search(&state.lots)
                    .map_err(|_| "inventory reference state is outside its source lattice")?;
                let end = offset.saturating_add(64).min(alternatives[index].len());
                Ok((alternatives[index][offset..end].to_vec(),
                    (end < alternatives[index].len()).then_some(end)))
            })
            .map(|(policy, values, _, _)| (policy, values))
    }

    pub(crate) fn improve_reference<T>(
        mut self,
        horizon: f64,
        remaining: Interval,
        constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
        model_error_for_policy: impl FnOnce(&Self, &InventoryValues, &[Option<InventoryState>], &mut dyn SolverWork) -> Result<(ValueVector, T)>,
        mut scan: impl FnMut(
            &InventoryState, Option<&InventoryState>, usize, &mut dyn SolverWork,
        ) -> Result<(Vec<InventoryState>, Option<usize>)>,
    ) -> Result<(Self, InventoryValues, Vec<bool>, T)> {
        remaining.validate()?;
        if remaining.lower < 0.0 || remaining.upper <= 0.0 || remaining.upper > horizon
        {
            return Err("invalid inventory improvement domain".into());
        }
        work.constrain(self.maximum_solver_work);
        let window = self.query_window(remaining)?;
        let values = self.solve(horizon, &[window], work)?;
        let mut query = InventoryQuery::new(&values);
        charge(work, self.states.len())?;
        let (points, bands) = values.time_slices(remaining)?;
        let slices = points.len().saturating_add(bands.len());
        reserve_solver_buffers(work, &[
            (self.states.len(), std::mem::size_of::<Option<Interval>>()),
            (self.states.len(), std::mem::size_of::<bool>()),
            (self.states.len(), std::mem::size_of::<(usize, InventoryState)>()),
        ])?;
        let mut scored_values = vec![None; self.states.len()];
        let mut value_at = |lots, work: &mut dyn SolverWork| {
            let (index, _) = values.covered_indices((lots, lots))?;
            if let Some(score) = scored_values[index] {
                return Ok(score);
            }
            charge(work, slices)?;
            let score = constraints.score(&query.evaluate_with_work((lots, lots), remaining, work)?)?;
            scored_values[index] = Some(score);
            Ok::<_, String>(score)
        };
        let mut changes = Vec::with_capacity(self.states.len());
        let mut possibly_positive = vec![false; self.states.len()];
        // Anytime improvement: the scan uses a quarter of the wall time left
        // when it starts, so the whole solve stays within half of its review
        // and the next control can install before this one ends. States not
        // reached keep their incumbent action; any reference policy yields
        // rigorous values, so stopping early only leaves the reference less
        // improved.
        let phase_started = std::time::Instant::now();
        let scan_deadline = work.time_left().map(|left| std::time::Instant::now() + left / 4);
        let mut scanned = 0usize;
        for (index, incumbent) in self.states.iter().enumerate() {
            if scan_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                break;
            }
            scanned += 1;
            let mut comparison_scratch = InventoryComparisonScratch::default();
            let origin = value_at(incumbent.lots, work)?;
            reserve_solver_buffers(work, &[
                (self.states.len(), std::mem::size_of::<[(i64, Interval); 4]>()),
            ])?;
            let mut paired_deltas = HashMap::<i64, Interval>::new();
            let mut compare = |left: &InventoryState, right: &InventoryState, winning_estimate: Option<f64>, work: &mut dyn SolverWork| {
                let work_units = left.jumps.len().checked_add(right.jumps.len())
                    .and_then(|count| count.checked_add(1)).ok_or("inventory work overflow")?;
                if let Some(cutoff) = winning_estimate
                    && left.common_review(right, constraints).is_some()
                {
                    charge(work, work_units)?;
                    let flow = left.rate.score(constraints)?.sub(right.rate.score(constraints)?)?;
                    left.prepare_quantity_prefix(right, work)?;
                    let bound = left.advantage_with_flow(right, flow, &mut comparison_scratch.quantity_prefix,
                        |lots| value_at(lots, work)?.sub(origin))?;
                    if bound.upper <= cutoff {
                        return Ok(bound);
                    }
                }
                left.prepare_comparison(right, work)?;
                let flow = left.paired_flow_difference(right, constraints, &mut comparison_scratch.mixture)?;
                let coarse = left.advantage_with_flow(right, flow, &mut comparison_scratch.quantity_prefix,
                    |lots| value_at(lots, work)?.sub(origin))?;
                let refine_cost = work_units.saturating_mul(slices.saturating_add(1));
                if !coarse.contains(0.0) || !left.has_continuation_uncertainty(right)
                    || refine_cost > work.remaining()
                {
                    return Ok(coarse);
                }
                charge(work, work_units)?;
                let mut continuation_difference = |target, work: &mut dyn SolverWork| {
                    if let Some(&delta) = paired_deltas.get(&target) {
                        return Ok(delta);
                    }
                    charge(work, slices)?;
                    let (target_index, _) = values.covered_indices((target, target))?;
                    let delta = values.paired_score_difference(
                        index, target_index, points.clone(), bands.clone(), constraints,
                    )?;
                    paired_deltas.insert(target, delta);
                    Ok(delta)
                };
                left.prepare_quantity_prefix(right, work)?;
                let paired = left.advantage_with_flow(right, flow, &mut comparison_scratch.quantity_prefix,
                    |target| continuation_difference(target, work))?;
                let refined = coarse.clamp(paired.lower, paired.upper)?;
                left.refine_joint_comparison(right, constraints, &mut comparison_scratch, origin,
                    refined, work, continuation_difference)
            };
            let mut best: Option<(InventoryState, Interval)> = None;
            let mut offset = Some(0);
            while let Some(start) = offset {
                let (choices, next) = scan(incumbent, None, start, work)?;
                if next.is_some_and(|next| next <= start) {
                    return Err("inventory surface scan did not advance".into());
                }
                offset = next;
                for choice in choices {
                    if choice.lots != incumbent.lots || choice.disposal != incumbent.disposal {
                        return Err("reference action changes inventory or terminal disposal contract".into());
                    }
                    choice.validate_in(&self.states)?;
                    let winning_estimate = best.as_ref().map_or(0.0, |(_, score)| score.midpoint());
                    let advantage = compare(&choice, incumbent, Some(winning_estimate), work)?;
                    possibly_positive[index] |= advantage.upper > 0.0;
                    if !super::reward::positive_advantage_admitted(advantage) {
                        continue;
                    }
                    let replace = if let Some((winner, score)) = &best {
                        if advantage.lower > score.upper {
                            true
                        } else if advantage.upper < score.lower {
                            false
                        } else {
                            let difference = compare(&choice, winner, None, work)?;
                            super::reward::positive_advantage_admitted(difference)
                                || (difference.midpoint() == 0.0 && advantage.lower > score.lower)
                        }
                    } else {
                        true
                    };
                    if replace {
                        best = Some((choice, advantage));
                    }
                }
            }
            if let Some((winner, _)) = best {
                changes.push((index, winner));
            }
        }
        drop(value_at);
        drop(query);
        drop(scored_values);
        let unchanged = changes.is_empty();
        let initial_values = if unchanged { Some(values) } else { None };
        let mut replaced = Vec::new();
        if !unchanged {
            reserve_solver_items::<Option<InventoryState>>(work, self.states.len())?;
            replaced.resize_with(self.states.len(), || None);
        }
        for (index, action) in changes {
            let complete = if matches!(action.rate, InventoryRate::Scalar { .. }) {
                let (mut rows, next) = scan(&self.states[index], Some(&action), 0, work)?;
                if rows.len() != 1 || next.is_some() {
                    return Err("selected reference could not materialize on its source cut".into());
                }
                let mut complete = rows.pop().ok_or("selected reference reward is missing")?;
                if complete.lots != action.lots || complete.jumps != action.jumps || complete.disposal != action.disposal {
                    return Err("materialized reference changes the selected transition".into());
                }
                let scalar = action.rate.score(constraints)?;
                let full_score = constraints.score(complete.rate.vector()?)?;
                if scalar.upper < full_score.lower || full_score.upper < scalar.lower {
                    return Err("materialized reference scalar and vector flows disagree".into());
                }
                complete.reference_action = action.reference_action;
                complete
            } else {
                constraints.score(action.rate.vector()?)?;
                action
            };
            let waiting = std::mem::replace(&mut self.states[index], complete);
            replaced[index] = Some(waiting);
        }
        let scan_ms = phase_started.elapsed().as_millis();
        let mut values = match initial_values {
            Some(values) => values,
            None => self.solve(horizon, &[window], work)?,
        };
        let resolve_ms = phase_started.elapsed().as_millis();
        // The selected policy's semigroup enclosure is the residual operand.
        // Apply model error before rechecking any action on that policy.
        let model_error_result = model_error_for_policy(&self, &values, &replaced, work);
        eprintln!("inventory improvement: scanned {scanned}/{} states in {scan_ms} ms, re-solve at {resolve_ms} ms, model error at {} ms ({})",
            self.states.len(), phase_started.elapsed().as_millis(),
            model_error_result.as_ref().map_or_else(|error| error.to_string(), |(error, _)| format!(
                "profit {:?} risk {:?} notional {:?}", error.profit, error.running_risk, error.maker_notional)));
        let (model_error, provisional) = model_error_result?;
        let model_error = model_error.hull(&ValueVector::zero())?;
        if unchanged && model_error == ValueVector::zero() {
            return Ok((self, values, possibly_positive, provisional));
        }
        if model_error != ValueVector::zero() {
            for row in values.points.iter_mut().chain(&mut values.bands) {
                work.charge(row.len())?;
                for value in row {
                    *value = with_model_error(value, &model_error)?;
                }
            }
        }
        let (points, bands) = values.time_slices(remaining)?;
        let slices = points.len().saturating_add(bands.len());
        // Policy improvement changes H at every coordinate. Rebind both the
        // selected quote and the waiting decisions to this final H before
        // publishing any positivity or ranking claim. The rescan is anytime:
        // it uses half of the wall time left; a state it does not reach keeps
        // the conservative claims (possibly positive, no ranking margin).
        let rescan_deadline = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        for index in 0..self.states.len() {
            let rescan = !rescan_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
            let mut comparison_scratch = InventoryComparisonScratch::default();
            possibly_positive[index] = false;
            let original = replaced.get(index).and_then(Option::as_ref);
            let waiting = original.unwrap_or(&self.states[index]);
            work.charge(slices)?;
            let origin_score = values.score_at_slices(index, points.clone(), bands.clone(), constraints)?;
            reserve_solver_items::<[(i64, Interval); 4]>(work, self.states.len())?;
            let mut paired_deltas = HashMap::<i64, Interval>::new();
            let mut compare = |left: &InventoryState, right: &InventoryState, sufficient: Option<&dyn Fn(Interval) -> bool>, work: &mut dyn SolverWork| {
                left.compare_review_until(right, constraints, &mut comparison_scratch, origin_score, work, sufficient, |target, work| {
                    if let Some(&delta) = paired_deltas.get(&target) {
                        return Ok(delta);
                    }
                    charge(work, slices)?;
                    let (target_index, _) = values.covered_indices((target, target))?;
                    let delta = values.paired_score_difference(
                        index, target_index, points.clone(), bands.clone(), constraints,
                    )?;
                    paired_deltas.insert(target, delta);
                    Ok(delta)
                })
            };
            let selected = &self.states[index];
            let improvement = if original.is_some() {
                let value = compare(selected, waiting, None, work)?;
                if !super::reward::positive_advantage_admitted(value) {
                    return Err(format!(
                        "Unknown: selected reference at inventory {} lacks a positive final advantage estimate per second [{}, {}] with cumulative model error {:?}",
                        selected.lots, value.lower, value.upper, model_error,
                    ));
                }
                possibly_positive[index] = true;
                Some(value)
            } else {
                None
            };
            let mut margin = improvement;
            let mut offset = Some(0);
            if !rescan {
                possibly_positive[index] = true;
                margin = None;
                offset = None;
            }
            while let Some(start) = offset {
                let (choices, next) = scan(waiting, None, start, work)?;
                if next.is_some_and(|next| next <= start) {
                    return Err("inventory surface scan did not advance".into());
                }
                offset = next;
                for choice in &choices {
                    choice.validate_in(&self.states)?;
                    if choice.lots != waiting.lots || choice.disposal != waiting.disposal {
                        return Err("reference rescan changes inventory or terminal disposal contract".into());
                    }
                    if improvement.is_none() {
                        possibly_positive[index] |= compare(choice, waiting,
                            Some(&|bound| bound.upper <= 0.0), work)?.upper > 0.0;
                        continue;
                    }
                    if choice.reference_action.as_ref().zip(selected.reference_action.as_ref())
                        .is_some_and(|(left, right)| left.side == right.side
                            && left.price_ticks == right.price_ticks && left.lots == right.lots) {
                        continue;
                    }
                    if let Some(previous) = margin.filter(|value| value.lower > 0.0) {
                        let sufficient = |bound: Interval| bound.lower >= previous.upper || bound.upper <= 0.0;
                        margin = Some(previous.min(compare(selected, choice, Some(&sufficient), work)?));
                    }
                }
            }
            let selected_lots = selected.lots;
            if let Some(quote) = &mut self.states[index].reference_action {
                quote.inventory_lots = selected_lots;
                quote.improvement_per_second = improvement.ok_or("selected reference lacks an improvement")?;
                quote.ranking_margin_per_second = margin.filter(|value| value.lower > 0.0);
            }
        }
        Ok((self, values, possibly_positive, provisional))
    }

    pub(crate) fn reference_quote_presence(&self) -> impl Iterator<Item = bool> + '_ {
        self.states.iter().map(|state| state.reference_action.is_some())
    }

    pub(crate) fn frozen_reference(&self, touch_ticks: Option<[i64; 2]>, work: &mut dyn SolverWork) -> Result<FrozenInventoryPolicy> {
        work.charge(self.states.len())?;
        reserve_solver_items::<FrozenInventoryRow>(work, self.states.len())?;
        let mut rows = Vec::with_capacity(self.states.len());
        for state in &self.states {
            work.charge(state.jumps.len())?;
            reserve_solver_items::<InventoryJump>(work, state.jumps.len())?;
            let action = state.reference_action.as_ref().map_or(FrozenInventoryAction::Wait, |quote| {
                FrozenInventoryAction::Post { side: quote.side, price_ticks: quote.price_ticks, lots: quote.lots }
            });
            let improvement_per_second = state.reference_action.as_ref()
                .map_or(0.0, |quote| quote.improvement_per_second.midpoint());
            rows.push(FrozenInventoryRow {
                lots: state.lots, action, improvement_per_second, rate: state.rate.vector()?.clone(), jumps: state.jumps.clone(),
            });
        }
        Ok(FrozenInventoryPolicy { rows, touch_ticks })
    }

    #[cfg(test)]
    fn reference_actions(&self) -> Vec<Option<ReferenceQuote>> {
        self.states.iter().map(|state| state.reference_action.clone()).collect()
    }

    /// Evaluate the selected policy against its retained original review law.
    /// Coverage is restricted to this market cut and full review steps. A
    /// whole-horizon certificate additionally needs future-state, endpoint,
    /// Funding and zero-time coverage from the original operator.
    pub(crate) fn renewal_residual(
        &self, values: &InventoryValues, source_ns: u64, operating_end_ns: u64,
        live_inventory_lots: i64, waiting_rows: &[Option<InventoryState>],
        verified_identity: Option<(String, String)>, work: &mut dyn SolverWork,
    ) -> Result<InventoryRenewalResidual> {
        let duration_ns = operating_end_ns.checked_sub(source_ns)
            .ok_or("Unknown: original review source follows the operating end")?;
        let remaining = Interval::point(duration_ns as f64 / 1e9);
        let cut = Some((source_ns, operating_end_ns));
        self.validate_residual_lattice(&self.states, values, work)?;
        let live = values.lots.binary_search(&live_inventory_lots).ok();
        let selected = live.and_then(|index| {
            let state = self.states.get(index)?;
            let waiting = waiting_rows.get(index)?.as_ref()?;
            Arc::ptr_eq(&state.original_review.as_ref()?.law, &waiting.original_review.as_ref()?.law)
                .then_some((state.reference_action.as_ref()?, waiting))
        });
        let evaluated = self.evaluate_renewal_residual(
            &self.states, values, remaining, cut, selected.map(|(quote, _)| quote.inventory_lots), work,
        )?;
        let (policy_sha256, provisional_inventory_values_sha256) = match verified_identity {
            Some(identity) => identity,
            None => {
                let policy_sha256 = self.original_review_policy_sha256(values.horizon, work)?;
                values.admit_fingerprint(work)?;
                (policy_sha256, crate::joint::controller::fingerprint(values)?)
            }
        };
        let live_post_advantage = selected.and_then(|(quote, waiting)| {
            let selected_value = evaluated.live_original_value.as_ref()?;
            let alternative = self.evaluate_renewal_residual(
                std::slice::from_ref(waiting), values, remaining, cut, Some(waiting.lots), work,
            ).ok()?;
            let waiting_value = alternative.live_original_value?;
            Some(InventoryOriginalPostAdvantage {
                inventory_lots: waiting.lots,
                side: quote.side,
                price_ticks: quote.price_ticks,
                quote_lots: quote.lots,
                original_review_advantage_per_second: review_value_per_second(
                    &selected_value.sub(&waiting_value).ok()?, alternative.expected_review_seconds,
                ).ok()?,
            })
        });
        Ok(InventoryRenewalResidual {
            policy_sha256, provisional_inventory_values_sha256, remaining_seconds: remaining,
            review_end_ns: evaluated.review_end_ns,
            terminal_deadline_probability: evaluated.terminal_deadline_probability,
            inventory_lots: (*values.lots.first().ok_or("empty residual inventory lattice")?,
                *values.lots.last().ok_or("empty residual inventory lattice")?),
            expected_review_seconds: evaluated.expected_review_seconds,
            residual: evaluated.residual,
            residual_per_second: evaluated.residual_per_second,
            live_post_advantage,
        })
    }

    fn validate_residual_lattice(
        &self, states: &[InventoryState], values: &InventoryValues, work: &mut dyn SolverWork,
    ) -> Result<()> {
        work.charge(states.len())?;
        if states.iter().map(|state| state.lots).eq(values.lots.iter().copied()) {
            Ok(())
        } else {
            Err("Unknown: original review residual lacks inventory coverage".into())
        }
    }

    fn evaluate_renewal_residual(
        &self, states: &[InventoryState], values: &InventoryValues, remaining: Interval, at_cut: Option<(u64, u64)>,
        live_inventory_lots: Option<i64>,
        work: &mut dyn SolverWork,
    ) -> Result<InventoryResidualEvaluation> {
        remaining.validate()?;
        work.charge(states.len())?;
        if remaining.lower <= 0.0 || remaining.upper > values.horizon {
            return Err("Unknown: original review residual lacks time coverage".into());
        }
        let mut query = InventoryQuery::new(values);
        let mut scratch = MixtureScratch::default();
        let mut residual = None;
        let mut residual_per_second = None;
        let mut live_original_value = None;
        let mut expected_review_seconds: Option<Interval> = None;
        let mut review_end_ns = None;
        let mut terminal_deadline_probability: Option<Interval> = None;
        let funding_search_cost = (usize::BITS - self.funding.len().leading_zeros()) as usize;
        work.charge(funding_search_cost)?;
        let after_last_atom = self.funding.partition_point(|cash| match at_cut {
            Some((source_ns, _)) => cash.settlement_ns > source_ns,
            None => cash.remaining_seconds < remaining.upper,
        });
        let future_funding = &self.funding[..after_last_atom];
        for state in states {
            work.reserve(0)?;
            let review = state.original_review.as_ref()
                .ok_or("Unknown: selected policy lacks its original review rewards")?;
            if review.reward_source_remaining.is_some_and(|covered| {
                covered.lower > remaining.lower || covered.upper < remaining.upper
            }) {
                return Err("Unknown: original review successor obligations do not cover the source-time region".into());
            }
            let law = &review.law;
            let terminal_deadline = law.review_end_ns == law.operating_end_ns;
            if let Some((source_ns, operating_end_ns)) = at_cut {
                if law.source_ns != source_ns || law.operating_end_ns != operating_end_ns
                    || law.deadline_seconds.lower != law.deadline_seconds.upper
                {
                    return Err("Unknown: original review rewards and unresolved path values belong to a different operating cut".into());
                }
            } else if !law.covers_source_remaining(remaining) {
                return Err("Unknown: original review clock does not cover the residual source-time region".into());
            }
            if review_end_ns.replace(law.review_end_ns).is_some_and(|prior| prior != law.review_end_ns) {
                return Err("Unknown: selected policy does not share one original review deadline".into());
            }
            if review.row_ends.len() != law.probabilities.len()
                || law.timing.len() != law.probabilities.len()
                || review.row_ends.last().copied() != Some(review.outcomes.len())
            {
                return Err("selected policy original review rows disagree".into());
            }
            work.charge(review.row_ends.len())?;
            let (_, maximum_outcomes) = review.row_ends.iter().try_fold((0usize, 0usize), |(start, maximum), &end| {
                let count = end.checked_sub(start).filter(|_| end <= review.outcomes.len())
                    .ok_or("selected policy original review rows are unordered")?;
                Ok::<_, String>((end, maximum.max(count)))
            })?;
            let capacity = maximum_outcomes.max(law.probabilities.len());
            reserve_solver_buffers(work, &[
                (capacity, std::mem::size_of::<(Interval, ValueVector)>()),
                (law.probabilities.len(), std::mem::size_of::<(Interval, ValueVector)>()),
                (capacity.saturating_mul(2),
                    std::mem::size_of::<(Interval, f64)>() + std::mem::size_of::<f64>()
                        + std::mem::size_of::<(Interval, Interval)>()),
            ])?;
            let columns = 3 + super::reward::RESOURCE_COUNT;
            let mut start = 0;
            let counts = review.row_ends.iter().map(|&end| {
                let count = end - start;
                start = end;
                count
            }).chain(std::iter::once(law.probabilities.len()));
            for count in counts {
                let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
                work.charge(count.checked_mul(2 * levels as usize + 10)
                    .and_then(|units| units.checked_mul(columns + 1))
                    .ok_or("original review residual work overflow")?)?;
            }
            let duration = scratch.interval(law.probabilities.iter().copied()
                .zip(law.timing.iter().map(|row| row.expected_seconds)))?;
            if duration.lower <= 0.0 {
                return Err("Unknown: original review residual needs separate zero-time fact accounting".into());
            }
            let current = query.evaluate_with_work((state.lots, state.lots), remaining, work)?;
            let mut public_values = Vec::with_capacity(law.probabilities.len());
            let mut conditional_values = Vec::with_capacity(maximum_outcomes);
            let mut start = 0;
            let mut terminal_probability = Interval::point(0.0);
            for ((&probability, &timing), &end) in law.probabilities.iter()
                .zip(&law.timing).zip(&review.row_ends)
            {
                let outcomes = &review.outcomes[start..end];
                start = end;
                if probability.upper == 0.0 { continue }
                if timing.at_deadline && terminal_deadline {
                    terminal_probability = probability;
                } else if timing.at_deadline && law.deadline_seconds.lower == law.deadline_seconds.upper
                    && remaining.lower == law.deadline_seconds.upper
                {
                    // The fixed horizon reaches T only at the lower
                    // endpoint of the source-time region.
                    terminal_probability = probability.hull(Interval::point(0.0));
                }
                let next = if at_cut.is_some() {
                    law.successor_remaining(timing)?
                } else {
                    law.regional_successor_remaining(timing, remaining)?
                };
                work.charge(funding_search_cost)?;
                let first_atom = future_funding.partition_point(|cash| cash.earliest_remaining_seconds < next.lower);
                let funding = &future_funding[first_atom..];
                conditional_values.clear();
                for outcome in outcomes.iter().filter(|outcome| outcome.probability.upper > 0.0) {
                    work.charge(1)?;
                    let value = if let Some(path) = &outcome.path_value {
                        // This branch already contains its complete remaining
                        // path value, including unresolved execution obligations.
                        path.evaluate(remaining)?
                    } else {
                        let inventory = (
                            state.lots.checked_add(outcome.signed_fill_lots.0)
                                .ok_or("original review inventory overflow")?,
                            state.lots.checked_add(outcome.signed_fill_lots.1)
                                .ok_or("original review inventory overflow")?,
                        );
                        let successor = if funding.is_empty() {
                            query.evaluate_with_work(inventory, next, work)?
                        } else {
                            let (low, high) = outcome.signed_fill_prefix_lots
                                .ok_or("Unknown: original review needs inventory-at-Funding evidence")?;
                            if low > outcome.signed_fill_lots.0.min(0) || high < outcome.signed_fill_lots.1.max(0) {
                                return Err("invalid original review fill prefix support".into());
                            }
                            let prefix_inventory = (
                                state.lots.checked_add(low).ok_or("Funding prefix inventory overflow")?,
                                state.lots.checked_add(high).ok_or("Funding prefix inventory overflow")?,
                            );
                            query.successor_through_funding(
                                inventory, prefix_inventory, next, funding, remaining, work,
                            )?
                        };
                        outcome.value_at_review()?.add(&successor)?
                    };
                    conditional_values.push((outcome.probability, value));
                }
                let value = ValueVector::conditional_mixture_with(
                    conditional_values.iter().map(|(probability, value)| (*probability, value)), &mut scratch,
                )?;
                public_values.push((probability, value));
            }
            let value = ValueVector::conditional_mixture_with(
                public_values.iter().map(|(probability, value)| (*probability, value)), &mut scratch,
            )?;
            // The provisional values are enclosures: the one-step image only
            // needs them widened by how far it leaves them. Subtracting the
            // two enclosures would count their common widths twice and feed
            // them back into the next solve's values.
            let delta = value.escape(&current)?;
            if delta.profit.width() > 1e3 {
                static LOGGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    let widest = public_values.iter().map(|(p, v)| (p.upper, v.profit.width(), v.profit))
                        .fold((0.0, 0.0, Interval::point(0.0)), |best, item| if item.1 > best.1 { item } else { best });
                    eprintln!("renewal residual at {}: current profit {:?} original profit {:?} duration {:?} widest row p<={:.3e} profit {:?}",
                        state.lots, current.profit, value.profit, duration, widest.0, widest.2);
                }
            }
            let rate = review_value_per_second(&delta, duration)?;
            if live_inventory_lots == Some(state.lots) {
                live_original_value = Some(value);
            }
            include_hull(&mut residual, &delta)?;
            include_hull(&mut residual_per_second, &rate)?;
            expected_review_seconds = Some(expected_review_seconds.map_or(duration, |prior| prior.hull(duration)));
            terminal_deadline_probability = Some(terminal_deadline_probability
                .map_or(terminal_probability, |prior| prior.hull(terminal_probability)));
        }
        Ok(InventoryResidualEvaluation {
            review_end_ns: review_end_ns.ok_or("empty original review deadline")?,
            terminal_deadline_probability: terminal_deadline_probability.ok_or("empty original review residual")?,
            expected_review_seconds: expected_review_seconds.ok_or("empty original review residual")?,
            residual: residual.ok_or("empty original review residual")?,
            residual_per_second: residual_per_second.ok_or("empty original review residual")?,
            live_original_value,
        })
    }

    pub(crate) fn original_review_policy_sha256(
        &self, horizon: f64, work: &mut dyn SolverWork,
    ) -> Result<String> {
        work.charge(self.funding.len())?;
        Self::original_review_rows_sha256(
            &self.states, &("original-review-policy-v8", &self.funding, horizon), work,
        )
    }

    fn original_review_rows_sha256(
        states: &[InventoryState], identity: &impl Serialize, work: &mut dyn SolverWork,
    ) -> Result<String> {
        work.charge(states.len())?;
        reserve_solver_items::<(i64, Option<(i8, i64, i64)>, &ValueVector, &Option<Arc<InventoryOriginalReview>>)>(work, states.len())?;
        work.reserve(1 << 16)?;
        for state in states {
            let review = state.original_review.as_ref()
                .ok_or("selected policy lost its original review identity")?;
            work.charge(review.law.probabilities.len().checked_mul(2)
                .and_then(|units| units.checked_add(review.outcomes.len()))
                .ok_or("original review identity work overflow")?)?;
        }
        let geometry = states.iter().map(|state| (
            state.lots,
            state.reference_action.as_ref().map(|quote| (quote.side, quote.price_ticks, quote.lots)),
            &state.disposal,
            &state.original_review,
        )).collect::<Vec<_>>();
        crate::joint::controller::fingerprint(&(identity, geometry))
    }

    /// Uniformized sparse steps act on the value vector; no transition matrix
    /// is formed. Inside the query windows bands are refined to the time
    /// tolerance. Elsewhere each Funding-free stretch publishes only its end
    /// and one enclosing band, and long stretches are crossed by monotone
    /// endpoint bounds once their drift is settled.
    fn solve(&self, horizon: f64, windows: &[Interval], work: &mut dyn SolverWork) -> Result<InventoryValues> {
        let started = std::time::Instant::now();
        let result = self.solve_inner(horizon, windows, work);
        {
            static LOGGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2
                && let Some(first) = self.states.first()
            {
                eprintln!("inventory edge state {}: disposal profit {:?} capital {:?} rate {:?} funding {:?}",
                    first.lots, first.disposal.profit, first.disposal.resources[CAPITAL_SECONDS],
                    first.rate.vector().map(|v| (v.profit, v.resources[CAPITAL_SECONDS])),
                    self.funding.iter().map(|cash| (cash.remaining_seconds, cash.cash_by_state.first().copied())).collect::<Vec<_>>());
            }
        }
        let entries = self.states.iter().map(|state| state.jumps.len()).sum::<usize>();
        let maximum_jumps = self.states.iter().map(|state| state.jumps.len()).max().unwrap_or(0);
        eprintln!(
            "inventory solve: states {} jump entries {} max jumps {} intensity {:.4} horizon {:.2}s windows {:?} nodes {} elapsed {} ms {}",
            self.states.len(), entries, maximum_jumps, self.uniformization_rate().unwrap_or(f64::NAN), horizon,
            windows.iter().map(|w| (w.lower, w.upper)).collect::<Vec<_>>(),
            result.as_ref().map_or(0, |values| values.nodes.len()), started.elapsed().as_millis(),
            result.as_ref().err().map_or("", String::as_str),
        );
        result
    }

    fn solve_inner(&self, horizon: f64, windows: &[Interval], work: &mut dyn SolverWork) -> Result<InventoryValues> {
        self.validate()?;
        if !horizon.is_finite() || horizon <= 0.0
            || self.funding.last().is_some_and(|cash| cash.remaining_seconds > horizon)
        { return Err("invalid inventory solver horizon".into()); }
        reserve_solver_items::<ValueVector>(work, self.states.len().saturating_mul(8))?;
        let intensity = self.uniformization_rate()?;
        let mut values = self.states.iter().map(|state| state.disposal.clone()).collect::<Vec<_>>();
        let mut result = InventoryValues { horizon, lots: self.states.iter().map(|state| state.lots).collect(),
            nodes: vec![0.0], points: vec![values.clone()], bands: Vec::new() };
        for window in windows { window.validate()?; }
        let mut boundaries: Vec<_> = windows.iter().flat_map(|window| [window.lower, window.upper])
            .filter(|&cut| 0.0 < cut && cut < horizon)
            .chain(self.funding.iter().map(|cash| cash.remaining_seconds))
            .chain(std::iter::once(horizon))
            .collect();
        boundaries.sort_unstable_by(f64::total_cmp);
        boundaries.dedup();
        let mut funding = self.funding.iter().peekable();
        let mut propagation: Option<(SparsePropagation, SparseScratch)> = None;
        let outside = |start: f64, end: f64| !windows.iter().any(|window| window.lower <= start && end <= window.upper);
        let settles = |time: f64| self.funding.iter().any(|cash| cash.remaining_seconds == time);
        let mut start = 0.0;
        let mut index = 0;
        while index < boundaries.len() {
            let end = boundaries[index];
            reserve_solver_items::<ValueVector>(work, self.states.len().saturating_mul(8))?;
            if intensity == 0.0 {
                charge(work, self.states.len())?;
                let duration = Interval::point(end).sub(Interval::point(start))?;
                let mut band = Vec::with_capacity(values.len());
                for (value, state) in values.iter_mut().zip(&self.states) {
                    let next = value.add(&state.rate.vector()?.scale(duration)?)?;
                    // With no jumps, every attainable path is affine here.
                    band.push(value.hull(&next)?);
                    *value = next;
                }
                result.nodes.push(end);
                result.points.push(values.clone());
                result.bands.push(band);
            } else {
                let (sparse, scratch) = match &mut propagation {
                    Some((sparse, scratch)) => (&*sparse, scratch),
                    None => {
                        let sparse = self.sparse_propagation(intensity, work)?;
                        let scratch = Self::sparse_scratch(&sparse, work)?;
                        let (sparse, scratch) = propagation.insert((sparse, scratch));
                        (&*sparse, scratch)
                    }
                };
                // Consecutive Funding periods outside every query window.
                let mut periods = 0;
                let mut cut = start;
                while start > 0.0 && settles(start) && index + periods < boundaries.len()
                    && settles(boundaries[index + periods]) && outside(cut, boundaries[index + periods])
                {
                    cut = boundaries[index + periods];
                    periods += 1;
                }
                if periods >= 3 {
                    let times = std::iter::once(start).chain(boundaries[index..index + periods].iter().copied()).collect::<Vec<_>>();
                    let cashes = times[1..].iter().map(|&time| funding.next_if(|cash| cash.remaining_seconds == time)
                        .ok_or_else(|| "inventory Funding period lost its settlement".to_string())).collect::<Result<Vec<_>>>()?;
                    values = self.periodic_run(&times, &cashes, values, sparse, scratch, work, &mut result)?;
                    start = times[periods];
                    index += periods;
                    continue;
                }
                let (step, steps) = Self::uniform_steps(Interval::point(end).sub(Interval::point(start))?, intensity)?;
                values = if outside(start, end) {
                    self.extrapolated_segment(end, values, step, steps, sparse, scratch, work, &mut result)?
                } else {
                    self.publish_segment(start, end, &values, None, steps, 0, sparse, scratch, work, &mut result)?
                };
            }
            if let Some(funding) = funding.next_if(|cash| cash.remaining_seconds == end) {
                // At the boundary itself the cash has settled. For every
                // earlier cut (larger remaining time) it belongs to the future.
                for (value, cash) in values.iter_mut().zip(&funding.cash_by_state) {
                    value.profit = value.profit.add(*cash)?;
                }
            }
            start = end;
            index += 1;
        }
        if result.points.is_empty() {
            return Err("inventory solve has no terminal source row".into());
        }
        self.clamp_request_envelope(&mut result, work)?;
        Ok(result)
    }

    /// The RequestBudget admits at most `maximum_command_attempts` commands
    /// over the whole request horizon, which contains every remaining time on
    /// this lattice: the realized command count of any continuation lies in
    /// [0, maximum]. Interval propagation can widen the enclosure past that
    /// physical bound, so intersect it; only an enclosure entirely outside
    /// the bound contradicts the budget.
    fn clamp_request_envelope(&self, values: &mut InventoryValues, work: &mut dyn SolverWork) -> Result<()> {
        let rounded_limit = self.maximum_command_attempts as f64;
        // Casting back saturates at u128::MAX for the rounded value 2^128.
        let maximum_requests = if rounded_limit >= 2.0_f64.powi(128)
            || rounded_limit as u128 > self.maximum_command_attempts {
            rounded_limit.next_down()
        } else {
            rounded_limit
        };
        for row in values.points.iter_mut().chain(&mut values.bands) {
            work.charge(row.len())?;
            for value in row {
                value.resources[REQUESTS] = value.resources[REQUESTS].clamp(0.0, maximum_requests)
                    .map_err(|_| "Unknown: inventory continuation exceeds the RequestBudget command-attempt envelope")?;
            }
        }
        Ok(())
    }

    /// Publish [start, end], splitting at midpoints until each band meets the
    /// time tolerance. A known end value is reused: a split recomputes only
    /// the left half, and the right half keeps the parent's end enclosure.
    #[allow(clippy::too_many_arguments)]
    fn publish_segment(&self, start: f64, end: f64, values: &[ValueVector], known_end: Option<Vec<ValueVector>>,
        steps: usize, depth: usize, sparse: &SparsePropagation, scratch: &mut SparseScratch, work: &mut dyn SolverWork,
        output: &mut InventoryValues) -> Result<Vec<ValueVector>>
    {
        reserve_solver_items::<ValueVector>(work, values.len().saturating_mul(8))?;
        let duration = Interval::point(end).sub(Interval::point(start))?;
        let next = match known_end {
            Some(next) => next,
            None => self.propagate(start, end, values, steps, depth, sparse, scratch, work)?,
        };
        let bands = self.segment_band(sparse, values, &next, duration, work)?;
        // A band is accepted when its excess over the endpoint hull is within
        // the economic tolerance or within the wider endpoint's own enclosure
        // width, whichever is larger: the endpoint values already carry that
        // model uncertainty, so a finer time grid cannot make the published
        // enclosure materially tighter. Bands stay rigorous enclosures.
        let within = |band: &ValueVector, left: &ValueVector, right: &ValueVector| -> Result<bool> {
            let endpoints = left.hull(right)?;
            let fits = |range: Interval, exact: Interval, tolerance: Interval, a: Interval, b: Interval| {
                let allowed = tolerance.upper.max(a.width().max(b.width()));
                exact.lower - range.lower <= allowed && range.upper - exact.upper <= allowed
            };
            let tolerance = &self.time_value_tolerance;
            Ok(fits(band.profit, endpoints.profit, tolerance.profit, left.profit, right.profit)
                && fits(band.maker_notional, endpoints.maker_notional, tolerance.maker_notional,
                    left.maker_notional, right.maker_notional)
                && fits(band.running_risk, endpoints.running_risk, tolerance.running_risk,
                    left.running_risk, right.running_risk)
                && (0..band.resources.len()).all(|index| fits(band.resources[index], endpoints.resources[index],
                    tolerance.resources[index], left.resources[index], right.resources[index])))
        };
        let accepted = bands.iter().zip(values.iter().zip(&next)).try_fold(true, |ok, (band, (left, right))| {
            Ok::<_, String>(ok && within(band, left, right)?)
        })?;
        if accepted {
            output.nodes.push(end);
            output.points.push(next.clone());
            output.bands.push(bands);
            return Ok(next);
        }
        let midpoint = start + (end - start) * 0.5;
        if midpoint <= start || midpoint >= end { return Err("inventory time envelope precision exhausted".into()); }
        let child = (steps / 2).max(1);
        let depth = depth + 1;
        let middle = self.propagate(start, midpoint, values, child, depth, sparse, scratch, work)?;
        let middle = self.publish_segment(start, midpoint, values, Some(middle), child, depth, sparse, scratch, work, output)?;
        self.publish_segment(midpoint, end, &middle, Some(next), child, depth, sparse, scratch, work, output)
    }

    fn uniformization_rate(&self) -> Result<f64> {
        self.states.iter().try_fold(0.0_f64, |upper, state| Ok(upper.max(state.exit_rate()?.upper)))
    }
}

impl InventoryValues {
    /// Bounds the score change from replacing a published inventory proxy over
    /// the common horizon. Both grids include Funding point values separately
    /// from their open time bands.
    pub fn replacement_score_range(
        &self, replacement: &Self, constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let horizon = self.horizon.min(replacement.horizon);
        work.charge(self.lots.len())?;
        if self.lots != replacement.lots || horizon <= 0.0 {
            return Err("inventory replacement lacks a common lattice and horizon".into());
        }
        // A stopped branch with no inventory continuation has zero change.
        let mut change = Interval::point(0.0);
        let mut include = |before: &[ValueVector], after: &[ValueVector]| -> Result<()> {
            work.charge(self.lots.len())?;
            if before.len() != self.lots.len() || after.len() != self.lots.len() {
                return Err("inventory replacement slice has the wrong width".into());
            }
            for (prior, next) in before.iter().zip(after) {
                change = change.hull(constraints.score(&next.sub(prior)?)?);
            }
            Ok(())
        };
        let (mut original_index, mut updated_index) = (0, 0);
        let mut time = 0.0;
        loop {
            let point = |values: &Self, index: usize| {
                if values.nodes[index] == time { index } else { index - 1 }
            };
            let original_point = point(self, original_index);
            let updated_point = point(replacement, updated_index);
            let original_slice = if self.nodes[original_index] == time {
                &self.points[original_point]
            } else {
                &self.bands[original_point]
            };
            let updated_slice = if replacement.nodes[updated_index] == time {
                &replacement.points[updated_point]
            } else {
                &replacement.bands[updated_point]
            };
            include(original_slice, updated_slice)?;
            if time == horizon {
                break;
            }
            let original_band = if self.nodes[original_index] == time { original_index } else { original_point };
            let updated_band = if replacement.nodes[updated_index] == time { updated_index } else { updated_point };
            include(&self.bands[original_band], &replacement.bands[updated_band])?;
            let original_end = self.nodes[original_band + 1];
            let updated_end = replacement.nodes[updated_band + 1];
            time = original_end.min(updated_end).min(horizon);
            original_index = original_band + 1;
            updated_index = updated_band + 1;
        }
        Ok(change)
    }

    /// Admit traversal and the streaming hash buffer before serializing values.
    pub(crate) fn admit_fingerprint(&self, work: &mut dyn SolverWork) -> Result<()> {
        let cells = self.points.iter().chain(&self.bands).try_fold(0usize, |count, row| {
            count.checked_add(row.len()).ok_or("inventory value identity work overflow")
        })?;
        work.charge(cells.checked_add(self.nodes.len())
            .and_then(|units| units.checked_add(self.lots.len()))
            .ok_or("inventory value identity work overflow")?)?;
        work.reserve(1 << 16)
    }

    pub(super) fn require_reference_envelope(&self, reference: &ValueVector) -> Result<()> {
        let contains = |outer: Interval, inner: Interval| {
            outer.lower <= inner.lower && outer.upper >= inner.upper
        };
        for value in self.points.iter().chain(&self.bands).flatten() {
            if reference.resources.len() != value.resources.len() {
                return Err("Unknown: inventory value outside resting-order residual evidence: resource count".into());
            }
            let components = [
                ("profit", reference.profit, value.profit),
                ("maker_notional", reference.maker_notional, value.maker_notional),
                ("running_risk", reference.running_risk, value.running_risk),
                ("requests", reference.resources[0], value.resources[0]),
                ("capital_seconds", reference.resources[1], value.resources[1]),
            ];
            if let Some((name, outer, inner)) = components.into_iter().find(|&(_, outer, inner)| !contains(outer, inner)) {
                return Err(format!(
                    "Unknown: inventory value outside resting-order residual evidence: {name} [{:e}, {:e}] not in [{:e}, {:e}]",
                    inner.lower, inner.upper, outer.lower, outer.upper,
                ));
            }
        }
        Ok(())
    }

    pub fn lots(&self) -> &[i64] {
        &self.lots
    }

    pub(super) fn validate(&self, boundary: &InventoryBoundary, horizon: f64) -> Result<()> {
        if self.horizon != horizon || self.nodes.first() != Some(&0.0) || self.nodes.last() != Some(&horizon)
            || self.nodes.iter().any(|time| !time.is_finite())
            || self.nodes.windows(2).any(|pair| pair[0] >= pair[1])
            || self.points.len() != self.nodes.len() || self.bands.len() + 1 != self.nodes.len()
            || self.lots.is_empty()
            || self.lots.windows(2).any(|pair| pair[0] >= pair[1])
            || boundary.funding.iter().any(|cash| self.nodes.binary_search_by(|time| time.total_cmp(&cash.remaining_seconds)).is_err())
        { return Err("invalid published inventory values".into()); }
        for band in self.points.iter().chain(&self.bands) {
            if band.len() != self.lots.len() { return Err("invalid inventory band width".into()); }
            for value in band { value.validate()?; }
        }
        let error = boundary.model_error.hull(&ValueVector::zero())?;
        for (&lots, point) in self.lots.iter().zip(&self.points[0]) {
            let index = boundary.terminal.binary_search_by_key(&lots, |state| state.lots)
                .map_err(|_| "published inventory exceeds authorized terminal disposal domain")?;
            if *point != with_model_error(&boundary.terminal[index].disposal, &error)? {
                return Err("published inventory changes authorized terminal disposal".into());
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

    /// Inventory-only jump of one reference value at one clock. A transition
    /// that keeps the same inventory reuses the very same enclosed operand.
    pub fn same_time_difference(&self, origin: i64, target: i64, remaining_seconds: f64) -> Result<ValueVector> {
        let (origin, _) = self.covered_indices((origin, origin))?;
        let (target, _) = self.covered_indices((target, target))?;
        let (points, bands) = self.time_slices(Interval::point(remaining_seconds))?;
        if origin == target {
            return Ok(ValueVector::zero());
        }
        let mut delta = None;
        for slice in self.points[points].iter().chain(&self.bands[bands]) {
            include_hull(&mut delta, &slice[target].sub(&slice[origin])?)?;
        }
        delta.ok_or_else(|| "Unknown: same-time inventory jump lacks value coverage".into())
    }

    pub(super) fn time_slices(&self, remaining: Interval) -> Result<(std::ops::Range<usize>, std::ops::Range<usize>)> {
        remaining.validate()?;
        if remaining.lower < 0.0 || remaining.upper > self.horizon {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        let first = self.nodes.partition_point(|&time| time < remaining.lower);
        let last = self.nodes.partition_point(|&time| time <= remaining.upper);
        let first_band = self.nodes.partition_point(|&time| time <= remaining.lower).saturating_sub(1);
        let last_band = self.nodes.partition_point(|&time| time < remaining.upper).min(self.bands.len());
        Ok((first..last, first_band..last_band))
    }

    pub(super) fn score_at_slices(&self, index: usize, points: Range<usize>, bands: Range<usize>,
        constraints: &OperatingConstraints) -> Result<Interval> {
        let mut score: Option<Interval> = None;
        for slice in self.points[points].iter().chain(&self.bands[bands]) {
            let value = constraints.score(&slice[index])?;
            score = Some(score.map_or(value, |previous| previous.hull(value)));
        }
        score.ok_or_else(|| "Unknown: inventory query has no time coverage".into())
    }

    /// Form differences within each shared time slice before taking its hull.
    /// Adjacent and longer jumps use the published values directly.
    pub(super) fn paired_score_difference(
        &self, origin: usize, target: usize, points: Range<usize>, bands: Range<usize>,
        constraints: &OperatingConstraints,
    ) -> Result<Interval> {
        if origin == target && (!points.is_empty() || !bands.is_empty()) {
            return Ok(Interval::point(0.0));
        }
        let mut delta: Option<Interval> = None;
        for slice in self.points[points].iter().chain(&self.bands[bands]) {
            let scored = constraints.score(&slice[target].sub(&slice[origin])?)?;
            delta = Some(delta.map_or(scored, |previous| previous.hull(scored)));
        }
        delta.ok_or_else(|| "Unknown: inventory query has no time coverage".into())
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_probability_matches_indicator_mixture() -> Result<()> {
        let outcomes = [((1, 1), (0.125, 0.5)), ((1, 2), (0.125, 0.5)), ((0, 0), (0.25, 0.5))]
            .into_iter().map(|(signed_fill_lots, (lower, upper))| {
                Ok(InventoryReviewOutcome {
                    signed_fill_lots,
                    signed_fill_prefix_lots: None,
                    probability: Interval::new(lower, upper)?,
                    reward: ValueVector::zero(),
                    order_residual: None,
                    path_score: None, path_value: None,
                })
            }).collect::<Result<Vec<_>>>()?;
        for change in -1..=3 {
            let expected = MixtureScratch::default().interval(outcomes.iter().map(|outcome| {
                let (low, high) = outcome.signed_fill_lots;
                let indicator = Interval {
                    lower: u8::from(low == change && high == change).into(),
                    upper: u8::from((low..=high).contains(&change)).into(),
                };
                (outcome.probability, indicator)
            }))?;
            let actual = jump_probability(&outcomes, change)?;
            assert!((actual.lower - expected.lower).abs() <= 1e-14);
            assert!((actual.upper - expected.upper).abs() <= 1e-14);
        }
        let one = jump_probability(&outcomes, 1)?;
        assert!(one.contains(0.125) && one.contains(0.75));
        Ok(())
    }

    fn profit(value: f64) -> ValueVector {
        ValueVector { profit: Interval::point(value), ..ValueVector::zero() }
    }

    fn policy() -> InventoryPolicy {
        let tolerance = Interval::new(0.0, 0.01).unwrap();
        InventoryPolicy {
            states: vec![
                InventoryState {
                    lots: 0,
                    jumps: vec![InventoryJump { target_lots: 1, rate_per_second: Interval::point(10.0) }],
                    rate: InventoryRate::Vector(profit(2.0)),
                    disposal: profit(0.0),
                    reference_action: None, original_review: None,
                },
                InventoryState { lots: 1, jumps: Vec::new(), rate: InventoryRate::Vector(profit(5.0)), disposal: profit(0.0), reference_action: None, original_review: None },
            ],
            poisson_tail_tolerance: 1e-12,
            maximum_solver_work: 100_000,
            maximum_command_attempts: 0,
            time_value_tolerance: ValueVector {
                maker_notional: tolerance, profit: tolerance, running_risk: tolerance,
                resources: [tolerance; 2],
            },
            funding: Vec::new(),
        }
    }

    #[test]
    fn sparse_action_encloses_signed_affine_action() -> Result<()> {
        let mut policy = policy();
        policy.states[0].rate = InventoryRate::Vector(profit(-2.0));
        let mut values = [profit(-4.0), profit(3.0)];
        let mut work = policy.maximum_solver_work;
        let intensity = policy.uniformization_rate()?;
        let duration = 0.08_f64;
        let time = Interval::new(duration.next_down(), duration.next_up())?;
        let weights = PoissonWeights::new(time, intensity, policy.poisson_tail_tolerance, &mut work)?;
        let sparse = policy.sparse_propagation(intensity, &mut work)?;
        let mut scratch = InventoryPolicy::sparse_scratch(&sparse, &mut work)?;
        let flow = InventoryPolicy::step_flow(&sparse, &mut scratch, &weights, &mut work)?;
        InventoryPolicy::sparse_action(&sparse, &mut scratch, time, &weights, &flow, &mut values, &mut work)?;
        let stay = (-10.0 * duration).exp();
        let expected = [
            3.0 - 7.0 * stay + 5.0 * duration - 0.7 * (1.0 - stay),
            3.0 + 5.0 * duration,
        ];
        for (value, expected) in values.iter().zip(expected) {
            assert!(value.profit.contains(expected) && value.profit.width() < 1e-9);
        }
        Ok(())
    }

    #[test]
    fn wide_banded_grid_solves_across_funding_below_dense_work_budget() -> Result<()> {
        let mut policy = policy();
        policy.states[0].rate = InventoryRate::Vector(profit(-2.0));
        for lots in 2..128 {
            let jumps = if lots < 127 {
                vec![InventoryJump { target_lots: lots + 1, rate_per_second: Interval::point(10.0) }]
            } else {
                vec![]
            };
            policy.states.push(InventoryState {
                lots, jumps, rate: InventoryRate::Vector(profit(5.0)), disposal: profit(0.0), reference_action: None, original_review: None,
            });
        }
        let funding_time = 0.3_f64;
        let horizon = 0.55_f64;
        let mut cash_by_state = vec![Interval::point(2.0); policy.states.len()];
        cash_by_state[0] = Interval::point(-7.0);
        policy.funding.push(InventoryFunding {
            earliest_ns: 250_000_000, earliest_remaining_seconds: funding_time,
            settlement_ns: 250_000_000, remaining_seconds: funding_time, cash_by_state,
        });
        let mut work = 1_000_000usize;
        assert!(work < policy.states.len().pow(3));
        let values = policy.solve(horizon, &[Interval::new(0.0, horizon)?], &mut work)?;
        let mut query = InventoryQuery::new(&values);
        let expected = |t: f64| {
            let flow = 5.0 * t - 0.7 * (1.0 - (-10.0 * t).exp());
            let cash = if t > funding_time { 2.0 - 9.0 * (-10.0 * (t - funding_time)).exp() } else { 0.0 };
            flow + cash
        };
        for t in [0.12, funding_time, 0.31, 0.42, horizon] {
            let value = query.evaluate((0, 0), Interval::point(t))?.profit;
            assert!(value.contains(expected(t)), "{t}: {value:?}");
        }
        let endpoint = query.evaluate((0, 0), Interval::point(horizon))?.profit;
        assert!(endpoint.width() < 1e-7);
        let error = policy.solve(horizon, &[Interval::point(horizon)], &mut 32usize).unwrap_err();
        assert!(error.contains("solver budget exhausted"));
        Ok(())
    }

    #[test]
    fn reference_advantage_cancels_shared_point_jump_rates() -> Result<()> {
        let incumbent = policy().states.remove(0);
        let mut candidate = incumbent.clone();
        candidate.rate = InventoryRate::Vector(profit(3.0));
        let constraints = OperatingConstraints { running_risk: 0.0, resources: vec![0.0; 2] };
        let wide = Interval::new(-100.0, 100.0)?;
        let advantage = candidate.advantage_rate(&incumbent, wide, &constraints, |_| {
            Err("equal point jump rate should not need a successor lookup".into())
        })?;
        assert!(advantage.lower > 0.0 && advantage.contains(1.0));

        candidate.jumps[0].rate_per_second = Interval::new(9.0, 11.0)?;
        let advantage = candidate.advantage_rate(&incumbent, Interval::point(0.0), &constraints, |_| {
            Ok(Interval::point(10.0))
        })?;
        assert!(advantage.contains(-9.0) && advantage.contains(11.0));
        Ok(())
    }

    #[test]
    fn paired_reference_ranking_cancels_shared_continuation() -> Result<()> {
        let mut waiting = policy();
        waiting.states[0].jumps.clear();
        waiting.states[0].rate = InventoryRate::Vector(profit(0.0));
        waiting.states[1].rate = InventoryRate::Vector(profit(0.0));
        waiting.states[1].disposal.profit = Interval::new(-10.0, 10.0)?;
        let make_quote = |price, flow| {
            let mut quote = waiting.states[0].clone();
            quote.rate = InventoryRate::Vector(profit(flow));
            quote.jumps.push(InventoryJump { target_lots: 1, rate_per_second: Interval::point(1.0) });
            quote.reference_action = Some(ReferenceQuote {
                inventory_lots: 0,
                side: 1,
                price_ticks: price,
                lots: 1,
                improvement_per_second: Interval::point(0.0),
                ranking_margin_per_second: None,
            });
            quote
        };
        let alternatives = vec![vec![make_quote(1, 20.0), make_quote(2, 21.0)], vec![]];
        let constraints = OperatingConstraints { running_risk: 0.0, resources: vec![0.0; 2] };
        let mut work = waiting.maximum_solver_work;
        let (solved, _) = waiting.solve_reference(1.0, Interval::new(0.125, 0.25)?,
            alternatives, &constraints, &mut work)?;
        let actions = solved.reference_actions();
        let chosen = actions[0].as_ref().ok_or("missing preferred reference quote")?;
        assert_eq!(chosen.price_ticks, 2);
        assert!(chosen.improvement_per_second.width() > 10.0);
        let margin = chosen.ranking_margin_per_second.ok_or("missing paired ranking margin")?;
        assert!(margin.contains(1.0) && margin.lower > 0.99);
        Ok(())
    }

    #[test]
    fn reference_quote_requires_positive_advantage_throughout_time_domain() -> Result<()> {
        let waiting_policy = || {
            let mut waiting = policy();
            waiting.states[0].jumps.clear();
            waiting.states[0].rate = InventoryRate::Vector(profit(0.0));
            waiting.states[1].rate = InventoryRate::Vector(profit(-1.0));
            waiting
        };
        let waiting = waiting_policy();
        let mut quote = waiting.states[0].clone();
        quote.rate = InventoryRate::Vector(profit(0.5));
        quote.jumps.push(InventoryJump { target_lots: 1, rate_per_second: Interval::point(1.0) });
        quote.reference_action = Some(ReferenceQuote {
            inventory_lots: 0,
            side: 1,
            price_ticks: 1,
            lots: 1,
            improvement_per_second: Interval::point(0.0),
            ranking_margin_per_second: None,
        });
        let constraints = OperatingConstraints { running_risk: 0.0, resources: vec![0.0; 2] };
        let mut work = waiting.maximum_solver_work;
        let (valid, _) = waiting.solve_reference(
            1.0, Interval::new(0.125, 0.25)?, vec![vec![quote.clone()], vec![]], &constraints, &mut work,
        )?;
        assert!(valid.reference_actions()[0].as_ref().is_some_and(|action| {
            action.improvement_per_second.lower > 0.0 && action.improvement_per_second.contains(0.25)
        }));
        let waiting = waiting_policy();
        let mut work = waiting.maximum_solver_work;
        let (invalid, _) = waiting.solve_reference(
            1.0, Interval::new(0.125, 0.75)?, vec![vec![quote], vec![]], &constraints, &mut work,
        )?;
        assert!(invalid.reference_actions()[0].is_none());
        Ok(())
    }

    #[test]
    fn affine_uniformization_matches_absorbing_chain() -> Result<()> {
        let policy = policy();
        let mut work = policy.maximum_solver_work;
        let sparse = policy.sparse_propagation(policy.uniformization_rate()?, &mut work)?;
        let mut scratch = InventoryPolicy::sparse_scratch(&sparse, &mut work)?;
        let terminal = [profit(3.0), profit(7.0)];
        for (t, steps) in [(0.05, 1), (0.1, 2)] {
            let value = policy.propagate(0.0, t, &terminal, steps, 0, &sparse, &mut scratch, &mut work)?;
            let survival = (-10.0 * t).exp();
            let expected = 3.0 * survival + 7.0 * (1.0 - survival) + 5.0 * t - 0.3 * (1.0 - survival);
            assert!(value[0].profit.contains(expected), "{:?} omits {expected}", value[0].profit);
            assert!(value[1].profit.contains(7.0 + 5.0 * t));
            assert!(value[0].profit.upper - value[0].profit.lower < 1e-8);
        }
        Ok(())
    }

    #[test]
    fn day_long_path_publishes_by_error_instead_of_step_count() -> Result<()> {
        let mut policy = policy();
        policy.states[0].rate = InventoryRate::Vector(profit(5.0));
        // Sparse uniformization costs one generator pass per unit of Poisson
        // mean; a day at 0.01 jumps per second keeps that mean at 864.
        policy.states[0].jumps[0].rate_per_second = Interval::point(0.01);
        policy.funding.push(InventoryFunding {
            earliest_ns: 1,
            earliest_remaining_seconds: 36_000.0,
            settlement_ns: 1,
            remaining_seconds: 36_000.0,
            cash_by_state: vec![Interval::point(3.0); 2],
        });
        let mut work = policy.maximum_solver_work;
        let values = policy.solve(86_400.0, &[Interval::new(0.0, 86_400.0)?], &mut work)?;
        assert!(values.nodes.len() <= 16, "{:?}", values.nodes);
        assert!(values.nodes.contains(&36_000.0));
        assert_eq!(values.nodes.last(), Some(&86_400.0));
        let mut query = InventoryQuery::new(&values);
        for (t, cash) in [(18_000.0, 0.0), (36_000.0, 0.0), (48_000.0, 3.0), (86_400.0, 3.0)] {
            let value = query.evaluate((0, 1), Interval::point(t))?.profit;
            assert!(value.contains(5.0 * t + cash), "{value:?} at {t}");
        }
        Ok(())
    }

    #[test]
    fn tiled_queries_match_scan_across_unaligned_ranges() -> Result<()> {
        let rows = |count| (0..count).map(|time| {
            (0..9).map(|lot| profit(f64::from((time * 11 - lot * 7) % 13))).collect()
        }).collect();
        let values = InventoryValues {
            horizon: 8.0,
            lots: (-4..=4).collect(),
            nodes: (0..=8).map(f64::from).collect(),
            points: rows(9),
            bands: rows(8),
        };
        let mut query = InventoryQuery::new(&values);
        for first in 0..=8 {
            for last in first..=8 {
                for start in [0.0, 0.5, 2.0, 3.5, 8.0] {
                    for end in [0.0, 1.0, 4.5, 7.0, 8.0] {
                        if end < start { continue; }
                        let time = Interval::new(start, end)?;
                        let (points, bands) = values.time_slices(time)?;
                        let lots = first..last + 1;
                        let point = rectangle_hull(&values.points, points, lots.clone())?;
                        let band = rectangle_hull(&values.bands, bands, lots)?;
                        let expected = match (point, band) {
                            (Some(point), Some(band)) => point.hull(&band)?,
                            (Some(value), None) | (None, Some(value)) => value,
                            (None, None) => return Err("test query lacks time coverage".into()),
                        };
                        assert_eq!(query.evaluate((first as i64 - 4, last as i64 - 4), time)?, expected);
                    }
                }
            }
        }
        assert!(!query.tiles.is_empty());
        assert!(query.tiles.len() <= query.tile_limit);
        Ok(())
    }
}

/// Componentwise hulls of value vectors over index ranges (sparse table).
struct RangeHull {
    levels: Vec<Vec<ValueVector>>,
}

impl RangeHull {
    fn new(values: &[ValueVector]) -> Result<Self> {
        let mut levels = vec![values.to_vec()];
        let mut width = 1usize;
        while width * 2 <= values.len() {
            let previous = levels.last().ok_or("range hull lost its base level")?;
            let next = (0..=values.len() - width * 2)
                .map(|start| previous[start].hull(&previous[start + width]))
                .collect::<Result<Vec<_>>>()?;
            levels.push(next);
            width *= 2;
        }
        Ok(Self { levels })
    }

    /// The hull over indices low..=high.
    fn hull(&self, low: usize, high: usize) -> Result<ValueVector> {
        let length = high.checked_sub(low).ok_or("empty range hull")? + 1;
        let level = (usize::BITS - 1 - length.leading_zeros()) as usize;
        let width = 1usize << level;
        let row = self.levels.get(level).ok_or("range hull level missing")?;
        row.get(low).ok_or("range hull index")?.hull(row.get(high + 1 - width).ok_or("range hull index")?)
    }
}

/// A paired score difference per second over one review law: the renewal
/// ratio of the per-row differences to the expected review length, bounded
/// jointly and intersected with the separate bound.
fn joint_paired_rate(
    law: &InventoryReviewLaw, left: &[Interval], right: &[Interval], separate: Interval, scratch: &mut MixtureScratch,
) -> Result<Interval> {
    if left.len() != law.probabilities.len() || right.len() != law.probabilities.len() {
        return Err("inventory paired review dimension mismatch".into());
    }
    let rows = law.probabilities.iter().zip(left.iter().zip(right)).zip(&law.timing)
        .map(|((&p, (&a, &b)), timing)| Ok((p, a.sub(b)?, timing.expected_seconds)))
        .collect::<Result<Vec<_>>>()?;
    Ok(match scratch.ratio(&rows) {
        Ok(joint) => joint.clamp(separate.lower, separate.upper).unwrap_or(joint),
        Err(_) => separate,
    })
}

/// A value enclosure widened by model error. Notional, running risk and
/// resources are nonnegative by definition, so the symmetric error cannot
/// take their enclosures below zero.
fn with_model_error(value: &ValueVector, error: &ValueVector) -> Result<ValueVector> {
    let mut value = value.add(error)?;
    let floor = Interval::point(0.0);
    value.maker_notional = value.maker_notional.max(floor);
    value.running_risk = value.running_risk.max(floor);
    for resource in &mut value.resources {
        *resource = resource.max(floor);
    }
    Ok(value)
}

/// Point estimate of an enclosure: the center of a numerical or sampling
/// interval. Its width is reported separately, not used as a value.
fn point_of(value: Interval) -> f64 {
    value.midpoint()
}

thread_local! {
    /// Set while the SMDP scan streams candidates: a candidate then keeps
    /// only its review law, outcomes and fill tails for its point law. The
    /// interval flow and jump-rate mixtures are built only when a selected
    /// action is materialized.
    static POINT_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl InventoryState {
    /// The point review law of this action (#407 D): the expected review
    /// reward, the expected review duration and the successor law, from the
    /// same public rows, fill tails and fill rewards the interval valuation
    /// used. `index` maps a lot coordinate to its lattice state.
    pub(crate) fn point_review_law(
        &self, constraints: &OperatingConstraints, index: &dyn Fn(i64) -> Option<usize>,
    ) -> Result<super::smdp::ReviewLaw> {
        let origin = index(self.lots).ok_or("SMDP state outside the lattice")?;
        let mut successors: BTreeMap<usize, f64> = BTreeMap::new();
        let mut add = |lots: i64, probability: f64| -> Result<()> {
            let target = index(lots).ok_or("Unknown: SMDP successor outside the inventory lattice")?;
            *successors.entry(target).or_insert(0.0) += probability;
            Ok(())
        };
        let Some(review) = self.rate.review() else {
            // A flow-only state (no retained review law): one unit of time
            // under the uniformized jump rates.
            let flow = point_of(self.rate.score(constraints)?);
            let rates: Vec<(i64, f64)> = self.jumps.iter()
                .map(|jump| (jump.target_lots, point_of(jump.rate_per_second).max(0.0))).collect();
            let total: f64 = rates.iter().map(|(_, rate)| rate).sum();
            let seconds = if total > 0.0 { 1.0 / total } else { 1.0 };
            for (lots, rate) in rates {
                if rate > 0.0 { add(lots, rate * seconds)?; }
            }
            if total == 0.0 { add(self.lots, 1.0)?; }
            return Ok(super::smdp::ReviewLaw { reward: flow * seconds, seconds, successors: successors.into_iter().collect() });
        };
        let law = &review.law;
        let row_mass: Vec<f64> = law.probabilities.iter().map(|&p| point_of(p).max(0.0)).collect();
        let total_mass: f64 = row_mass.iter().sum();
        if !(total_mass > 0.0) {
            return Err("Unknown: SMDP review law has no probability mass".into());
        }
        let (mut seconds, mut reward) = (0.0, 0.0);
        let mut start = 0;
        for (row, &end) in review.row_ends.iter().enumerate() {
            let outcomes = &review.outcomes[start..end];
            start = end;
            let row_probability = row_mass[row] / total_mass;
            if row_probability == 0.0 { continue; }
            seconds += row_probability * point_of(law.timing[row].expected_seconds);
            if let Some(tails) = review.fill_tails.get(row).and_then(Option::as_ref) {
                let [outcome] = outcomes else {
                    return Err("FIFO continuation row lacks its single outcome".into());
                };
                let side = i64::from(tails.side);
                let maximum = i64::try_from(tails.maximum_lots).map_err(|_| "FIFO quantity overflow")?;
                let mut masses = Vec::with_capacity(tails.maximum_lots + 1);
                for quantity in 0..=maximum {
                    masses.push(point_of(tails.jump_probability(side * quantity)?).max(0.0));
                }
                let mass: f64 = masses.iter().sum();
                if !(mass > 0.0) { return Err("Unknown: SMDP fill law has no probability mass".into()); }
                let score = outcome.fill_score.map(|at| &review.fill_scores[at]);
                for (quantity, probability) in (0..=maximum).zip(masses) {
                    if probability == 0.0 { continue; }
                    let probability = row_probability * probability / mass;
                    let fill = side * quantity;
                    let value = match score {
                        Some(score) => point_of(score.evaluate(fill)?),
                        None => point_of(outcome.score),
                    };
                    reward += probability * value;
                    add(self.lots + fill, probability)?;
                }
                continue;
            }
            let mass: f64 = outcomes.iter().map(|outcome| point_of(outcome.probability).max(0.0)).sum();
            if !(mass > 0.0) { return Err("Unknown: SMDP review row has no outcome mass".into()); }
            for outcome in outcomes {
                let probability = row_probability * point_of(outcome.probability).max(0.0) / mass;
                if probability == 0.0 { continue; }
                let (low, high) = outcome.signed_fill_lots;
                // A fill range without its conditional law: its center lot.
                let fill = low + (high - low) / 2;
                let value = match outcome.fill_score.map(|at| &review.fill_scores[at]) {
                    Some(score) => point_of(score.evaluate(fill)?),
                    None => point_of(outcome.score),
                };
                reward += probability * value;
                add(self.lots + fill, probability)?;
            }
        }
        if !(seconds > 0.0) {
            return Err("Unknown: SMDP review has no positive expected duration".into());
        }
        let _ = origin;
        Ok(super::smdp::ReviewLaw { reward, seconds, successors: successors.into_iter().collect() })
    }
}

impl InventoryPolicy {
    /// Publish H(q, t) = g t + b(q) (+ settled Funding) for t > 0, with the
    /// authorized terminal disposal at t = 0: the average-reward value seen
    /// from a review with t seconds of local horizon left.
    fn smdp_values(&self, horizon: f64, solution: &super::smdp::Solution, work: &mut dyn SolverWork) -> Result<InventoryValues> {
        if !horizon.is_finite() || horizon <= 0.0 || solution.bias.len() != self.states.len() {
            return Err("invalid SMDP publication horizon".into());
        }
        let mut nodes: Vec<f64> = self.funding.iter().map(|cash| cash.remaining_seconds)
            .filter(|&time| 0.0 < time && time < horizon).collect();
        nodes.push(horizon);
        nodes.sort_unstable_by(f64::total_cmp);
        nodes.dedup();
        reserve_solver_items::<ValueVector>(work, self.states.len().saturating_mul(2 * nodes.len() + 2))?;
        let disposal: Vec<ValueVector> = self.states.iter().map(|state| state.disposal.clone()).collect();
        let at = |time: f64| -> Result<Vec<ValueVector>> {
            self.states.iter().enumerate().map(|(index, _)| {
                let mut value = solution.gain * time + solution.bias[index];
                for cash in &self.funding {
                    if cash.remaining_seconds <= time {
                        value += point_of(cash.cash_by_state[index]);
                    }
                }
                let mut vector = ValueVector::zero();
                vector.profit = Interval::point(value);
                Ok(vector)
            }).collect()
        };
        let mut points = vec![disposal];
        let mut bands = Vec::with_capacity(nodes.len());
        let mut previous_time = 0.0;
        for &time in &nodes {
            charge(work, self.states.len())?;
            let right = at(time)?;
            // Between nodes the value is affine in t; the band at the
            // terminal end also spans the disposal at t = 0.
            let left = if previous_time == 0.0 { points[0].clone() } else { at(previous_time)? };
            let inner = if previous_time == 0.0 { at(0.0)? } else { left.clone() };
            let band = right.iter().zip(&left).zip(&inner)
                .map(|((right, left), inner)| right.hull(left)?.hull(inner))
                .collect::<Result<Vec<_>>>()?;
            bands.push(band);
            points.push(right);
            previous_time = time;
        }
        nodes.insert(0, 0.0);
        Ok(InventoryValues { horizon, lots: self.states.iter().map(|state| state.lots).collect(), nodes, points, bands })
    }

    /// Reference policy improvement on the point review laws (#407 D):
    /// Howard iteration of the average-reward SMDP anchored at zero
    /// inventory. Every state may also exit to zero inventory at its
    /// authorized terminal disposal, which keeps the policy unichain; the
    /// published values follow the improved policy.
    pub(crate) fn improve_reference_smdp<T>(
        mut self,
        horizon: f64,
        remaining: Interval,
        constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
        model_error_for_policy: impl FnOnce(&Self, &InventoryValues, &[Option<InventoryState>], &mut dyn SolverWork) -> Result<(ValueVector, T)>,
        mut scan: impl FnMut(
            &InventoryState, Option<&InventoryState>, usize, &mut dyn SolverWork,
        ) -> Result<(Vec<InventoryState>, Option<usize>)>,
    ) -> Result<(Self, InventoryValues, Vec<bool>, T)> {
        use super::smdp::ReviewLaw;
        remaining.validate()?;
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
        let anchor = index(0).ok_or("Unknown: SMDP anchor (zero inventory) is outside the lattice")?;
        // Actions per state: 0 the incumbent (wait), 1 exit at the disposal
        // score, 2 + k the anchor's quote k translated to the state.
        let mut laws: Vec<[ReviewLaw; 2]> = Vec::with_capacity(count);
        for state in &self.states {
            let incumbent = state.point_review_law(constraints, &index)?;
            let exit = ReviewLaw {
                reward: point_of(constraints.score(&state.disposal)?),
                seconds: incumbent.seconds,
                successors: vec![(anchor, 1.0)],
            };
            laws.push([incumbent, exit]);
        }
        let incumbents_ms = started.elapsed().as_millis();
        let time_left_ms = work.time_left().map(|left| left.as_millis());
        // A quote's review law (fill probability, duration, fill sizes) does
        // not depend on the inventory it is posted from; only the holding
        // part of the reward does. Scan the quotes once, at the anchor, within
        // half of the time left, and translate them to every state.
        let scan_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut anchor_quotes: Vec<(ReviewLaw, InventoryState)> = Vec::new();
        let (mut refused, mut first_refusal, mut scan_complete) = (0usize, None::<String>, true);
        let mut offset = Some(0);
        while let Some(start) = offset {
            if start > 0 && scan_end.is_some_and(|end| std::time::Instant::now() >= end) {
                scan_complete = false;
                break;
            }
            POINT_SCAN.with(|flag| flag.set(true));
            let scanned_chunk = scan(&self.states[anchor], None, start, work);
            POINT_SCAN.with(|flag| flag.set(false));
            let (choices, next) = scanned_chunk?;
            if next.is_some_and(|next| next <= start) {
                return Err("inventory surface scan did not advance".into());
            }
            offset = next;
            for choice in choices {
                if choice.lots != self.states[anchor].lots || choice.disposal != self.states[anchor].disposal {
                    return Err("reference action changes inventory or terminal disposal contract".into());
                }
                match choice.point_review_law(constraints, &index) {
                    Ok(law) => anchor_quotes.push((law, choice)),
                    Err(reason) => {
                        refused += 1;
                        first_refusal.get_or_insert(reason);
                    }
                }
            }
        }
        let scan_ms = started.elapsed().as_millis();
        // Holding reward per second of waiting, relative to the anchor.
        let holding: Vec<f64> = laws.iter()
            .map(|[wait, _]| wait.reward / wait.seconds - laws[anchor][0].reward / laws[anchor][0].seconds)
            .collect();
        // R + P b − g τ of anchor quote k translated to state `at`; None when
        // a fill would leave the lattice.
        let translated_score = |k: usize, at: usize, solution: &super::smdp::Solution| -> Option<f64> {
            let law = &anchor_quotes[k].0;
            let mut expected = 0.0;
            for &(target, probability) in &law.successors {
                if probability == 0.0 { continue; }
                let target = (target + at).checked_sub(anchor).filter(|&target| target < count)?;
                expected += probability * solution.bias[target];
            }
            Some(law.reward + law.seconds * holding[at] + expected - solution.gain * law.seconds)
        };
        let law_of = |at: usize, choice: usize| -> ReviewLaw {
            match choice {
                0 | 1 => laws[at][choice].clone(),
                k => {
                    let law = &anchor_quotes[k - 2].0;
                    ReviewLaw {
                        reward: law.reward + law.seconds * holding[at],
                        seconds: law.seconds,
                        successors: law.successors.iter().filter(|(_, p)| *p != 0.0)
                            .map(|&(target, p)| (target + at - anchor, p)).collect(),
                    }
                }
            }
        };
        {
            // The anchor's incumbent and its best few quotes, at b = 0.
            let mut best: Vec<(f64, usize)> = anchor_quotes.iter().enumerate()
                .map(|(k, (law, _))| (law.reward / law.seconds, k)).collect();
            best.sort_by(|a, b| b.0.total_cmp(&a.0));
            let describe = |law: &ReviewLaw, state: Option<&InventoryState>| {
                let quote = state.and_then(|state| state.reference_action.as_ref())
                    .map(|quote| (quote.side, quote.price_ticks, quote.lots));
                let moved: f64 = law.successors.iter().filter(|(target, _)| *target != anchor).map(|(_, p)| p).sum();
                format!("{quote:?} R {:.6} tau {:.3}s fill-p {:.4}", law.reward, law.seconds, moved)
            };
            eprintln!("inventory SMDP anchor: wait {} | best {}", describe(&laws[anchor][0], None),
                best.iter().take(3).map(|&(_, k)| describe(&anchor_quotes[k].0, Some(&anchor_quotes[k].1)))
                    .collect::<Vec<_>>().join(" | "));
        }
        eprintln!("inventory SMDP timing: incumbents {incumbents_ms} ms, time left {time_left_ms:?} ms, anchor scan {} ms, {} quotes, complete {scan_complete}",
            scan_ms - incumbents_ms, anchor_quotes.len());
        // Howard policy iteration from wait at the anchor and exit elsewhere.
        let solve_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut policy: Vec<usize> = (0..count).map(|at| usize::from(at != anchor)).collect();
        let evaluate_policy = |policy: &[usize]| {
            let chosen: Vec<ReviewLaw> = policy.iter().enumerate().map(|(at, &choice)| law_of(at, choice)).collect();
            super::smdp::evaluate(&chosen.iter().collect::<Vec<_>>(), anchor)
        };
        let mut solution = evaluate_policy(&policy)?;
        let mut rounds = 0usize;
        while rounds < count && !solve_end.is_some_and(|end| std::time::Instant::now() >= end) {
            rounds += 1;
            let tolerance = solution.residual;
            let mut next = policy.clone();
            for at in 0..count {
                work.charge(1)?;
                let score = |choice: usize| match choice {
                    0 | 1 => Some(laws[at][choice].score(&solution)),
                    k => translated_score(k - 2, at, &solution),
                };
                let incumbent = score(policy[at]).ok_or("SMDP incumbent left the lattice")?;
                let (mut best, mut value) = (policy[at], incumbent);
                for choice in 0..anchor_quotes.len() + 2 {
                    if let Some(candidate) = score(choice) && candidate > value {
                        (best, value) = (choice, candidate);
                    }
                }
                if best != policy[at] && value > incumbent + tolerance {
                    next[at] = best;
                }
            }
            if next == policy {
                break;
            }
            // The average-reward comparison holds only for a policy that
            // returns to the anchor within the mandate. Changed states that
            // cannot reach the anchor, or reach it only after the remaining
            // mandate in expectation, go back to their previous action;
            // repeat until the improved policy is admissible.
            let mut accepted = None;
            loop {
                // Breadth-first search backwards from the anchor.
                let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); count];
                for at in 0..count {
                    for (target, probability) in law_of(at, next[at]).successors {
                        if probability > 0.0 && target != at {
                            predecessors[target].push(at);
                        }
                    }
                }
                let mut reaches = vec![false; count];
                reaches[anchor] = true;
                let mut frontier = vec![anchor];
                while let Some(target) = frontier.pop() {
                    for &at in &predecessors[target] {
                        if !reaches[at] {
                            reaches[at] = true;
                            frontier.push(at);
                        }
                    }
                }
                let mut reverted = false;
                for at in 0..count {
                    if !reaches[at] && next[at] != policy[at] {
                        next[at] = policy[at];
                        reverted = true;
                    }
                }
                if reverted {
                    continue;
                }
                let Ok(evaluated) = evaluate_policy(&next) else { break };
                for at in 0..count {
                    if evaluated.return_seconds[at] > remaining.upper && next[at] != policy[at] {
                        next[at] = policy[at];
                        reverted = true;
                    }
                }
                if !reverted {
                    accepted = Some(evaluated);
                    break;
                }
            }
            match accepted {
                Some(evaluated) if next != policy => {
                    policy = next;
                    solution = evaluated;
                }
                _ => break,
            }
        }
        let chosen_quotes = policy.iter().filter(|&&choice| choice >= 2).count();
        let exits = (0..count).filter(|&at| at != anchor && policy[at] == 1).count();
        eprintln!("inventory SMDP: {} anchor quotes refused {refused} {first_refusal:?}, {rounds} rounds, gain {:.6}/s residual {:.3e}, quotes {chosen_quotes} exits {exits}, bias at 0 ±1 {:?}, {} ms",
            anchor_quotes.len(), solution.gain, solution.residual,
            [anchor.checked_sub(1), Some(anchor), Some(anchor + 1).filter(|&at| at < count)].map(|at| at.map(|at| solution.bias[at])),
            started.elapsed().as_millis());
        // Materialize the chosen quotes on their own states, nearest the
        // anchor first, within half of the time then left. A state that is
        // not reached, or whose quote cannot be valued there, keeps waiting.
        let mut possibly_positive = vec![false; count];
        let mut replaced: Vec<Option<InventoryState>> = Vec::new();
        replaced.resize_with(count, || None);
        let materialize_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut order: Vec<usize> = (0..count).filter(|&at| policy[at] >= 2).collect();
        order.sort_by_key(|&at| self.states[at].lots.unsigned_abs());
        let (mut materialized, mut failed, mut first_failure) = (0usize, 0usize, None::<String>);
        for at in order {
            if materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                break;
            }
            let k = policy[at] - 2;
            let mut action = anchor_quotes[k].1.clone();
            action.lots = self.states[at].lots;
            action.disposal = self.states[at].disposal.clone();
            let advantage = (translated_score(k, at, &solution).ok_or("SMDP quote left the lattice")?
                - laws[at][0].score(&solution)) / anchor_quotes[k].0.seconds;
            let rows = scan(&self.states[at], Some(&action), 0, work);
            let mut complete = match rows {
                Ok((mut rows, None)) if rows.len() == 1 => rows.pop().ok_or("selected reference reward is missing")?,
                Ok(_) => {
                    failed += 1;
                    first_failure.get_or_insert_with(|| "selected reference did not materialize on its source cut".into());
                    continue;
                }
                Err(reason) => {
                    failed += 1;
                    first_failure.get_or_insert(reason);
                    continue;
                }
            };
            if complete.lots != action.lots || complete.disposal != action.disposal {
                return Err("materialized reference changes the selected transition".into());
            }
            complete.reference_action = action.reference_action;
            if let Some(quote) = &mut complete.reference_action {
                quote.inventory_lots = complete.lots;
                quote.improvement_per_second = Interval::point(advantage);
                quote.ranking_margin_per_second = None;
            }
            possibly_positive[at] = advantage > 0.0;
            materialized += 1;
            let waiting = std::mem::replace(&mut self.states[at], complete);
            replaced[at] = Some(waiting);
        }
        eprintln!("inventory SMDP materialized {materialized}/{chosen_quotes}, failed {failed} {first_failure:?}, {} ms",
            started.elapsed().as_millis());
        let mut values = self.smdp_values(horizon, &solution, work)?;
        let (model_error, provisional) = model_error_for_policy(&self, &values, &replaced, work)?;
        let model_error = model_error.hull(&ValueVector::zero())?;
        if model_error != ValueVector::zero() {
            for row in values.points.iter_mut().chain(&mut values.bands) {
                work.charge(row.len())?;
                for value in row {
                    *value = with_model_error(value, &model_error)?;
                }
            }
        }
        Ok((self, values, possibly_positive, provisional))
    }
}
