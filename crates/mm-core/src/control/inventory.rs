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
    /// The quote's regenerative cycle at this inventory (#407 K5): what the
    /// reference valued it with. Derived from the publication's laws and
    /// held in memory only.
    #[serde(skip)]
    pub(crate) cycle: Option<Arc<super::kernel::ReferenceCycle>>,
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
        if !error.is_finite() {
            return Err("Unknown: inventory value error is not finite".into());
        }
        Ok(PointValueStrip {
            first_lots: *lots.start(), width, nodes: self.nodes[first..=last].to_vec(), scores, error,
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
}

impl PointValueStrip {
    /// Bound on |E V(q, t − τ) − `value`(q, t − E τ)| for any inventory of
    /// the strip and any random time τ inside its window.
    pub(crate) fn error(&self) -> f64 {
        self.error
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

impl InventoryState {
    /// The point law of waiting one review at this inventory (#407 K5): no
    /// working order and no command, so the successor is this inventory. The
    /// expected reward and duration are those of the review's point rows.
    /// Unknown where the review has no point law or point reward: never an
    /// enclosure center.
    pub(crate) fn wait_review_law(
        &self, index: &dyn Fn(i64) -> Option<usize>,
    ) -> Result<super::smdp::ReviewLaw> {
        let origin = index(self.lots).ok_or("SMDP state outside the lattice")?;
        let review = self.rate.review().ok_or("Unknown: the waiting state lacks its review law")?;
        let point = review.law.point.as_ref().ok_or("Unknown: the waiting review lacks its point law")?;
        let total: f64 = point.iter().map(|&(probability, _)| probability).sum();
        if !(total > 0.0) {
            return Err("Unknown: SMDP review law has no probability mass".into());
        }
        let (mut seconds, mut reward) = (0.0, 0.0);
        let mut start = 0;
        for (row, &end) in review.row_ends.iter().enumerate() {
            let outcomes = &review.outcomes[start..end];
            start = end;
            let probability = point[row].0 / total;
            if probability == 0.0 { continue; }
            seconds += probability * point[row].1;
            let [outcome] = outcomes else {
                return Err("waiting review row lacks its single outcome".into());
            };
            let Some(&[(_, 0, value, _)]) = outcome.point_branches.as_deref() else {
                return Err("Unknown: the waiting review lacks its point reward".into());
            };
            reward += probability * value;
        }
        if !(seconds > 0.0) {
            return Err("Unknown: SMDP review has no positive expected duration".into());
        }
        Ok(super::smdp::ReviewLaw { reward, seconds, successors: vec![(origin, 1.0)] })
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
    /// no ratio of increments is used. If the time budget ends
    /// first, the same extension is published with its error, the bound
    /// just described, which the live decision's winner has to clear. In
    /// that regime V is affine in time, and action differences inside a
    /// closed class do not depend on the sojourn law at all (the limit of a
    /// semi-Markov value differs from g v + b by a class constant).
    ///
    /// Publishes nodes, points and bands: a point holds V(q, t) in `profit`
    /// (the disposal itself at t = 0); a band is the hull of its two points
    /// widened by the bound on V's distance from their chord inside the
    /// segment (the largest second difference of x there, and the extension
    /// error). Also returns V and ∂V/∂t at `now` seconds left, a node.
    #[allow(clippy::too_many_arguments)]
    fn finite_horizon_values(
        &self, horizon: f64, now: f64, window: f64, laws: &[&super::smdp::ReviewLaw], solution: &super::smdp::Solution,
        constraints: &OperatingConstraints, work: &mut dyn SolverWork,
    ) -> Result<(InventoryValues, Vec<f64>, Vec<f64>)> {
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
        let deadline = work.time_left().map(|left| std::time::Instant::now() + left / 2);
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
        reserve_solver_items::<ValueVector>(work, count.saturating_mul(2 * targets.len() + 2))?;
        reserve_solver_items::<f64>(work, count.saturating_mul(8 + targets.len()))?;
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
        let mut nodes = vec![0.0];
        let mut points = vec![disposal];
        let mut bands: Vec<Vec<ValueVector>> = Vec::with_capacity(targets.len());
        // Publish `value` at `time`; `error` bounds V's distance from the
        // chord of the two points inside the segment that ends here.
        let mut publish = |time: f64, value: &[f64], error: f64| -> Result<()> {
            let left = points.last().ok_or("finite-horizon publication lost its last node")?;
            let right = scored(value);
            let band = left.iter().zip(&right).map(|(left, right)| {
                let mut vector = left.hull(right)?;
                vector.profit = Interval::new(vector.profit.lower - error, vector.profit.upper + error)?;
                Ok(vector)
            }).collect::<Result<Vec<_>>>()?;
            bands.push(band);
            points.push(right);
            nodes.push(time);
            Ok(())
        };
        let (mut steps, mut unresolved, mut extended) = (0u64, 0.0_f64, 0usize);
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
            // The largest second difference of x since the last node's mean step.
            let (mut n, mut curvature, mut last_node_step) = (0u64, 0.0_f64, 0.0_f64);
            let mut increment: Option<Vec<f64>> = None;
            let mut segment_end: Option<(Vec<f64>, f64)> = None;
            if fastest == 0.0 {
                // No inventory moves: the value is the segment's start plus
                // the flow, exactly, at every published time.
                for node in pending.drain(..).rev() {
                    let at_node: Vec<f64> = (0..count).map(|at| value[at] + flows[at] * (node.time - start)).collect();
                    if node.time == end {
                        segment_end = Some((at_node, 0.0));
                    } else {
                        publish(node.time, &at_node, 0.0)?;
                    }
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
                    let at_node: Vec<f64> = node.sum.iter().map(|sum| sum / node.total).collect();
                    let error = node.error.ok_or("calendar node finished before its mean step")?;
                    unresolved = unresolved.max(error);
                    if node.time == end {
                        segment_end = Some((at_node, error));
                    } else {
                        publish(node.time, &at_node, error)?;
                    }
                }
                if pending.is_empty() && active.is_empty() {
                    break;
                }
                // With nothing being summed: has the recursion reached its
                // affine regime, or the budget its end? Tested at doubling
                // step counts.
                let out_of_time = deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
                if active.is_empty() && (out_of_time || n.is_power_of_two()) {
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
                    let error = range + distance;
                    // Below binary64 precision of the values themselves the
                    // recursion cannot resolve more.
                    let scale = value.iter().fold(0.0_f64, |scale, value| scale.max(value.abs()));
                    if error <= tolerance.max(f64::EPSILON * scale) || out_of_time {
                        // Every later value is (n/Λ) g + b + δ_∞ within `error`.
                        for node in pending.drain(..).rev() {
                            let elapsed = node.time - start;
                            let at_node: Vec<f64> = (0..count)
                                .map(|at| elapsed * solution.gain[at] + solution.bias[at] + limit[at]).collect();
                            // The bend lies in the steps before n; past n the
                            // values are affine within `error`.
                            let span = (n as f64 - last_node_step).max(0.0);
                            let node_error = error + curvature * span * span / 2.0;
                            (curvature, last_node_step) = (0.0, n as f64);
                            unresolved = unresolved.max(node_error);
                            extended += 1;
                            if node.time == end {
                                segment_end = Some((at_node, node_error));
                            } else {
                                publish(node.time, &at_node, node_error)?;
                            }
                        }
                        break;
                    }
                }
                work.charge(entries)?;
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
            let (at_end, end_error) = segment_end.ok_or("finite-horizon segment lost its end")?;
            value = at_end;
            // The boundary itself is after any settlement there.
            for cash in self.funding.iter().filter(|cash| cash.remaining_seconds == end) {
                for (value, &payment) in value.iter_mut().zip(&cash.cash_by_state) {
                    *value += point_of(payment);
                }
            }
            publish(end, &value, end_error)?;
            start = end;
        }
        eprintln!("inventory SMDP finite horizon: {} nodes ({extended} by the affine regime), uniformization rate {fastest:.4}/s, {steps} steps over {horizon:.0}s, chord/extension error {unresolved:.3e} (tolerance {tolerance:.3e})",
            nodes.len());
        let at = nodes.iter().position(|&time| time == now).filter(|&at| at > 0)
            .ok_or("finite-horizon publication lacks the current node")?;
        let profit = |node: usize, state: usize| points[node][state].profit.midpoint();
        let at_now: Vec<f64> = (0..count).map(|state| profit(at, state)).collect();
        let slope: Vec<f64> = (0..count)
            .map(|state| (profit(at, state) - profit(at - 1, state)) / (nodes[at] - nodes[at - 1])).collect();
        let values = InventoryValues { horizon, lots: self.states.iter().map(|state| state.lots).collect(), nodes, points, bands };
        Ok((values, at_now, slope))
    }

    /// Reference policy improvement and its published values (#407 K5/K6).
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
        let waits = self.states.iter().map(|state| state.wait_review_law(&index)).collect::<Result<Vec<ReviewLaw>>>()?;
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
        // inventory, within half of the time left; `cycle_law` places them at
        // every state, and a chosen quote is valued again at its own state.
        let scan_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut quotes: Vec<(std::sync::Arc<ReferenceCycle>, InventoryState)> = Vec::new();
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
                match choice.reference_action.as_ref().and_then(|quote| quote.cycle.clone()) {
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
                    let (cycle, state) = &quotes[k];
                    let quote = state.reference_action.as_ref().map(|quote| (quote.side, quote.price_ticks, quote.lots));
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
        let solve_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut policy: Vec<Option<usize>> = vec![None; count];
        let mut solution = evaluate_policy(&policy)?;
        let (mut rounds, mut stopped) = (0usize, "no state improves");
        loop {
            if rounds >= count {
                stopped = "round budget";
                break;
            }
            if solve_end.is_some_and(|end| std::time::Instant::now() >= end) {
                stopped = "time budget";
                break;
            }
            rounds += 1;
            let gain_scale = solution.gain.iter().fold(0.0_f64, |scale, gain| scale.max(gain.abs()));
            let gain_tolerance = solution.gain_residual + f64::EPSILON * gain_scale;
            let tolerance = solution.residual;
            // (P_a g, R_a + P_a b − g_i τ_a) of an action at state `at`.
            let totals = |law: &ReviewLaw, at: usize| (law.expected_gain(&solution), law.score(at, &solution));
            let mut next = policy.clone();
            for at in 0..count {
                work.charge(quotes.len() + 1)?;
                let incumbent = totals(&law_of(at, policy[at])?, at);
                let mut best = (policy[at], incumbent);
                let candidates = std::iter::once((None, Some(waits[at].clone())))
                    .chain(quotes.iter().enumerate().map(|(k, (cycle, _))| (Some(k), cycle_law(cycle, at))));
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
                }
                // The step has no evaluation: the last evaluated policy stays.
                Err(reason) => {
                    eprintln!("inventory SMDP: improvement step not evaluated: {reason}");
                    stopped = "an improvement step had no evaluation";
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
        // inventory first, within half of the time then left. A state that
        // is not reached, or whose quote has no cycle there, waits.
        let mut possibly_positive = vec![false; count];
        let mut replaced: Vec<Option<InventoryState>> = Vec::new();
        replaced.resize_with(count, || None);
        let mut published_laws: Vec<Option<ReviewLaw>> = vec![None; count];
        let materialize_end = work.time_left().map(|left| std::time::Instant::now() + left / 2);
        let mut order: Vec<usize> = (0..count).filter(|&at| policy[at].is_some()).collect();
        order.sort_by_key(|&at| self.states[at].lots.unsigned_abs());
        let (mut materialized, mut failed, mut first_failure) = (0usize, 0usize, None::<String>);
        let mut window = waits.iter().map(|wait| wait.seconds).fold(0.0, f64::max);
        for at in order {
            if materialize_end.is_some_and(|end| std::time::Instant::now() >= end) {
                first_failure.get_or_insert_with(|| "materialization time budget".into());
                break;
            }
            let Some(k) = policy[at] else { continue };
            let mut action = quotes[k].1.clone();
            action.lots = self.states[at].lots;
            action.disposal = self.states[at].disposal.clone();
            let complete = match scan(&self.states[at], Some(&action), 0, work) {
                Ok((mut rows, None)) if rows.len() == 1 => rows.pop(),
                Ok(_) => {
                    first_failure.get_or_insert_with(|| "selected reference did not materialize on its source cut".into());
                    None
                }
                Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
                Err(reason) => {
                    first_failure.get_or_insert(reason);
                    None
                }
            };
            // The published action is valued by its own cycle at its own state.
            let valued = complete.and_then(|complete| {
                let cycle = complete.reference_action.as_ref()?.cycle.clone()?;
                let law = cycle_law(&cycle, at)?;
                Some((complete, cycle, law))
            });
            let Some((mut complete, cycle, law)) = valued else {
                failed += 1;
                continue;
            };
            if complete.lots != action.lots || complete.disposal != action.disposal {
                return Err("materialized reference changes the selected transition".into());
            }
            if let Some(quote) = &mut complete.reference_action {
                quote.inventory_lots = complete.lots;
                quote.ranking_margin_per_second = None;
            }
            window = window.max(cycle.window_seconds);
            materialized += 1;
            published_laws[at] = Some(law);
            let waiting = std::mem::replace(&mut self.states[at], complete);
            replaced[at] = Some(waiting);
        }
        eprintln!("inventory SMDP materialized {materialized}/{chosen_quotes}, failed {failed} {first_failure:?}, {} ms",
            started.elapsed().as_millis());
        // Finite-calendar values of the policy actually published, with its
        // own gain and bias as the long-run reference. A quote whose total
        // advantage over waiting at the current clock is not positive under
        // these values goes back to Wait, and the published policy is
        // evaluated again: the published policy and its values are one.
        let now = remaining.upper;
        let mut values = loop {
            let published: Vec<&ReviewLaw> = (0..count)
                .map(|at| published_laws[at].as_ref().unwrap_or(&waits[at])).collect();
            let reference = super::smdp::evaluate(&published, anchor)?;
            eprintln!("inventory SMDP published policy: {} closed classes, gain at 0 {:.6}/s (improved {:.6}/s), residual {:.3e}",
                reference.anchors.len(), reference.gain[anchor], solution.gain[anchor], reference.residual);
            let (values, at_now, slope) = self.finite_horizon_values(horizon, now, window, &published, &reference, constraints, work)?;
            // r_a + Σ P_a [V(now) − τ_a ∂V/∂t] − V(now): the action's total
            // over its own duration against the same values.
            let total = |law: &ReviewLaw, at: usize| -> f64 {
                law.reward - at_now[at]
                    + law.successors.iter().map(|&(target, probability)| probability * (at_now[target] - slope[target] * law.seconds)).sum::<f64>()
            };
            let mut reverted = 0usize;
            for at in 0..count {
                let Some(law) = &published_laws[at] else { continue };
                let advantage = total(law, at) - total(&waits[at], at);
                if advantage > 0.0 {
                    if let Some(quote) = &mut self.states[at].reference_action {
                        quote.improvement_per_second = Interval::point(advantage / law.seconds);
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
