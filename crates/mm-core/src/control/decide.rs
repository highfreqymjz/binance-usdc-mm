use super::interval::Interval;
use super::select::ScanEvidence;
use super::inventory::SolverWork;
use super::select::{Candidate, CandidateKind, ControlInputs, JointLeg};
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// One outward-rounded interval, shared by admission, ranking and recording.
    pub score: Interval,
}
/// What became of one side's passive prices in the enumeration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideCoverage {
    /// Passive prices with a law in the legal domain.
    pub prices: u32,
    /// Prices with no legal size (venue minimum, mandate capacity or
    /// inventory room).
    pub no_legal_quantity: u32,
    /// Prices with at least one fully valued proposal.
    pub valued: u32,
    /// Prices with no supported size proposal.
    pub uncovered: u32,
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub candidates: Vec<[i64; 5]>,
    pub reference_lots: i64,
    pub matched_rows: usize,
    pub pair_nonpositive_leg: u64,
    pub pair_positive_blocked: u64,
    pub pair_crossed: u64,
    pub terminal_unavailable: u64,
    pub score_unavailable: u64,
    pub legal_refused: u64,
    pub positive_gain: u64,
    pub no_service: u64,
    pub mandate_refused: u64,
    pub unsafe_pair: u64,
    pub nonpositive_gain: u64,
    pub uncertain_gain: u64,
    // Signed utility differences in trillionths, never used for selection.
    pub best_rejected_pico: Option<[i64; 2]>,
    pub rejected_index: Option<usize>,
    pub rejected_opening_nano: Option<[i64; 5]>,
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused at the cut.
    pub refused: u64,
    pub quota_refused: u64,
    /// Bid (0) and ask (1), as every side index of the decision.
    pub sides: [SideCoverage; 2],
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// The baseline first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index of the first certified positive plan, or None to keep the baseline.
    pub choice: Option<usize>,
    pub diagnostics: Option<super::select::QuoteDiagnostics>,
    /// The resource that ended the enumeration before every plan was
    /// visited: the plans valued before it keep their B.
    pub stopped_positive: bool,
    pub coverage: Coverage,
    /// Aggregates over every plan valued or omitted, retained or not
    /// (a streaming selection keeps only the baseline and the current
    /// best in `valued` and the first omission of each kind in `omitted`).
    pub valued_count: usize,
    pub omitted_count: usize,
    /// The largest A + ε of a valued plan other than the baseline and the
    /// choice: the winner's ranking is unproven when it reaches B*.
    pub runner_up_upper: f64,
    /// Some plan with A + ε > 0 ≥ B (numerically unresolved), and per side
    /// such a plan posting on it (ask, bid in reporting order).
    pub numerical_unresolved: bool,
    pub numerical_unresolved_posts: [bool; 2],
    pub model_unidentified: bool,
}
// Request windows are immutable during selection. Cache only the capacity
// of each operation, never a reservation or an authorization to dispatch.
fn quota_admits(
    cut: &ControlInputs<'_>,
    plan: &Plan,
    capacity: &mut [Option<u64>; 3],
) -> Result<bool> {
    use super::model::CommandOperation;
    let mut counts = [0u64; 3];
    for command in &plan.commands {
        let (i, operation) = match &command.action {
            Action::Post { .. } => (0, CommandOperation::Post),
            Action::Cancel { .. } => (1, CommandOperation::Cancel),
            Action::Amend { .. } => (2, CommandOperation::Amend),
            Action::Reduce { .. } => return Ok(false),
        };
        let limit = match capacity[i] {
            Some(n) => n,
            None => {
                let n = cut.admitted(operation)?;
                capacity[i] = Some(n);
                n
            }
        };
        counts[i] += 1;
        if counts[i] > limit {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the mandate permits a plan's commands: the Amend and Cancel
/// permissions (no economic Reduce). Sizes and capacities are the
/// enumeration's (`cut_domain`); the engine's quote gate checks the rest
/// through `legal`.
fn mandate_permits(cut: &ControlInputs<'_>, plan: &Plan) -> bool {
    plan.commands.iter().all(|command| match &command.action {
        Action::Post { .. } => true,
        Action::Amend { .. } => cut.amend_allowed,
        Action::Cancel { .. } => cut.cancel_allowed,
        Action::Reduce { .. } => false,
    })
}

pub(crate) const POSITIVE_END: &str = "Anytime: positive lower bound, global ranking incomplete";
/// Use the same outward endpoints for scheduling, selection and the WAL.
pub(super) fn score_interval(center: f64, radius: f64) -> Result<Interval> {
    Interval::point(center).add(Interval::new(-radius, radius)?)
}

use super::{
    model::Model,
    reward::MakerFee,
    select::{
        ForecastChange, FillForecastMoments, FillForecastOutcome, JointFillForecast,
    },
    surface::{Action as Move, BookCut, Economics, GRID, KeepValue, Leg, Query, Score, Surface},
};
fn median_answer(points: &[super::model::ConfirmationLatencyPoint]) -> Option<f64> {
    let total = points.last()?.point;
    if !total.is_finite() || total <= 0. { return None; }
    points.iter().find(|p| p.point >= total * 0.5)
        .map(|p| p.seconds).filter(|seconds| seconds.is_finite() && *seconds > 0.)
}

pub(crate) fn timing(model: &Model) -> Result<(u64, u64, u64)> {
    observed_timing(model, &mut [false; 3])
}

fn observed_timing(model: &Model, missing: &mut [bool; 3]) -> Result<(u64, u64, u64)> {
    // Share the same median observations with operation eligibility.
    let law = model.execution.confirmation_latency.as_ref();
    let medians: [Option<f64>; 3] = std::array::from_fn(|i| {
        law.and_then(|clock| median_answer(&clock.answered[i]))
    });
    *missing = medians.map(|v| v.is_none());
    if law.is_none() {
        return Err("Unknown: no latency observations".into());
    }
    let lag = medians.into_iter().flatten().reduce(f64::max)
        .ok_or("Unknown: no command times")?;
    let (beta, slow) = model
        .market
        .parameters
        .beta
        .iter()
        .map(|&v| (v, v))
        .reduce(|(fast, slow), (v, _)| (fast.max(v), slow.min(v)))
        .ok_or("Unknown: no memory rate")?;
    let bucket = |seconds: f64| {
        ((seconds * 1e9).ceil() as u64)
            .checked_next_power_of_two()
            .ok_or("time bucket overflow")
    };
    let l = bucket(lag)?;
    let h = bucket((std::f64::consts::LN_2 / beta).max(2. * lag))?;
    let release = bucket((std::f64::consts::LN_2 / slow).max(2. * lag))?;
    if h <= l || h.checked_add(release).is_none() {
        return Err("Unknown: latency support".into());
    }
    Ok((h, l, release))
}
fn pressure(m: &Model, memory: &[Vec<f64>], features: &[f64]) -> Result<(f64, [f64; 12])> {
    use crate::joint::hawkes::EventKind::*;
    let params = &m.market.parameters;
    let rates = super::condition::intensities(params, memory, features)?;
    let mut imbalance = 0.;
    let mut flow = 0.;
    let mut channels = [0.; 12];
    for (channel, r) in params.channels.iter().zip(rates) {
        let index = match channel.kind {
            ConsumeBid => 0,
            ConsumeAsk => 1,
            AddBid => 2,
            AddAsk => 3,
            RemoveBid => 4,
            RemoveAsk => 5,
            ReferenceUp => 6,
            ReferenceDown => 7,
            MarkUp => 8,
            MarkDown => 9,
        };
        channels[index] += r;
        let amount = r * channel.mark_scale;
        if index < 2 {
            channels[10 + index] += amount
        }
        let direction = match channel.kind {
            ConsumeBid | RemoveBid | AddAsk | ReferenceDown | MarkDown => -1.,
            ConsumeAsk | RemoveAsk | AddBid | ReferenceUp | MarkUp => 1.,
        };
        imbalance += direction * amount;
        flow += amount;
    }
    let value = imbalance / flow.max(f64::EPSILON);
    if !value.is_finite() {
        return Err("Unknown: nonfinite channel pressure".into());
    }
    if channels.iter().any(|v| !v.is_finite() || *v < 0.) {
        return Err("Unknown: channel rate".into());
    }
    Ok((value, channels.map(f64::ln_1p)))
}
pub(crate) fn observation(
    book: &crate::facts::Book,
    at: u64,
    m: &Model,
    memory: &[Vec<f64>],
    features: &[f64],
    own: &std::collections::BTreeMap<(i64, i64), i128>,
) -> Result<BookCut> {
    let (pressure, channels) = pressure(m, memory, features)?;
    let mut b = BookCut {
        at,
        pressure,
        channels,
        ..Default::default()
    };
    for s in 0..2 {
        let mut index = 0;
        let mut add = |(&price, &size): (&i64, &i64)| -> Result<bool> {
            if price % book.units.tick != 0 || size % book.units.lot != 0 {
                return Err("Unknown: depth off contract lattice".into());
            }
            let q = i128::from(size)
                - own
                    .get(&(if s == 0 { 1 } else { -1 }, price))
                    .copied()
                    .unwrap_or(0);
            if q > 0 {
                b.levels[s][index] = (
                    price / book.units.tick,
                    i64::try_from(q).map_err(|_| "level overflow")? / book.units.lot,
                );
                index += 1
            }
            Ok(index == super::surface::DEPTH)
        };
        if s == 0 {
            for v in book.bids.iter().rev() {
                if add(v)? {
                    break;
                }
            }
        } else {
            for v in book.asks.iter() {
                if add(v)? {
                    break;
                }
            }
        }
        (b.price[s], b.depth[s]) = b.levels[s][0];
        if b.depth[s] <= 0 {
            return Err("Unknown: no external depth".into());
        }
    }
    let depth = b
        .levels
        .map(|side| side.iter().map(|(_, q)| *q as f64).sum::<f64>());
    b.imbalance = (depth[0] - depth[1]) / (depth[0] + depth[1]);
    Ok(b)
}
struct Cut<'a> {
    horizon: u64,
    lag: u64,
    timed: [bool; 3],
    outcomes: [(Option<f64>, Option<f64>); 3],
    tilt: [f64; 2],
    post_shift: [f64; 2],
    q: Query<'a>,
    e: Economics,
    old: [Option<Leg>; 2],
    queue: [Vec<(i64, f64)>; 2],
    baseline: Option<Vec<KeepValue>>,
    branches: BranchValues,
}
fn prepare<'a>(
    surface: &'a Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    maker: MakerFee,
    taker: Option<MakerFee>,
    fee_until_ns: Option<u64>,
    work: &mut dyn SolverWork,
    evidence: &mut ScanEvidence,
) -> Result<Cut<'a>> {
    let clock = m.execution.confirmation_latency.as_ref();
    for i in 0..3 {
        evidence.outcome_missing[i] = clock.is_none_or(|law| {
            law.basis[i].rejection_share.is_none() || (i == 2 && law.basis[i].termination_share.is_none())
        });
        if let Some(law) = clock {
            evidence.channel_samples[i] = law.basis[i].channel_samples;
            evidence.own_samples[i] = law.basis[i].own_samples;
        }
    }
    let (h, l, release) = observed_timing(m, &mut evidence.timing_missing)?;
    if c.official_mark.price_atoms <= 0
        || c.official_mark.receive_ns > c.now_ns
        || c.isolated_basis.is_some_and(|[lo, hi]| lo > hi)
    {
        return Err("Unknown: accounting boundary".into());
    }
    // A native top may only narrow public support when its update
    // follows a continuous depth cut. Final Maker checks still require
    // the independently validated depth and execution evidence.
    if let Some(reason) = c.depth_refusal {
        return Err(reason.into());
    }
    let top = c.economic_bbo.ok_or("Unknown: depth has no current consistent ticker")?;
    let end = c.now_ns.checked_add(h).and_then(|t| t.checked_add(release))
        .ok_or("Unknown: execution horizon overflows clock")?;
    if end >= c.earliest_funding_ns {
        return Err("Unknown: execution crosses funding settlement".into());
    }
    if end >= c.funding_review_limit_ns {
        return Err("Unknown: execution exceeds exchange clock proof".into());
    }
    if fee_until_ns.is_some_and(|until| end >= until) {
        return Err("Unknown: fee schedule changes within execution horizon".into());
    }
    let mut b = surface.current();
    (b.pressure, b.channels) = pressure(
        m,
        &c.memory_h,
        c.features.as_deref().ok_or("Unknown: features")?,
    )?;
    if b.at == 0 {
        return Err("Unknown: surface lacks active depth cut".into());
    }
    if b.at != c.book.receive_ns {
        return Err("Unknown: surface depth timestamp mismatch".into());
    }
    if b.price != [c.touch.bid_ticks, c.touch.ask_ticks] {
        return Err("Unknown: surface depth price mismatch".into());
    }
    if !c.aligned_depth {
        // Keep Flow and multi-level imbalance at their observation watermarks.
        // Replace executable prices and sizes atomically. Never carry stale
        // deep capacity into the initial inventory sweep.
        for (s, (price, size)) in [(top.bid, top.bid_quantity), (top.ask, top.ask_quantity)]
            .into_iter().enumerate()
        {
            if c.tick_atoms <= 0 || c.lot_atoms <= 0 || price <= 0 || size <= 0
                || price % c.tick_atoms != 0 || size % c.lot_atoms != 0
            {
                return Err("Unknown: native touch off contract lattice".into());
            }
            let ticks = price / c.tick_atoms;
            let external = c.orders.iter().filter(|o| o.resting && usize::from(o.side < 0) == s
                && o.price_ticks == ticks && o.remaining_lots > 0)
                .try_fold(size / c.lot_atoms, |lots, o| lots.checked_sub(o.remaining_lots))
                .filter(|&lots| lots > 0).ok_or("Unknown: no external quantity at native touch")?;
            b.price[s] = ticks;
            b.depth[s] = external;
            b.levels[s].fill((0, 0));
            // A native observation can condition the path distribution
            // without proving that this quantity is still executable.
            // The starting sweep reads levels, never the conditioning size.
            if c.aligned_touch[s] {
                b.levels[s][0] = (ticks, external);
            }
        }
    }
    let mut exclusions = [0; 4];
    let window = surface.window(b, h, l, release, &mut exclusions);
    evidence.match_excluded = exclusions.map(|count| count as u64);
    // One matched path is evidence of coverage even when variance
    // cannot be estimated. Weighted support is reported separately.
    evidence.matched = surface.len().saturating_sub(exclusions.iter().sum()) as u64;
    let mut q = window?;
    evidence.weighted_paths = q.paths() as u64;
    evidence.effective_milli = (q.effective_paths() * 1e3).round() as u64;
    evidence.max_weight_ppm = (q.max_weight() * 1e6).round() as u64;
    let e = Economics {
        wealth: c.economic_wealth.ok_or("Unknown: wealth")?.lower,
        tick: c.money_per_lot_tick,
        inventory: c.inventory_lots,
    };
    let mut old = [None; 2];
    let mut queue = [vec![(0, 1.)], vec![(0, 1.)]];
    for o in c.orders.iter().filter(|o| o.remaining_lots > 0) {
        let s = usize::from(o.side < 0);
        if !o.resting || o.command_pending || o.reduce_only || old[s].is_some() {
            return Err("Unknown: unresolved existing order".into());
        }
        let k = (0..GRID)
            .find(|&k| b.px(s, k) == o.price_ticks)
            .ok_or("Unknown: working price outside evidence")?;
        if !c.aligned_depth && !(c.aligned_touch[s] && o.price_ticks == b.price[s])
            && !o.queue_track.as_ref().is_some_and(|track| track.reached)
        {
            evidence.depth_omitted[s] += 1;
            return Err("Unknown: existing FIFO lacks aligned level".into());
        }
        old[s] = Some(Leg {
            k,
            n: o.remaining_lots,
            fee: maker
                .split_lot(o.price_ticks)
                .ok_or("Unknown: maker fee")?
                .upper,
        });
        let belief = o.queue_ahead.as_ref().ok_or("Unknown: FIFO posterior")?;
        belief.validate()?;
        queue[s].clear();
        for (z, u, w) in belief.joint_atoms() {
            if u > 0 || queue[s].len() >= super::surface::SUPPORT {
                return Err("Unknown: unreported fill or FIFO workspace".into());
            }
            queue[s].push((z, w));
        }
    }
    if queue[0].len().saturating_mul(queue[1].len()) > super::surface::SUPPORT {
        return Err("Unknown: joint FIFO work limit".into());
    }
    let law = m
        .execution
        .confirmation_latency
        .as_ref()
        .ok_or("Unknown: command law")?;
    let baseline = if let Some(taker) = taker {
        q.price_fees(e, maker, taker)
            .ok_or_else(|| {
                if e.inventory != 0 { evidence.exit_uncovered += 1; }
                "Unknown: fee lattice or starting depth"
            })?;
        // Both dimensions are bounded by SUPPORT before allocation.
        let n = queue[0].len() * queue[1].len() * q.paths();
        work.reserve(n * std::mem::size_of::<KeepValue>())?;
        let mut cache = Vec::new();
        cache.try_reserve_exact(n).map_err(|_| {
            work.refuse(super::inventory::ResourceRefusal::Memory);
            "Unknown: Keep workspace"
        })?;
        cache.resize_with(n, KeepValue::new);
        Some(cache)
    } else {
        None
    };
    Ok(Cut {
        branches: BranchValues::default(),
        baseline,
        horizon: h,
        lag: l,
        timed: evidence.timing_missing.map(|missing| !missing),
        outcomes: std::array::from_fn(|i| {
            (law.basis[i].rejection_share, law.basis[i].termination_share)
        }),
        tilt: m.execution.price_residual.tilt,
        post_shift: m.execution.post_risk.shift(h),
        q,
        e,
        old,
        queue,
    })
}
type Proposal = [Option<Move>; 2];

/// A command rejection leaves the old order; an amend termination
/// leaves no order. The resulting action, not its probability or the
/// submitted plan, determines every path moment at a fixed FIFO rank.
/// One scan owns one cut, one trials count and one calibrated law.
type BranchResult = std::result::Result<Score, &'static str>;
#[derive(Default)]
struct BranchValues(Vec<(Proposal, Vec<BranchResult>)>);

impl BranchValues {
    fn slot(&mut self, action: Proposal, ranks: usize, work: &mut dyn SolverWork) -> Result<usize> {
        let index = match self.0.iter().position(|(key, _)| *key == action) {
            Some(i) => i,
            None => {
                work.reserve(ranks.checked_mul(std::mem::size_of::<BranchResult>())
                    .and_then(|bytes| bytes.checked_add(std::mem::size_of::<(Proposal, Vec<BranchResult>)>()))
                    .ok_or("Unknown: branch byte overflow")?)?;
                let mut values = Vec::new();
                if self.0.try_reserve_exact(1).is_err() || values.try_reserve_exact(ranks).is_err() {
                    work.refuse(super::inventory::ResourceRefusal::Memory);
                    return Err("Unknown: branch valuation workspace".into());
                }
                self.0.push((action, values));
                self.0.len() - 1
            }
        };
        Ok(index)
    }

    fn value(
        &mut self, index: usize, rank: usize, paths: usize,
        work: &mut dyn SolverWork, compute: impl FnOnce() -> BranchResult,
    ) -> Result<Score> {
        let values = &mut self.0[index].1;
        // Every nonzero branch visits queue pairs in the same order.
        // A depth refusal is intrinsic to the branch. Budget refusals
        // happen before the solve and must never be stored.
        if rank == values.len() {
            work.charge(paths)?;
            values.push(compute());
        } else {
            work.charge(1)?;
        }
        Ok(values[rank]?)
    }
}

#[test]
fn branch_values_share_only_the_same_outcome_and_rank() {
    let mut cache = BranchValues::default();
    let mut work = 100usize;
    let leg = Move::post(Leg { k: 0, n: 3, fee: 0. });
    let bid = cache.slot([Some(leg), None], 2, &mut work).unwrap();
    let repeated = cache.slot([Some(leg), None], 2, &mut work).unwrap();
    let ask = cache.slot([None, Some(leg)], 2, &mut work).unwrap();
    assert_eq!(bid, repeated);
    assert_ne!(bid, ask);
    let priced = || Ok(Score { gain: 2., ..Default::default() });
    assert_eq!(cache.value(bid, 0, 7, &mut work, priced).unwrap().gain, 2.);
    assert_eq!(cache.value(repeated, 0, 7, &mut work, || panic!()).unwrap().gain, 2.);
    assert!(cache.value(bid, 1, 7, &mut work, || Err("depth")).is_err());
    assert!(cache.value(repeated, 1, 7, &mut work, || panic!()).is_err());
    let mut exhausted = 0usize;
    assert!(cache.value(ask, 0, 7, &mut exhausted, priced).is_err());
    assert!(cache.value(ask, 0, 7, &mut work, priced).is_ok());
}

impl Cut<'_> {
    fn score(
        &mut self,
        a: Proposal,
        trials: usize,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, Score)> {
        let score = self.integrate(a, trials, work)?;
        Ok((score_interval(score.gain, score.error)?, score))
    }
    fn integrate(&mut self, a: Proposal, trials: usize, work: &mut dyn SolverWork) -> Result<Score> {
        // Conditional on the price path, venue command outcomes precede
        // service after the latency boundary. A rejection keeps the old order.
        let distribution = |s: usize| -> Result<[(Option<Move>, f64); 3]> {
            let Some(p) = a[s] else {
                return Ok([(None, 1.), (None, 0.), (None, 0.)]);
            };
            let i = if p.new.is_none() {
                1
            } else if self.old[s].is_some() {
                2
            } else {
                0
            };
            // The common market horizon may use any measured command clock;
            // executing an operation requires its own published clock.
            if !self.timed[i] {
                return Err("Unknown: operation has no response clock".into());
            }
            let (r, t) = self.outcomes[i];
            let reject = r.ok_or("Unknown: command rejection share")?;
            let stop = if i == 2 {
                t.ok_or("Unknown: amendment termination share")?
            } else {
                0.
            };
            Ok([
                (Some(p), (1. - reject - stop).max(0.)),
                (None, reject),
                (
                    Some(Move {
                        change: true,
                        termination: true,
                        ..Default::default()
                    }),
                    stop,
                ),
            ])
        };
        // Only rejection and termination can map distinct proposals
        // to the same effective branch. Two accepted posts are unique.
        let bids = distribution(0)?;
        let asks = distribution(1)?;
        let ranks = self.queue[0].len() * self.queue[1].len();
        // At most applied, rejected and terminated per command.
        let mut branches = [([None; 2], 0., 0., None); 3 * 3];
        let mut used = 0;
        for (bid, p) in bids {
            for (ask, r) in asks {
                if p * r <= 0. { continue; }
                let action = [bid, ask];
                // Flat Keep contributes exactly zero, without renormalizing.
                if self.baseline.is_some() && action == [None, None]
                    && self.old == [None, None] && self.e.inventory == 0
                {
                    continue;
                }
                let reusable = self.baseline.is_some() && (0..2).any(|s| match action[s] {
                    None if self.old[s].is_none() => self.outcomes[0].0.is_some_and(|r| r > 0.),
                    None => self.outcomes[1..].iter().any(|(r, _)| r.is_some_and(|x| x > 0.)),
                    Some(p) => p.new.is_none() && self.outcomes[2].1.is_some_and(|t| t > 0.),
                });
                let slot = if reusable { Some(self.branches.slot(action, ranks, work)?) } else { None };
                branches[used] = (action, p, r, slot);
                used += 1;
            }
        }
        let mut result = Score::default();
        let mut variance = 0.;
        for (i, &(z0, p0)) in self.queue[0].iter().enumerate() {
            for (j, &(z1, p1)) in self.queue[1].iter().enumerate() {
                let rank = i * self.queue[1].len() + j;
                let baseline = self.baseline.as_ref().map(|cache| {
                    let start = rank * self.q.paths();
                    &cache[start..start + self.q.paths()]
                });
                let mut conditional = 0.;
                for &(a, p, r, slot) in &branches[..used] {
                    if work.time_left().is_some_and(|t| t.is_zero()) {
                        work.refuse(super::inventory::ResourceRefusal::Work);
                        return Err("Unknown: conditional execution deadline".into());
                    }
                    let actions = std::array::from_fn(|s| {
                        let mut v = a[s].unwrap_or_default();
                        v.old = self.old[s].map(|l| (l, [z0, z1][s]));
                        v
                    });
                    let evaluate = || self.q.tilted(
                        actions, self.e, trials, self.tilt, self.post_shift, baseline,
                    );
                    let score = if let Some(slot) = slot {
                        self.branches.value(slot, rank, self.q.paths(), work, evaluate)?
                    } else {
                        work.charge(self.q.paths())?;
                        evaluate()?
                    };
                    let w = p0 * p1 * p * r;
                    if baseline.is_some() {
                        result.entry_spread += w * score.entry_spread;
                        result.maker_notional += w * score.maker_notional;
                        result.raw_cash += w * score.raw_cash;
                        result.fees_paid += w * score.fees_paid;
                        result.release_cost += w * score.release_cost;
                        result.net_cash += w * score.net_cash;
                        result.joint += w * score.joint;
                        for side in 0..2 { result.fills[side] += w * score.fills[side]; }
                        conditional += p * r * score.gain;
                        result.gain += w * score.gain;
                        result.error += w * score.error;
                        result.waiting += w * score.waiting;
                        result.exposure += w * score.exposure;
                        result.remaining += w * score.remaining;
                        continue;
                    }
                    for i in 0..2 {
                        result.lots[i] += w * score.lots[i];
                        result.fills[i] += w * score.fills[i];
                        result.lots2[i] += w * score.lots2[i];
                        result.mark[i] += w * score.mark[i];
                        for j in 0..2 {
                            result.cumulative[i][j] += w * score.cumulative[i][j];
                            result.sensitivity[i][j] += w * score.sensitivity[i][j];
                        }
                    }
                    result.joint += w * score.joint;
                    result.cross += w * score.cross;
                }
                variance += p0 * p1 * conditional * conditional;
            }
        }
        result.error += (variance - result.gain * result.gain).max(0.).sqrt();
        Ok(result)
    }
}
fn proposal(c: &ControlInputs<'_>, a: Proposal, b: BookCut) -> Result<Candidate> {
    let mut commands = vec![];
    let mut legs = vec![];
    let mut next = c.next_order_id;
    let mut risk = false;
    for (s, p) in a.into_iter().enumerate() {
        let Some(p) = p else { continue };
        let side = if s == 0 { 1 } else { -1 };
        let old = c
            .orders
            .iter()
            .find(|o| o.side == side && o.remaining_lots > 0);
        let (action, leg) = match (old, p.new) {
            (Some(o), None) => (
                Action::Cancel {
                    key: OrderKey {
                        id: o.order_id,
                        generation: o.generation,
                    },
                },
                JointLeg::Cancel {
                    order_id: o.order_id,
                },
            ),
            (Some(o), Some(l)) => {
                let price = b.px(s, l.k);
                let total_lots = o.filled_lots.checked_add(l.n).ok_or("quantity overflow")?;
                risk = true;
                (
                    Action::Amend {
                        key: OrderKey {
                            id: o.order_id,
                            generation: o.generation,
                        },
                        new_generation: o
                            .generation
                            .checked_add(1)
                            .ok_or("order generation overflow")?,
                        price,
                        total_lots,
                    },
                    JointLeg::Amend {
                        order_id: o.order_id,
                        price_ticks: price,
                        total_lots,
                    },
                )
            }
            (None, Some(l)) => {
                let key = OrderKey {
                    id: next,
                    generation: 0,
                };
                next = next.checked_add(1).ok_or("order id overflow")?;
                let price = b.px(s, l.k);
                risk = true;
                (
                    Action::Post {
                        key,
                        side,
                        price,
                        lots: l.n,
                    },
                    JointLeg::Post {
                        side,
                        price_ticks: price,
                        lots: l.n,
                    },
                )
            }
            _ => return Err("invalid cancel".into()),
        };
        commands.push(Command {
            id: c
                .next_command_id
                .checked_add(commands.len() as u64)
                .ok_or("command id overflow")?,
            action,
        });
        legs.push(leg)
    }
    Ok(Candidate {
        kind: CandidateKind::Joint { legs },
        plan: Plan { commands },
        risk_increasing: risk,
    })
}
fn charge_refinement(
    work: &mut dyn SolverWork,
    result: &mut Selection,
    paths: usize,
) -> Result<()> {
    let before = work.refusals();
    work.charge(paths).inspect_err(|_| {
        if result.choice.is_some()
            && work.refusals().since(before) == Some(super::inventory::ResourceRefusal::Work)
        {
            work.recovered();
            result.stopped_positive = true;
        }
    })
}
fn record_moments(evidence: &mut ScanEvidence, score: &Score) {
    let values = [score.raw_cash, score.fees_paid, score.release_cost, score.net_cash, score.error];
    evidence.economics = values.iter().all(|v| v.is_finite() && (v * 1e12).abs() < i64::MAX as f64)
        .then(|| values.map(|v| (v * 1e12).round() as i64));
    let probabilities = [score.fills[0], score.fills[1], score.joint];
    evidence.fills_ppm = probabilities.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p))
        .then(|| probabilities.map(|v| (v * 1e6).round() as u64));
}

pub(crate) fn select(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    keep: Candidate,
    legal: impl Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    work: &mut dyn SolverWork,
    evidence: &mut ScanEvidence,
    result: &mut Selection,
) -> Result<()> {
    work.reserve(super::surface::SCRATCH_BYTES)?;
    let fees = super::reward::FeeCut::new(c.contract, c.now_ns)?;
    let (maker, taker) = fees.valuation(&m.execution.fee_residual)?;
    let mut cut = prepare(surface, c, m, maker, Some(taker), fees.until_ns, work, evidence)?;
    let b = cut.q.b;
    *result = Selection {
        valued: vec![Valued {
            candidate: keep,
            score: Interval::point(0.),
        }],
        valued_count: 1,
        ..Default::default()
    };
    result.coverage.matched_rows = cut.q.paths();
    // Freeze one common lot coordinate across both sides. Each price
    // still owns its exchange minimum, capacity and first-lot economics.
    let mut limits = [[None; GRID]; 2];
    let mut prices: [Vec<Leg>; 2] = Default::default();
    let mut floor = 0i64;
    let mut room = i64::MAX;
    let mut liquidity = i64::MAX;
    let mut candidates = Vec::new();
    let single = |s: usize, leg: Move| {
        let mut pair = [None; 2];
        pair[s] = Some(leg);
        pair
    };
    let order = if c.inventory_lots > 0 || (c.inventory_lots == 0 && c.ask_first) {
        [1, 0]
    } else {
        [0, 1]
    };
    for s in order {
        let stats = &mut result.coverage.sides[s];
        if cut.old[s].is_some() && c.cancel_allowed {
            candidates.push(single(
                s,
                Move {
                    change: true,
                    ..Default::default()
                },
            ))
        }
        if c.protective {
            continue;
        }
        let Some(capacity) = [c.bid_lots, c.ask_lots][s] else {
            continue;
        };
        let cap = capacity.saturating_add(cut.old[s].map_or(0, |l| l.n));
        let fee_at = |price| -> Result<f64> {
            if let Some(old) = cut.old[s] && b.px(s, old.k) == price { return Ok(old.fee); }
            Ok(maker.split_lot(price).ok_or("Unknown: price fee")?.upper)
        };
        let touch_fee = fee_at(b.price[s])?;
        let reference = cut.q.reference(s, touch_fee, cut.e);
        let mut grid = std::array::from_fn::<_, GRID, _>(|k| k);
        if let Some(reference) = reference {
            grid.sort_by(|&i, &j| {
                (b.px(s, i) as f64 - reference)
                    .abs()
                    .total_cmp(&(b.px(s, j) as f64 - reference).abs())
            });
        }
        for k in grid {
            work.charge(1)?;
            let price = b.px(s, k);
            if (0..k).any(|previous| b.px(s, previous) == price)
                || price <= 0
                || if s == 0 {
                    price >= b.price[1]
                } else {
                    price <= b.price[0]
                }
            {
                continue;
            }
            stats.prices += 1;
            // Improving inside the spread has a known empty public queue.
            // At the native touch require that side's own rank evidence.
            let inside = price > b.price[0] && price < b.price[1];
            if !c.aligned_depth && !inside && !(price == b.price[s] && c.aligned_touch[s])
            {
                evidence.depth_omitted[s] += 1;
                stats.uncovered += 1;
                continue;
            }
            let min = c
                .contract
                .minimum_post_lots(price.checked_mul(c.tick_atoms).ok_or("price overflow")?)?;
            if min > cap {
                stats.no_legal_quantity += 1;
                continue;
            }
            let fee = if k == 0 { touch_fee } else { fee_at(price)? };
            let leg = Leg { k, n: min, fee };
            work.charge(cut.q.paths())?;
            let Some((max_service, first)) = cut.q.first_marginal(s, leg, cut.e) else {
                stats.uncovered += 1;
                continue;
            };
            if max_service == 0 && cut.old[s].is_none() {
                // No observed service cannot certify a zero population fill rate.
                stats.uncovered += 1;
                result.coverage.no_service += 1;
                continue;
            }
            floor = floor.max(min);
            room = room.min(cap);
            liquidity = liquidity.min(b.depth[s]);
            prices[s].push(leg);
            // Above observed service a fresh post has identical path fills.
            // Amendments must still consider the outstanding generation.
            let refine_cap = if cut.old[s].is_none() {
                cap.min(max_service.max(min))
            } else {
                cap
            };
            limits[s][k] = Some((leg, refine_cap, first));
        }
    }
    // A position or working order supplies a natural size proposal.
    // Empty books of our own start at the common exchange minimum.
    let anchor = cut
        .old
        .iter()
        .flatten()
        .map(|l| l.n)
        .max()
        .unwrap_or(0)
        .max(c.inventory_lots.saturating_abs());
    let reference = anchor.max(floor).min(room).min(liquidity.max(floor));
    result.coverage.reference_lots = if prices.iter().all(Vec::is_empty) { 0 } else { reference };
    let resting = cut.old;
    let unchanged = |s: usize, l: Leg| resting[s].is_some_and(|o| o.k == l.k && o.n == l.n);
    // Each price is queried at the common size and its own legal floor.
    // If a common lot is infeasible on one side, retain its minimum.
    for size in [Some(reference), None] {
        for idx in 0..prices[0].len().max(prices[1].len()) {
            for s in order {
                let Some(&leg) = prices[s].get(idx) else {
                    continue;
                };
                let n = size.unwrap_or(leg.n);
                if n < leg.n || (size.is_none() && reference == n) {
                    continue;
                }
                let l = Leg { n, ..leg };
                if !unchanged(s, l) {
                    candidates.push(single(s, Move::post(l)));
                }
            }
        }
    }
    // Freeze a conservative family size before reading gains. Per price
    // there are at most reference, minimum, stationary, service endpoint,
    // inventory zero, old remainder and capacity. Only one leading price
    // pair can add four joint lattice neighbours and eight new singles.
    let widths =
        [0, 1].map(|s| prices[s].len() + usize::from(cut.old[s].is_some() && c.cancel_allowed));
    let count = 1
        + candidates.len()
        + 5 * (prices[0].len() + prices[1].len())
        + widths[0] * widths[1]
        + if !prices[0].is_empty() && !prices[1].is_empty() {
            12
        } else {
            0
        };
    // Reserve at the predeclared family bound. No path or posterior is
    // copied into a decision. One fixed-width record per proposal.
    work.reserve(count * std::mem::size_of::<[i64; 5]>())?;
    result.coverage.candidates.try_reserve_exact(count).map_err(|_| {
        work.refuse(super::inventory::ResourceRefusal::Memory);
        "Unknown: proposal diagnostics workspace"
    })?;
    result.coverage.plans = 1;
    result.coverage.valued = 1;
    let mut seen = [[false; GRID]; 2];
    let mut singles: [Vec<(Move, Option<bool>)>; 2] = [Vec::new(), Vec::new()];
    let mut volume: f64 = 0.;
    let mut capacity = [None; 3];
    let mut rank = [[f64::NEG_INFINITY; GRID]; 2];
    let mut promising = [[false; GRID]; 2];
    let mut best_leg: [[Option<(Move, f64)>; GRID + 1]; 2] = [[None; GRID + 1]; 2];
    let mut best_rejected = f64::NEG_INFINITY;
    result.coverage.visited = 1;
    'search: for phase in 0..3 {
        if phase == 1 {
            for s in order {
                prices[s].sort_by(|x, y| rank[s][y.k].total_cmp(&rank[s][x.k]));
                for &leg in &prices[s] {
                    let k = leg.k;
                    let (_, cap, first) = limits[s][k].unwrap();
                    let reducing =
                        (s == 1 && c.inventory_lots > 0) || (s == 0 && c.inventory_lots < 0);
                    if !promising[s][k] && first <= 0. && !reducing && cut.old[s].is_none() {
                        continue;
                    }
                    if cap == leg.n {
                        continue;
                    }
                    if let Err(reason) = charge_refinement(work, result, cut.q.paths()) {
                        if result.stopped_positive {
                            break 'search;
                        }
                        return Err(reason);
                    }
                    let mut sizes = cut.q.sizes(s, k, leg.n, cap, leg.fee, cut.e);
                    if let Some(old) = cut.old[s] {
                        sizes.push(old.n);
                    }
                    if reducing {
                        sizes.push(c.inventory_lots.saturating_abs());
                    }
                    sizes.push(cap);
                    sizes.sort_unstable();
                    sizes.dedup();
                    for n in sizes {
                        if n <= leg.n || n > cap || n == reference {
                            continue;
                        }
                        let l = Leg { n, ..leg };
                        if !unchanged(s, l) {
                            candidates.push(single(s, Move::post(l)));
                        }
                    }
                }
            }
        }
        if phase == 2 {
            // One admitted size per price, plus the separately priced
            // cancel. Do not multiply the two sides' quantity lists.
            let mut leaders = [Vec::new(), Vec::new()];
            for s in 0..2 {
                leaders[s].extend(best_leg[s].iter().flatten().copied());
                leaders[s].sort_by(|x, y| y.1.total_cmp(&x.1));
            }
            evidence.pair_leaders = leaders.each_ref().map(|legs| legs.len() as u64);
            let mut leading = None;
            // Keep execution-eligible pairs ahead of interaction diagnostics.
            // Stable, bounded ordering never lets a diagnostic consume the
            // budget in front of a known eligible pair.
            let mut interactions = Vec::new();
            for &(bid, bid_lower) in &leaders[0] {
                for &(ask, ask_lower) in &leaders[1] {
                    if let (Some(x), Some(y)) = (bid.new, ask.new) {
                        if b.px(0, x.k) >= b.px(1, y.k) {
                            result.coverage.pair_crossed += 1;
                            continue;
                        }
                        leading.get_or_insert([x, y]);
                    }
                    let pair = [Some(bid), Some(ask)];
                    if bid_lower > 0. && ask_lower > 0. {
                        candidates.push(pair);
                    } else {
                        interactions.push(pair);
                    }
                }
            }
            if let Some(legs) = leading {
                let bounds = [0, 1].map(|s| limits[s][legs[s].k].unwrap());
                let min = bounds.map(|v| v.0);
                let max = bounds.map(|v| v.1);
                if min.map(|l| l.n) != max {
                    if let Err(reason) = charge_refinement(work, result, cut.q.paths()) {
                        if result.stopped_positive {
                            break 'search;
                        }
                        return Err(reason);
                    }
                    let old = [0, 1].map(|s| {
                        cut.old[s].and_then(|l| {
                            cut.queue[s]
                                .iter()
                                .max_by(|x, y| x.1.total_cmp(&y.1))
                                .map(|&(z, _)| (l, z))
                        })
                    });
                    for lots in cut.q.joint_sizes(min, max, old, cut.e) {
                        let pair = [0, 1].map(|s| Leg {
                            n: lots[s],
                            ..min[s]
                        });
                        if pair != legs && !(0..2).any(|s| unchanged(s, pair[s])) {
                            candidates.push(pair.map(|l| Some(Move::post(l))));
                        }
                    }
                }
            }
            candidates.extend(interactions);
            result.coverage.pairs = candidates.len() as u64;
        }
        result.coverage.plans += candidates.len() as u64;
        for [bid, ask] in candidates.drain(..) {
            if result.choice.is_some()
                && (work.remaining() == 0
                    || work.time_left().is_some_and(|t| {
                        t <= work.elapsed()
                            / u32::try_from(result.coverage.visited).unwrap_or(u32::MAX)
                    }))
            {
                result.stopped_positive = true;
                break 'search;
            }
            result.coverage.visited += 1;

            let a = [bid, ask];
            let [[bk, bn], [ak, an]] = a.map(|leg| match leg {
                None => [-1, 0],
                Some(m) => m.new.map_or([0, 0], |l| [l.k as i64 + 1, l.n]),
            });
            let index = result.coverage.candidates.len();
            // Zero marks interrupted work. Positive is an economic
            // result, never an indication that an order was sent.
            result.coverage.candidates.push([bk, bn, ak, an, 0]);
            // Individual proposals precede every pair. A failed or unidentified
            // single cannot become admissible by retrying it on the same cut.
            let single = (bid.is_some() != ask.is_some()).then(|| {
                let s = usize::from(bid.is_none());
                singles[s].push((a[s].unwrap(), None));
                s
            });
            let candidate = proposal(c, a, b)?;
            if !mandate_permits(c, &candidate.plan) {
                result.coverage.candidates[index][4] = 1;
                if let Some(s) = single { evidence.single_illegal[s] += 1; }
                result.coverage.mandate_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            if candidate.plan.commands.len() > c.request_headroom as usize
                || !quota_admits(c, &candidate.plan, &mut capacity)?
            {
                result.coverage.candidates[index][4] = 2;
                if let Some(s) = single { evidence.single_illegal[s] += 1; }
                result.coverage.quota_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            let before = work.refusals();
            // A later candidate cannot invalidate a fully priced and admitted
            // plan. Only a work stop is recoverable here. Allocation failures
            // still abort; the commit and dispatch deadlines remain independent.
            let finish = |work: &mut dyn SolverWork, result: &mut Selection| {
                if result.choice.is_some()
                    && work.refusals().since(before)
                        == Some(super::inventory::ResourceRefusal::Work)
                {
                    work.recovered();
                    result.stopped_positive = true;
                    result.coverage.visited -= 1;
                    true
                } else {
                    false
                }
            };
            if let Err(reason) = legal(&candidate, work) {
                if finish(work, result) {
                    break 'search;
                }
                if work.refused_since(before) {
                    return Err(reason);
                }
                result.coverage.candidates[index][4] = 3;
                result.coverage.legal_refused += 1;
                if let Some(s) = single { evidence.single_illegal[s] += 1; }
                result.coverage.refused += 1;
                continue;
            }
            // Safety and identifiability precede joint valuation. Economic
            // eligibility for sequential dispatch is checked after valuation.
            let mut independently_positive = true;
            if bid.is_some() && ask.is_some() {
                let mut safe = true;
                for s in 0..2 {
                    let leg = a[s].unwrap();
                    let ok = if let Some((_, ok)) = singles[s].iter().find(|(p, _)| *p == leg) {
                        *ok
                    } else {
                        let mut one = [None; 2];
                        one[s] = Some(leg);
                        let plan = proposal(c, one, b)?;
                        if !mandate_permits(c, &plan.plan)
                            || plan.plan.commands.len() > c.request_headroom as usize
                            || !quota_admits(c, &plan.plan, &mut capacity)?
                        {
                            singles[s].push((leg, None));
                            evidence.pair_blocked[s] += 1;
                            safe = false;
                            break;
                        }
                        let ok = match legal(&plan, work).and_then(|_| cut.score(one, count, work))
                        {
                            Ok((interval, _)) => Some(interval.lower > 0.),
                            Err(_) if finish(work, result) => break 'search,
                            Err(reason) if work.refused_since(before) => return Err(reason),
                            Err(_) => None,
                        };
                        singles[s].push((leg, ok));
                        ok
                    };
                    let Some(positive) = ok else {
                        evidence.pair_blocked[s] += 1;
                        safe = false;
                        break;
                    };
                    if !positive { evidence.pair_blocked[s] += 1; }
                    independently_positive &= positive;
                }
                if !safe {
                    result.coverage.candidates[index][4] = 4;
                    result.coverage.unsafe_pair += 1;
                    result.coverage.refused += 1;
                    continue;
                }
            }
            let (score, moments) = match cut.score(a, count, work) {
                Ok(v) => v,
                Err(reason) => {
                    if finish(work, result) {
                        break 'search;
                    }
                    if work.refused_since(before) {
                        return Err(reason);
                    }
                    if let Some(s) = single { evidence.single_unknown[s] += 1; }
                    for (s, leg) in a.into_iter().enumerate() {
                        let Some(leg) = leg else { continue };
                        let op = if leg.new.is_none() { 1 } else if cut.old[s].is_some() { 2 } else { 0 };
                        if evidence.timing_missing[op] || evidence.outcome_missing[op] {
                            evidence.operation_missing[op] += 1;
                        }
                    }
                    result.model_unidentified = true;
                    if reason.contains("terminal cash or depth") {
                        result.coverage.candidates[index][4] = 5;
                        evidence.exit_uncovered += 1;
                        result.coverage.terminal_unavailable += 1;
                    } else {
                        result.coverage.candidates[index][4] = 6;
                        result.coverage.score_unavailable += 1;
                    }
                    result.omitted_count += 1;
                    if result.omitted.is_empty() {
                        result.omitted.push((candidate, reason))
                    }
                    continue;
                }
            };
            let Interval { lower, upper } = score;
            if lower > 0. {
                result.coverage.candidates[index][4] = 9;
                result.coverage.positive_gain += 1;
            } else {
                if moments.gain > 0. {
                    result.coverage.candidates[index][4] = 8;
                    if let Some(s) = single { evidence.single_uncertain[s] += 1; }
                    result.coverage.uncertain_gain += 1;
                } else {
                    result.coverage.candidates[index][4] = 7;
                    if let Some(s) = single { evidence.single_nonpositive[s] += 1; }
                    result.coverage.nonpositive_gain += 1;
                }
                if lower > best_rejected {
                    best_rejected = lower;
                    result.coverage.rejected_index = Some(index);
                    if cut.e.inventory == 0 && cut.old == [None, None] {
                        let scaled = [
                            moments.fills[0] + moments.fills[1] - moments.joint,
                            moments.entry_spread,
                            moments.raw_cash - moments.entry_spread,
                            -moments.fees_paid,
                            -moments.release_cost,
                        ].map(|v| (v * 1e9).round());
                        result.coverage.rejected_opening_nano = scaled.iter()
                            .all(|v| v.abs() < i64::MAX as f64)
                            .then(|| scaled.map(|v| v as i64));
                    }
                    if result.choice.is_none() { record_moments(evidence, &moments); }
                    result.coverage.best_rejected_pico = Some(
                        [moments.gain, lower].map(|v| (v * 1e12).round() as i64),
                    );
                }
            }
            if let Some(s) = single {
                singles[s].last_mut().unwrap().1 = Some(lower > 0.);
                let leg = a[s].unwrap();
                let k = leg.new.map_or(GRID, |l| l.k);
                if k < GRID && phase == 0 {
                    rank[s][k] = rank[s][k].max(lower);
                    promising[s][k] |= moments.gain > 0.;
                }
                if best_leg[s][k].is_none_or(|(_, v)| lower > v) {
                    best_leg[s][k] = Some((leg, lower));
                }
            }
            if bid.is_some() && ask.is_some() {
                result.coverage.pairs_valued += 1
            }
            result.valued_count += 1;
            result.coverage.valued += 1;
            for s in 0..2 {
                if let Some(l) = a[s].and_then(|m| m.new) {
                    if !seen[s][l.k] {
                        seen[s][l.k] = true;
                        result.coverage.sides[s].valued += 1
                    }
                    if lower <= 0. && upper > 0. {
                        result.numerical_unresolved_posts[1 - s] = true
                    }
                }
            }
            if lower <= 0. && upper > 0. {
                result.numerical_unresolved = true
            }
            if !independently_positive {
                if lower > 0. { result.coverage.candidates[index][4] = 10; }
                result.coverage.pair_nonpositive_leg += 1;
                result.coverage.pair_positive_blocked += u64::from(lower > 0.);
                // A joint counterfactual cannot fund the first non-atomic
                // send. Neither change the winner nor certify a global rank.
                result.runner_up_upper = result.runner_up_upper.max(upper);
                continue;
            }
            let turnover = moments.maker_notional;
            let v = Valued { candidate, score };
            let best = result.valued.last().unwrap().score.lower;
            if lower > best
                || (best > 0.
                    && lower == best
                    && c.volume_rate.is_some_and(|v| v > 0.)
                    && volume.is_finite()
                    && turnover.is_finite()
                    && turnover > volume)
            {
                volume = turnover;
                record_moments(evidence, &moments);
                result.diagnostics = [
                    turnover,
                    moments.waiting,
                    moments.exposure,
                    moments.remaining,
                ]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.)
                .then_some(super::select::QuoteDiagnostics {
                    maker_notional: turnover,
                    release_wait_seconds: moments.waiting,
                    inventory_lots_squared_seconds: moments.exposure,
                    terminal_lots: moments.remaining,
                });
                if let Some(old) = result.valued.get(1) {
                    result.runner_up_upper = result.runner_up_upper.max(old.score.upper)
                }
                result.valued.truncate(1);
                result.valued.push(v);
                result.choice = Some(1)
            } else {
                result.runner_up_upper = result.runner_up_upper.max(upper)
            }
        }
    }
    if result.coverage.sides.iter().any(|s| s.uncovered > 0) {
        result.model_unidentified = true
    }
    Ok(())
}
pub(crate) fn forecasts(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    fee_until_ns: Option<u64>,
    outcome: &mut FillForecastOutcome,
    work: &mut dyn SolverWork,
) -> Result<()> {
    work.charge(1)?;
    work.reserve(super::surface::SCRATCH_BYTES)?;
    let mut cut = prepare(surface, c, m, outcome.maker_fee, None, fee_until_ns, work, &mut ScanEvidence::default())?;
    outcome.queue_states = (cut.queue[0].len() * cut.queue[1].len()) as u64;
    let orders = &mut outcome.orders;
    let mut a = [None, None];
    for order in orders.iter() {
        let s = usize::from(order.side < 0);
        a[s] = match order.change {
            ForecastChange::Keep => None,
            ForecastChange::Cancel => Some(Move { change: true, ..Default::default() }),
            ForecastChange::Place(n) => {
                let k = (0..GRID).find(|&k| cut.q.b.px(s, k) == order.price_ticks)
                    .ok_or("unsupported forecast price")?;
                // The forecast pass reads quantities only, never cash.
                Some(Move::post(Leg { k, n, fee: 0. }))
            }
        };
    }
    let score = cut.integrate(a, 1, work)?;
    let applied = cut.tilt;
    cut.tilt = [0.; 2];
    // A post shift has no effect on an existing order or an idle side.
    let unchanged = applied == cut.tilt
        && (0..2).all(|s| {
            cut.post_shift[s] == 0. || cut.old[s].is_some() || a[s].is_none_or(|p| p.new.is_none())
        });
    cut.post_shift = [0.; 2];
    let base = if unchanged {
        Some(score)
    } else {
        match cut.integrate(a, 1, work) {
            Ok(base) => Some(base),
            Err(error) => {
                outcome.base_error = Some(error);
                None
            }
        }
    };
    let h = cut.horizon;
    let endpoint = c.now_ns.checked_add(h).ok_or("forecast time")?;
    for o in orders.iter_mut() {
        let s = usize::from(o.side < 0);
        let lag = cut.q.b.entry_lag(s, cut.lag);
        o.endpoint_ns = endpoint;
        let moments = |v: &Score, tilt| FillForecastMoments {
            probability: v.fills[s].clamp(0., 1.),
            lots: v.lots[s],
            lots_squared: v.lots2[s],
            lot_mark_ticks: v.mark[s],
            lot_mark_sensitivity: Some(v.sensitivity[s]),
            applied_tilt: Some(tilt),
            error: 0.,
            trace: Some(super::select::FillTrace {
                levels: vec![
                    (lag, v.cumulative[s][0]),
                    (lag + (h - lag) / 2, v.cumulative[s][1]),
                    (h, v.fills[s]),
                ],
            }),
        };
        o.base = base.as_ref().map(|v| moments(v, [0.; 2]));
        o.corrected = Some(moments(&score, applied));
    }
    outcome.joint = (orders.len() == 2).then_some(JointFillForecast {
        probability: score.joint.clamp(0., 1.),
        lots: score.cross,
        error: 0.,
    });
    Ok(())
}
