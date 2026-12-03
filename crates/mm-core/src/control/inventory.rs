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
    /// Per row, its probability and conditional elapsed time under the
    /// point conditional law of the same public rows (#407 K1/K3), or None
    /// when any row lacks one.
    #[serde(skip)]
    point: Option<Vec<(f64, f64)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct InventoryReviewTiming {
    pub expected_seconds: Interval,
    pub support_seconds: Interval,
    pub at_deadline: bool,
}

impl InventoryReviewLaw {
    pub(crate) fn new(
        rows: impl Iterator<Item = (Interval, InventoryReviewTiming, Option<(f64, f64)>)> + Clone,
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
        let mut point = Some(Vec::with_capacity(count));
        let mut deadline_seen = false;
        for (probability, row, point_row) in rows {
            match (point_row, point.as_mut()) {
                (Some((mass, seconds)), Some(points)) => {
                    if !mass.is_finite() || mass < 0.0 || !seconds.is_finite()
                        || seconds < row.support_seconds.lower || seconds > row.support_seconds.upper
                    {
                        return Err("invalid point inventory review row".into());
                    }
                    points.push((mass, seconds));
                }
                _ => point = None,
            }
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
            probabilities: retained, timing, reviews_per_second, point,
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
    /// Scored reward per lot of origin inventory beyond the holding term:
    /// minus the running-risk price times the outcome's `risk_per_lot`.
    reward_per_lot: f64,
    point_probability: Option<f64>,
    /// Point branches (probability, signed fill, scored point value, scored
    /// reward per lot) of the outcome's point law, when it has one.
    point_branches: Option<Vec<(f64, i64, f64, f64)>>,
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
    /// The ask leg (price ticks, lots) when this bid rests together with an
    /// ask through the same reviews (#485).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<(i64, i64)>,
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
    /// Running risk per lot of origin inventory beyond the holding term:
    /// 2u²E[∫Y_(s−) d[M]_s] for the net fill Y of this outcome during the
    /// review (#576). The same outcome posted from origin q carries q times
    /// this much more running risk than from zero inventory.
    #[serde(skip)]
    pub risk_per_lot: Option<Interval>,
    /// Probability of this outcome given its row under the point
    /// conditional law (#407 K2), when a point producer covers the row.
    #[serde(skip)]
    pub point_probability: Option<f64>,
    /// The outcome's point conditional law of fills and rewards (#407
    /// K2/K4), when a point producer covers it: branches over the fills the
    /// outcome leaves open (a concurrent order's lot law), each with its
    /// point reward. The order residual is added at scoring.
    #[serde(skip)]
    pub point_branches: Option<Vec<InventoryPointBranch>>,
}

/// One branch of an outcome's point law (#407 K2/K4).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InventoryPointBranch {
    /// Probability given the outcome; the branches of an outcome sum to 1.
    pub probability: f64,
    pub signed_fill_lots: i64,
    /// Point reward of the step, without the order residual.
    pub reward: ValueVector,
    /// Point path-risk cross term per lot of origin inventory (#576).
    pub risk_per_lot: f64,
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
        &mut self, law: &Arc<InventoryReviewLaw>, rewards: Vec<ValueVector>, point_rewards: &[Option<ValueVector>],
        work: &mut dyn SolverWork,
    ) -> Result<()> {
        if rewards.len() != law.probabilities.len() || point_rewards.len() != rewards.len() {
            return Err("waiting rewards differ from the original public review".into());
        }
        reserve_solver_buffers(work, &[
            (rewards.len(), std::mem::size_of::<usize>()),
            (rewards.len(), std::mem::size_of::<InventoryReviewOutcome>()),
            (1, std::mem::size_of::<InventoryOriginalReview>() + 2 * std::mem::size_of::<usize>()),
        ])?;
        work.charge(rewards.len())?;
        let row_ends = (1..=rewards.len()).collect();
        let outcomes = rewards.into_iter().zip(point_rewards).map(|(reward, point)| InventoryReviewOutcome {
            probability: Interval::point(1.0), signed_fill_lots: (0, 0), reward,
            signed_fill_prefix_lots: Some((0, 0)),
            order_residual: None,
            path_score: None, path_value: None, risk_per_lot: None, point_probability: Some(1.0),
            point_branches: point.clone().map(|reward| vec![InventoryPointBranch {
                probability: 1.0, signed_fill_lots: 0, reward, risk_per_lot: 0.0,
            }]),
        }).collect();
        self.original_review = Some(Arc::new(InventoryOriginalReview {
            law: Arc::clone(law), reward_source_remaining: None, row_ends, outcomes,
        }));
        Ok(())
    }

    pub(crate) fn bind_waiting_review(
        &mut self, law: &Arc<InventoryReviewLaw>, row_scores: Vec<Interval>, point_rewards: &[Option<ValueVector>],
        constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<()> {
        constraints.validate()?;
        if point_rewards.len() != row_scores.len() {
            return Err("waiting point rewards differ from the original public review".into());
        }
        reserve_solver_buffers(work, &[
            (row_scores.len(), std::mem::size_of::<usize>()),
            (row_scores.len(), std::mem::size_of::<InventoryScoredOutcome>()),
            (row_scores.len(), std::mem::size_of::<Option<InventoryFillTails>>()),
        ])?;
        work.charge(row_scores.len())?;
        let row_ends = (1..=row_scores.len()).collect();
        let outcomes = row_scores.iter().zip(point_rewards).map(|(&score, point)| Ok(InventoryScoredOutcome {
            probability: Interval::point(1.0), signed_fill_lots: (0, 0), score, fill_score: None, path_score: None,
            reward_per_lot: 0.0,
            point_probability: Some(1.0),
            point_branches: point.as_ref().map(|reward| -> Result<_> {
                Ok(vec![(1.0, 0, constraints.score(reward)?.midpoint(), 0.0)])
            }).transpose()?,
        })).collect::<Result<_>>()?;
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
                    let reward_per_lot = match outcome.risk_per_lot {
                        Some(risk) => -constraints.running_risk * point_of(risk),
                        None => 0.0,
                    };
                    // The point value of each branch: its point step reward plus
                    // the order residual, whose point stays at its enclosure
                    // center (resting continuation, open).
                    let point_branches = outcome.point_branches.as_ref().map(|branches| {
                        work.charge(branches.len())?;
                        branches.iter().map(|branch| {
                            let value = match &outcome.order_residual {
                                Some(residual) => branch.reward.add(residual)?,
                                None => branch.reward.clone(),
                            };
                            Ok((branch.probability, branch.signed_fill_lots, constraints.score(&value)?.midpoint(),
                                -constraints.running_risk * branch.risk_per_lot))
                        }).collect::<Result<Vec<_>>>()
                    }).transpose()?;
                    outcomes.push(InventoryScoredOutcome {
                        probability: outcome.probability, signed_fill_lots: outcome.signed_fill_lots, score, fill_score, path_score: outcome.path_score,
                        reward_per_lot,
                        point_probability: outcome.point_probability,
                        point_branches,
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
    maximum_solver_work: usize,
    /// Absolute value tolerance of the finite-horizon recursion.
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
    /// A bid and an ask resting together (#485).
    Pair { bid_price_ticks: i64, bid_lots: i64, ask_price_ticks: i64, ask_lots: i64 },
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
            if let FrozenInventoryAction::Pair { bid_price_ticks, bid_lots, ask_price_ticks, ask_lots } = row.action
                && (bid_price_ticks <= 0 || bid_lots <= 0 || ask_price_ticks <= bid_price_ticks || ask_lots <= 0)
            {
                return Err("invalid frozen two-sided reference quote".into());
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

fn charge(work: &mut dyn SolverWork, amount: usize) -> Result<()> {
    work.charge(amount)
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
            maximum_solver_work: self.maximum_solver_work,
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
            let action = state.reference_action.as_ref().map_or(FrozenInventoryAction::Wait, |quote| match quote.paired {
                Some((ask_price_ticks, ask_lots)) => FrozenInventoryAction::Pair {
                    bid_price_ticks: quote.price_ticks, bid_lots: quote.lots, ask_price_ticks, ask_lots,
                },
                None => FrozenInventoryAction::Post { side: quote.side, price_ticks: quote.price_ticks, lots: quote.lots },
            });
            let improvement_per_second = state.reference_action.as_ref()
                .map_or(0.0, |quote| quote.improvement_per_second.midpoint());
            rows.push(FrozenInventoryRow {
                lots: state.lots, action, improvement_per_second, rate: state.rate.vector()?.clone(), jumps: state.jumps.clone(),
            });
        }
        Ok(FrozenInventoryPolicy { rows, touch_ticks })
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
                    path_score: None, path_value: None, risk_per_lot: None, point_probability: None,
                    point_branches: None,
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

impl InventoryValues {
    /// The point value scores of the inventories `lots` at the nodes that
    /// cover remaining times in [earliest, latest], computed once per
    /// decision (#407 K7), for `R_a + Σ P_a(q') V(q', t − τ_a)`. The
    /// finite-horizon publication adds a Funding node's cash before
    /// publishing that node, so the band above it already carries it.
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
        work.charge(count)?;
        reserve_solver_items::<f64>(work, count)?;
        let mut scores = Vec::with_capacity(count);
        for node in first..=last {
            for state in start..=end {
                scores.push(constraints.score(&self.points[node][state])?.midpoint());
            }
        }
        Ok(PointValueStrip {
            first_lots: *lots.start(), width, nodes: self.nodes[first..=last].to_vec(), scores,
        })
    }
}

/// Point value scores of a window of inventories at the nodes that cover a
/// window of remaining times (`InventoryValues::point_strip`). Inside a band
/// the values are affine in t, so linear interpolation between its two ends
/// is exact.
pub(crate) struct PointValueStrip {
    first_lots: i64,
    width: usize,
    nodes: Vec<f64>,
    scores: Vec<f64>,
}

impl PointValueStrip {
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
            return Ok(super::smdp::ReviewLaw {
                reward: flow * seconds, seconds, successors: successors.into_iter().collect(), reward_per_lot: 0.0,
            });
        };
        let law = &review.law;
        // The point conditional law of the same rows (#407 K1/K3) where the
        // kernel produced one; otherwise the previous enclosure centers (open).
        let point = law.point.as_ref();
        let row_mass: Vec<f64> = match point {
            Some(point) => point.iter().map(|&(probability, _)| probability).collect(),
            None => law.probabilities.iter().map(|&p| point_of(p).max(0.0)).collect(),
        };
        let total_mass: f64 = row_mass.iter().sum();
        if !(total_mass > 0.0) {
            return Err("Unknown: SMDP review law has no probability mass".into());
        }
        let (mut seconds, mut reward, mut reward_per_lot) = (0.0, 0.0, 0.0);
        let mut start = 0;
        for (row, &end) in review.row_ends.iter().enumerate() {
            let outcomes = &review.outcomes[start..end];
            start = end;
            let row_probability = row_mass[row] / total_mass;
            if row_probability == 0.0 { continue; }
            seconds += row_probability * match point {
                Some(point) => point[row].1,
                None => point_of(law.timing[row].expected_seconds),
            };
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
                reward_per_lot += row_probability * outcome.reward_per_lot;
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
            // The point outcome law (#407 K2) where the row has one; otherwise
            // the previous enclosure centers (open).
            let pointed = outcomes.iter().all(|outcome| outcome.point_probability.is_some());
            let outcome_mass = |outcome: &InventoryScoredOutcome| match outcome.point_probability {
                Some(probability) if pointed => probability,
                _ => point_of(outcome.probability).max(0.0),
            };
            let mass: f64 = outcomes.iter().map(outcome_mass).sum();
            if !(mass > 0.0) { return Err("Unknown: SMDP review row has no outcome mass".into()); }
            for outcome in outcomes {
                let probability = row_probability * outcome_mass(outcome) / mass;
                if probability == 0.0 { continue; }
                // The outcome's point law of fills and rewards (#407 K2/K4).
                if let Some(branches) = &outcome.point_branches {
                    for &(weight, fill, value, per_lot) in branches {
                        let probability = probability * weight;
                        if probability == 0.0 { continue; }
                        reward += probability * value;
                        reward_per_lot += probability * per_lot;
                        add(self.lots + fill, probability)?;
                    }
                    continue;
                }
                let (low, high) = outcome.signed_fill_lots;
                // A fill range without its conditional law: its center lot.
                let fill = low + (high - low) / 2;
                let value = match outcome.fill_score.map(|at| &review.fill_scores[at]) {
                    Some(score) => point_of(score.evaluate(fill)?),
                    None => point_of(outcome.score),
                };
                reward += probability * value;
                reward_per_lot += probability * outcome.reward_per_lot;
                add(self.lots + fill, probability)?;
            }
        }
        if !(seconds > 0.0) {
            return Err("Unknown: SMDP review has no positive expected duration".into());
        }
        let _ = origin;
        Ok(super::smdp::ReviewLaw { reward, seconds, successors: successors.into_iter().collect(), reward_per_lot })
    }
}

impl InventoryState {
    /// A bid and an ask resting together through the same public review
    /// (#485). One public trade executes at one price on one resting side,
    /// so on each public row at most one leg can fill. The pair's outcomes
    /// on a row are the filling leg's outcomes, and the other leg adds its
    /// own expected row value over waiting (its request, capital and resting
    /// residual). A row on which both legs can fill has no such
    /// decomposition and the pair is refused. `waiting` is the Wait state at
    /// the same inventory on the same review; the legs carry their original
    /// review rows (materialized without constraints).
    pub(crate) fn paired(
        bid: &Self, ask: &Self, waiting: &Self, lattice: &std::ops::RangeInclusive<i64>, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let (Some(bids), Some(asks), Some(waits)) = (&bid.original_review, &ask.original_review, &waiting.original_review) else {
            return Err("Unknown: two-sided quote legs lack their original review rows".into());
        };
        let (Some(bid_quote), Some(ask_quote)) = (&bid.reference_action, &ask.reference_action) else {
            return Err("two-sided quote legs lack their quotes".into());
        };
        let rows_count = bids.law.probabilities.len();
        if bid_quote.side != 1 || ask_quote.side != -1 || bid_quote.paired.is_some() || ask_quote.paired.is_some()
            || bid.lots != ask.lots || bid.lots != waiting.lots
            || bid.disposal != ask.disposal || bid.disposal != waiting.disposal
            || !Arc::ptr_eq(&bids.law, &asks.law) || !Arc::ptr_eq(&bids.law, &waits.law)
            || [bids, asks, waits].iter().any(|review| review.row_ends.len() != rows_count)
        {
            return Err("Unknown: two-sided quote legs do not share one public review".into());
        }
        work.charge(bids.outcomes.len().saturating_add(asks.outcomes.len()).saturating_add(waits.outcomes.len()))?;
        reserve_solver_items::<InventoryReviewRow>(work, rows_count)?;
        reserve_solver_items::<InventoryReviewOutcome>(work, bids.outcomes.len().saturating_add(asks.outcomes.len()))?;
        let fills = |outcomes: &[InventoryReviewOutcome]| outcomes.iter()
            .any(|outcome| outcome.probability.upper > 0.0 && outcome.signed_fill_lots != (0, 0));
        let mut rows = Vec::with_capacity(rows_count);
        let (mut bid_start, mut ask_start, mut wait_start) = (0, 0, 0);
        for (row, &probability) in bids.law.probabilities.iter().enumerate() {
            let bid_rows = bids.outcomes.get(bid_start..bids.row_ends[row]).ok_or("invalid bid leg rows")?;
            let ask_rows = asks.outcomes.get(ask_start..asks.row_ends[row]).ok_or("invalid ask leg rows")?;
            let [wait_row] = waits.outcomes.get(wait_start..waits.row_ends[row]).ok_or("invalid waiting rows")? else {
                return Err("waiting review row lacks its single outcome".into());
            };
            (bid_start, ask_start, wait_start) = (bids.row_ends[row], asks.row_ends[row], waits.row_ends[row]);
            let (filling, other) = match (fills(bid_rows), fills(ask_rows)) {
                (true, true) => return Err("Unknown: both legs of a two-sided quote can fill on one public row".into()),
                (false, true) => (ask_rows, bid_rows),
                _ => (bid_rows, ask_rows),
            };
            if filling.iter().chain(other).any(|outcome| outcome.path_value.is_some() || outcome.path_score.is_some()) {
                return Err("Unknown: a two-sided quote leg has whole-path outcomes".into());
            }
            // The other leg's expected value on this row, by its point outcome
            // law (#407 K2) where it has one, otherwise the enclosure centers.
            let pointed = other.iter().all(|outcome| outcome.point_probability.is_some());
            let outcome_mass = |outcome: &InventoryReviewOutcome| match outcome.point_probability {
                Some(probability) if pointed => probability,
                _ => point_of(outcome.probability).max(0.0),
            };
            let mass: f64 = other.iter().map(outcome_mass).sum();
            if !(mass > 0.0) {
                return Err("Unknown: two-sided quote leg has no row outcome mass".into());
            }
            let mut other_value = ValueVector::zero();
            for outcome in other {
                let weight = outcome_mass(outcome) / mass;
                if weight > 0.0 {
                    other_value = other_value.add(&outcome.value_at_review()?.scale(Interval::point(weight))?)?;
                }
            }
            let extra = other_value.sub(&wait_row.value_at_review()?)?;
            // The same extra under the point law (#407 K4): the other leg's
            // point branch values over waiting's point reward, when both
            // have one; otherwise the filling leg loses its point rewards.
            let point_extra = (|| -> Option<ValueVector> {
                let mut value = ValueVector::zero();
                for outcome in other {
                    let weight = outcome_mass(outcome) / mass;
                    if weight == 0.0 { continue; }
                    for branch in outcome.point_branches.as_ref()? {
                        let branch_value = match &outcome.order_residual {
                            Some(residual) => branch.reward.add(residual).ok()?,
                            None => branch.reward.clone(),
                        };
                        value = value.add(&branch_value.scale(Interval::point(weight * branch.probability)).ok()?).ok()?;
                    }
                }
                let [wait] = wait_row.point_branches.as_deref()? else { return None };
                value.sub(&wait.reward).ok()
            })();
            let outcomes = filling.iter().map(|outcome| Ok(InventoryReviewOutcome {
                reward: outcome.reward.add(&extra)?,
                point_branches: match (&outcome.point_branches, &point_extra) {
                    (Some(branches), Some(point_extra)) => Some(branches.iter().map(|branch| Ok(InventoryPointBranch {
                        reward: branch.reward.add(point_extra)?,
                        ..branch.clone()
                    })).collect::<Result<Vec<_>>>()?),
                    _ => None,
                },
                ..outcome.clone()
            })).collect::<Result<Vec<_>>>()?;
            rows.push(InventoryReviewRow { probability, outcomes, fill_reward: None, fill_tails: None });
        }
        let remaining = bids.reward_source_remaining.unwrap_or_else(|| bids.law.source_remaining());
        let mut state = Self::from_review_scored(
            bid.lots, lattice, &rows, &bids.law, remaining, bid.disposal.clone(), None, work,
        )?;
        state.reference_action = Some(ReferenceQuote {
            paired: Some((ask_quote.price_ticks, ask_quote.lots)),
            ..bid_quote.clone()
        });
        Ok(state)
    }
}

impl InventoryPolicy {
    /// Values of the fixed published policy on the finite calendar (#407):
    /// a backward recursion from the authorized terminal disposal at t = 0,
    /// with each Funding settlement paid at its own time on the inventory
    /// held then, and review steps at the published point review laws.
    ///
    /// A review of mean length τ_i is a renewal whose next state follows
    /// P_i·; on the calendar it moves at rates P_ij/τ_i and earns R_i/τ_i
    /// per second. The recursion is the uniformized chain at the fastest
    /// total jump rate, which is exact for those rates. Inside a segment
    /// between nodes, once the per-step increments settle (their change
    /// shrinking geometrically, so the rest of the segment cannot move the
    /// values by more than the time-value tolerance), the remaining steps
    /// are taken as one affine extension of those increments.
    ///
    /// Publishes the same nodes, points and bands as before: points hold the
    /// scored value V(q, t) in `profit` (the disposal itself at t = 0), bands
    /// enclose every recursion value inside each open segment. Also returns
    /// the values at `now` seconds left, a node.
    fn finite_horizon_values(
        &self, horizon: f64, now: f64, laws: &[&super::smdp::ReviewLaw], constraints: &OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<(InventoryValues, Vec<f64>)> {
        let count = self.states.len();
        if !horizon.is_finite() || horizon <= 0.0 || !(now > 0.0 && now <= horizon) || laws.len() != count {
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
        let step = if fastest > 0.0 { 1.0 / fastest } else { horizon };
        let entries = count.saturating_add(jumps.iter().map(Vec::len).sum::<usize>());
        let tolerance = self.time_value_tolerance.profit.upper;
        let tolerance = if tolerance.is_finite() && tolerance > 0.0 { tolerance } else { 0.0 };
        // Nodes: Funding times, the current clock, one longest review before
        // it (so V(q', now − τ) of every published review lies in one
        // segment), and the horizon. Each segment also gets a node where its
        // increments settle: past it the values are affine in t, so linear
        // interpolation between published points is exact there.
        let longest = laws.iter().map(|law| law.seconds).fold(0.0, f64::max);
        let mut targets: Vec<f64> = self.funding.iter().map(|cash| cash.remaining_seconds)
            .chain([now, now - longest, horizon]).filter(|&time| 0.0 < time && time <= horizon).collect();
        targets.sort_unstable_by(f64::total_cmp);
        targets.dedup();
        reserve_solver_items::<ValueVector>(work, count.saturating_mul(4 * targets.len() + 2))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(6))?;
        let disposal: Vec<ValueVector> = self.states.iter().map(|state| state.disposal.clone()).collect();
        let mut value = disposal.iter().map(|vector| constraints.score(vector).map(point_of)).collect::<Result<Vec<_>>>()?;
        // Funding settled exactly at the end is paid on every path with time left.
        for cash in self.funding.iter().filter(|cash| cash.remaining_seconds <= 0.0) {
            for (value, &payment) in value.iter_mut().zip(&cash.cash_by_state) {
                *value += point_of(payment);
            }
        }
        fn scored(values: &[f64]) -> Vec<ValueVector> {
            values.iter().map(|&value| {
                let mut vector = ValueVector::zero();
                vector.profit = Interval::point(value);
                vector
            }).collect()
        }
        // Close the band since the last published node and publish `value`.
        fn publish(
            time: f64, value: &[f64], low: &[f64], high: &[f64],
            nodes: &mut Vec<f64>, points: &mut Vec<Vec<ValueVector>>, bands: &mut Vec<Vec<ValueVector>>,
        ) -> Result<()> {
            let left_point = points.last().ok_or("finite-horizon publication lost its last node")?;
            let right_point = scored(value);
            let band = (0..value.len()).map(|at| {
                let mut vector = ValueVector::zero();
                vector.profit = Interval::new(low[at], high[at])?;
                vector.hull(&left_point[at])?.hull(&right_point[at])
            }).collect::<Result<Vec<_>>>()?;
            bands.push(band);
            points.push(right_point);
            nodes.push(time);
            Ok(())
        }
        let mut nodes = vec![0.0];
        let mut points = vec![disposal];
        let mut bands = Vec::with_capacity(2 * targets.len());
        let mut now_values = None;
        let mut next = vec![0.0; count];
        let (mut time, mut steps) = (0.0, 0usize);
        for &node in &targets {
            let (mut low, mut high) = (value.clone(), value.clone());
            let mut increment: Option<Vec<f64>> = None;
            let mut previous_change: Option<f64> = None;
            while time < node {
                let full = node - time > step;
                let delta = if full { step } else { node - time };
                work.charge(entries)?;
                steps += 1;
                for at in 0..count {
                    let here = value[at];
                    let moved: f64 = jumps[at].iter().map(|&(target, rate)| rate * (value[target] - here)).sum();
                    next[at] = here + delta * (flows[at] + moved);
                }
                let mut change = None;
                if full {
                    let current: Vec<f64> = next.iter().zip(&value).map(|(after, before)| after - before).collect();
                    if let Some(previous) = &increment {
                        change = Some(current.iter().zip(previous).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max));
                    }
                    increment = Some(current);
                } else {
                    increment = None;
                }
                std::mem::swap(&mut value, &mut next);
                time = if full { time + delta } else { node };
                for at in 0..count {
                    low[at] = low[at].min(value[at]);
                    high[at] = high[at].max(value[at]);
                }
                let (Some(change), Some(increments)) = (change, &increment) else {
                    previous_change = None;
                    continue;
                };
                // Geometric settling with ratio ρ moves the rest of the
                // segment by at most (steps left)·change·ρ/(1 − ρ).
                let left = (node - time) / step;
                let settled = if change == 0.0 {
                    true
                } else {
                    previous_change.is_some_and(|previous| {
                        let ratio = change / previous;
                        ratio < 1.0 && left * change * ratio / (1.0 - ratio) <= tolerance
                    })
                };
                previous_change = Some(change);
                if settled && left > 0.0 {
                    publish(time, &value, &low, &high, &mut nodes, &mut points, &mut bands)?;
                    for (value, increment) in value.iter_mut().zip(increments) {
                        *value += increment * left;
                    }
                    time = node;
                    // Affine in t: the endpoints enclose the open segment.
                    for at in 0..count {
                        low[at] = value[at].min(points[points.len() - 1][at].profit.lower);
                        high[at] = value[at].max(points[points.len() - 1][at].profit.upper);
                    }
                }
            }
            // The node itself is after any settlement there.
            for cash in self.funding.iter().filter(|cash| cash.remaining_seconds == node) {
                for (value, &payment) in value.iter_mut().zip(&cash.cash_by_state) {
                    *value += point_of(payment);
                }
            }
            publish(node, &value, &low, &high, &mut nodes, &mut points, &mut bands)?;
            if node == now {
                now_values = Some(value.clone());
            }
        }
        eprintln!("inventory SMDP finite horizon: {} nodes, step {step:.4}s, {steps} steps over {horizon:.0}s", nodes.len());
        let values = InventoryValues { horizon, lots: self.states.iter().map(|state| state.lots).collect(), nodes, points, bands };
        Ok((values, now_values.ok_or("finite-horizon publication lacks the current node")?))
    }

    /// Reference policy improvement on the point review laws (#407 D):
    /// Howard iteration of the average-reward SMDP anchored at zero
    /// inventory. Every state may also exit to zero inventory at its
    /// authorized terminal disposal, which keeps the policy unichain. The
    /// published values are the finite-calendar evaluation of the policy
    /// actually published: materialized quotes, Wait everywhere else.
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
                reward_per_lot: 0.0,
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
        // Lots of each state; the anchor is zero inventory.
        let lots: Vec<f64> = self.states.iter().map(|state| state.lots as f64).collect();
        // Holding reward per second of waiting, relative to the anchor.
        let holding: Vec<f64> = laws.iter()
            .map(|[wait, _]| wait.reward / wait.seconds - laws[anchor][0].reward / laws[anchor][0].seconds)
            .collect();
        // R + P b − g τ of anchor quote k translated to state `at`; None when
        // a fill would leave the lattice. Translation adds the holding rate
        // difference over the review and the path-risk cross term, linear in
        // the state's inventory (#576).
        let translated_score = |k: usize, at: usize, solution: &super::smdp::Solution| -> Option<f64> {
            let law = &anchor_quotes[k].0;
            let mut expected = 0.0;
            for &(target, probability) in &law.successors {
                if probability == 0.0 { continue; }
                let target = (target + at).checked_sub(anchor).filter(|&target| target < count)?;
                expected += probability * solution.bias[target];
            }
            Some(law.reward + law.seconds * holding[at] + law.reward_per_lot * lots[at] + expected
                - solution.gain * law.seconds)
        };
        // Two-sided actions (#485): a bid k and an ask l resting through the
        // same review. One public trade fills one resting side, so when no
        // public row can fill both a bid and an ask, the pair's point law is
        // the bid's plus the ask's minus waiting's: L_kl = L_k + L_l − L_wait
        // (rewards, successor masses and cross terms; the reviews share one
        // public law and so one mean duration). Pair choices are encoded
        // after the single quotes as 2 + K + k·K + l.
        let quotes = anchor_quotes.len();
        let anchor_law = self.states[anchor].rate.review().map(|review| Arc::clone(&review.law));
        let mut sides = Vec::with_capacity(quotes);
        let mut bid_rows: Vec<bool> = Vec::new();
        let mut ask_rows: Vec<bool> = Vec::new();
        for (law, state) in &anchor_quotes {
            work.charge(1)?;
            let review = state.rate.review()
                .filter(|review| anchor_law.as_ref().is_some_and(|shared| Arc::ptr_eq(&review.law, shared)));
            let side = match (state.reference_action.as_ref(), review) {
                (Some(quote), Some(review)) if law.seconds == laws[anchor][0].seconds => {
                    let rows = if quote.side > 0 { &mut bid_rows } else { &mut ask_rows };
                    rows.resize(review.row_ends.len(), false);
                    let mut start = 0;
                    for (row, &end) in review.row_ends.iter().enumerate() {
                        rows[row] |= review.outcomes[start..end].iter()
                            .any(|outcome| outcome.probability.upper > 0.0 && outcome.signed_fill_lots != (0, 0));
                        start = end;
                    }
                    quote.side
                }
                _ => 0,
            };
            sides.push(side);
        }
        let pairs_enabled = !bid_rows.is_empty() && !ask_rows.is_empty()
            && bid_rows.iter().zip(&ask_rows).all(|(&bid, &ask)| !(bid && ask));
        if !pairs_enabled && !bid_rows.is_empty() && !ask_rows.is_empty() {
            eprintln!("inventory SMDP: two-sided quotes refused, a public row can fill both sides");
        }
        let pair_law = |bid: usize, ask: usize| -> Option<ReviewLaw> {
            if !pairs_enabled || sides[bid] != 1 || sides[ask] != -1 {
                return None;
            }
            let (bid_law, ask_law, wait) = (&anchor_quotes[bid].0, &anchor_quotes[ask].0, &laws[anchor][0]);
            let mut successors: BTreeMap<usize, f64> = BTreeMap::new();
            for (law, sign) in [(bid_law, 1.0), (ask_law, 1.0), (wait, -1.0)] {
                for &(target, probability) in &law.successors {
                    if target != anchor {
                        *successors.entry(target).or_insert(0.0) += sign * probability;
                    }
                }
            }
            if successors.values().any(|&probability| probability < 0.0) {
                return None;
            }
            let moved: f64 = successors.values().sum();
            successors.insert(anchor, (1.0 - moved).max(0.0));
            let law = ReviewLaw {
                reward: bid_law.reward + ask_law.reward - wait.reward,
                seconds: bid_law.seconds,
                successors: successors.into_iter().filter(|&(_, probability)| probability > 0.0).collect(),
                reward_per_lot: bid_law.reward_per_lot + ask_law.reward_per_lot - wait.reward_per_lot,
            };
            law.validate(count).ok().map(|()| law)
        };
        let decode = |choice: usize| ((choice - 2 - quotes) / quotes, (choice - 2 - quotes) % quotes);
        let translate = |law: &ReviewLaw, at: usize| ReviewLaw {
            reward: law.reward + law.seconds * holding[at] + law.reward_per_lot * lots[at],
            seconds: law.seconds,
            successors: law.successors.iter().filter(|(_, p)| *p != 0.0)
                .map(|&(target, p)| (target + at - anchor, p)).collect(),
            reward_per_lot: law.reward_per_lot,
        };
        let law_of = |at: usize, choice: usize| -> ReviewLaw {
            match choice {
                0 | 1 => laws[at][choice].clone(),
                k if k < 2 + quotes => translate(&anchor_quotes[k - 2].0, at),
                k => {
                    let (bid, ask) = decode(k);
                    // Pairs are chosen only when their law exists.
                    pair_law(bid, ask).map_or_else(|| laws[at][0].clone(), |law| translate(&law, at))
                }
            }
        };
        // R + P b − g τ of a pair at `at`: both legs' translated scores less
        // waiting's, on reviews of one mean duration.
        let pair_score = |bid: usize, ask: usize, at: usize, solution: &super::smdp::Solution| -> Option<f64> {
            if laws[at][0].seconds != anchor_quotes[bid].0.seconds {
                return None;
            }
            pair_law(bid, ask)?;
            Some(translated_score(bid, at, solution)? + translated_score(ask, at, solution)?
                - laws[at][0].score(solution))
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
                    k if k < 2 + quotes => translated_score(k - 2, at, &solution),
                    k => {
                        let (bid, ask) = decode(k);
                        pair_score(bid, ask, at, &solution)
                    }
                };
                let incumbent = score(policy[at]).ok_or("SMDP incumbent left the lattice")?;
                let (mut best, mut value) = (policy[at], incumbent);
                // The best pair is the best bid with the best ask: the pair
                // score separates into its legs' advantages over waiting.
                let mut best_leg: [Option<(f64, usize)>; 2] = [None, None];
                for choice in 0..quotes + 2 {
                    let Some(candidate) = score(choice) else { continue };
                    if candidate > value {
                        (best, value) = (choice, candidate);
                    }
                    if choice >= 2 && pairs_enabled && sides[choice - 2] != 0 {
                        let leg = &mut best_leg[usize::from(sides[choice - 2] < 0)];
                        if leg.is_none_or(|(score, _)| candidate > score) {
                            *leg = Some((candidate, choice - 2));
                        }
                    }
                }
                if let [Some((_, bid)), Some((_, ask))] = best_leg
                    && let Some(candidate) = pair_score(bid, ask, at, &solution)
                    && candidate > value
                {
                    (best, value) = (2 + quotes + bid * quotes + ask, candidate);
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
        let chosen_pairs = policy.iter().filter(|&&choice| choice >= 2 + quotes).count();
        let exits = (0..count).filter(|&at| at != anchor && policy[at] == 1).count();
        eprintln!("inventory SMDP: {} anchor quotes refused {refused} {first_refusal:?}, {rounds} rounds, gain {:.6}/s residual {:.3e}, quotes {chosen_quotes} (pairs {chosen_pairs}) exits {exits}, bias at 0 ±1 {:?}, {} ms",
            anchor_quotes.len(), solution.gain, solution.residual,
            [anchor.checked_sub(1), Some(anchor), Some(anchor + 1).filter(|&at| at < count)].map(|at| at.map(|at| solution.bias[at])),
            started.elapsed().as_millis());
        // Materialize the chosen quotes on their own states, nearest the
        // anchor first, within half of the time then left. A state that is
        // not reached, or whose quote cannot be valued there, keeps waiting.
        let mut possibly_positive = vec![false; count];
        let mut replaced: Vec<Option<InventoryState>> = Vec::new();
        replaced.resize_with(count, || None);
        let mut published_laws: Vec<Option<ReviewLaw>> = vec![None; count];
        let materialize_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut order: Vec<usize> = (0..count).filter(|&at| policy[at] >= 2).collect();
        order.sort_by_key(|&at| self.states[at].lots.unsigned_abs());
        let (mut materialized, mut failed, mut first_failure) = (0usize, 0usize, None::<String>);
        for at in order {
            if materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                break;
            }
            let legs = if policy[at] < 2 + quotes {
                vec![policy[at] - 2]
            } else {
                let (bid, ask) = decode(policy[at]);
                vec![bid, ask]
            };
            let mut completes = Vec::with_capacity(legs.len());
            for k in legs {
                let mut action = anchor_quotes[k].1.clone();
                action.lots = self.states[at].lots;
                action.disposal = self.states[at].disposal.clone();
                match scan(&self.states[at], Some(&action), 0, work) {
                    Ok((mut rows, None)) if rows.len() == 1 => {
                        let mut complete = rows.pop().ok_or("selected reference reward is missing")?;
                        if complete.lots != action.lots || complete.disposal != action.disposal {
                            return Err("materialized reference changes the selected transition".into());
                        }
                        complete.reference_action = action.reference_action;
                        completes.push(complete);
                    }
                    Ok(_) => {
                        first_failure.get_or_insert_with(|| "selected reference did not materialize on its source cut".into());
                        break;
                    }
                    Err(reason) => {
                        first_failure.get_or_insert(reason);
                        break;
                    }
                }
            }
            let complete = match completes.len() {
                _ if completes.len() != if policy[at] < 2 + quotes { 1 } else { 2 } => None,
                1 => completes.pop(),
                _ => {
                    let lattice = self.states[0].lots..=self.states[count - 1].lots;
                    match InventoryState::paired(&completes[0], &completes[1], &self.states[at], &lattice, work) {
                        Ok(pair) => Some(pair),
                        Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
                        Err(reason) => {
                            first_failure.get_or_insert(reason);
                            None
                        }
                    }
                }
            };
            let Some(mut complete) = complete else {
                failed += 1;
                continue;
            };
            // The published action is valued by its own law at its own state.
            let law = match complete.point_review_law(constraints, &index) {
                Ok(law) => law,
                Err(reason) => {
                    failed += 1;
                    first_failure.get_or_insert(reason);
                    continue;
                }
            };
            if let Some(quote) = &mut complete.reference_action {
                quote.inventory_lots = complete.lots;
                quote.ranking_margin_per_second = None;
            }
            materialized += 1;
            published_laws[at] = Some(law);
            let waiting = std::mem::replace(&mut self.states[at], complete);
            replaced[at] = Some(waiting);
        }
        eprintln!("inventory SMDP materialized {materialized}/{chosen_quotes}, failed {failed} {first_failure:?}, {} ms",
            started.elapsed().as_millis());
        // Re-evaluate the policy actually published (#485): materialized
        // quotes, Wait where a chosen quote did not materialize, and exit
        // where the improvement chose it as the average-reward closure.
        {
            let average: Vec<&ReviewLaw> = (0..count).map(|at| match &published_laws[at] {
                Some(law) => law,
                None if policy[at] == 1 => &laws[at][1],
                None => &laws[at][0],
            }).collect();
            match super::smdp::evaluate(&average, anchor) {
                Ok(published) => eprintln!("inventory SMDP published policy: gain {:.6}/s (improved {:.6}/s) residual {:.3e}",
                    published.gain, solution.gain, published.residual),
                Err(reason) => eprintln!("inventory SMDP published policy has no average-reward evaluation: {reason}"),
            }
        }
        // Finite-calendar values of the published policy. The frozen policy
        // executes no exit, so every state without a quote waits through to
        // its terminal disposal. A quote whose advantage over waiting at the
        // current clock is not positive under these values goes back to
        // Wait, and the published policy is evaluated again.
        let now = remaining.upper;
        let advantage_of = |law: &ReviewLaw, at: usize, values: &[f64]| -> f64 {
            let moved: f64 = law.successors.iter().map(|&(target, probability)| probability * (values[target] - values[at])).sum();
            (law.reward + moved) / law.seconds
        };
        let mut values = loop {
            let published: Vec<&ReviewLaw> = (0..count)
                .map(|at| published_laws[at].as_ref().unwrap_or(&laws[at][0])).collect();
            let (values, at_now) = self.finite_horizon_values(horizon, now, &published, constraints, work)?;
            let mut reverted = 0usize;
            for at in 0..count {
                let Some(law) = &published_laws[at] else { continue };
                let advantage = advantage_of(law, at, &at_now) - advantage_of(&laws[at][0], at, &at_now);
                if advantage > 0.0 {
                    if let Some(quote) = &mut self.states[at].reference_action {
                        quote.improvement_per_second = Interval::point(advantage);
                    }
                    possibly_positive[at] = true;
                    continue;
                }
                let waiting = replaced[at].take().ok_or("reverted quote lost its waiting state")?;
                self.states[at] = waiting;
                published_laws[at] = None;
                possibly_positive[at] = false;
                reverted += 1;
            }
            if reverted == 0 {
                break values;
            }
            eprintln!("inventory SMDP: {reverted} quotes without a positive finite-horizon advantage wait instead");
        };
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
