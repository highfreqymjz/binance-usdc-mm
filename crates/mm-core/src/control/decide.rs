use super::interval::Interval;
use super::surface::uncertainty::{Mixture, Point, Search};
use super::select::{CandidateAudit, EconomicVerdict, ScanEvidence};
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
    pub candidate_values_pico: Vec<Option<[i64; 3]>>,
    pub positive_audits: Vec<CandidateAudit>,
    pub opening_nonpositive: Vec<CandidateAudit>,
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
fn score_interval(score: &Score) -> Result<Interval> {
    Interval::point(score.gain).add(Interval::new(-score.error, score.upper_error)?)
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
    // R is an absolute cumulative incidence. Unresolved tail mass is
    // not evidence of an earlier answer. The publisher keeps this knot.
    let i = points.partition_point(|p| p.point < 0.5);
    let p = points.get(i)?;
    ((0.5..=1.).contains(&p.point) && p.seconds.is_finite() && p.seconds > 0.)
        .then_some(p.seconds)
}

#[cfg(test)]
#[test]
fn truncated_answer_mass_does_not_move_the_median() {
    let point = |seconds, point| super::model::ConfirmationLatencyPoint {
        seconds, point, mean_seconds: seconds, variance: 0.,
    };
    let law = [point(0.001, 0.2), point(0.002, 0.4), point(0.004, 0.5), point(0.008, 0.7)];
    assert_eq!(median_answer(&law[..2]), None);
    assert_eq!(median_answer(&law), Some(0.004));
}

fn command_clocks(model: &Model) -> [Option<u64>; 3] {
    let law = model.execution.confirmation_latency.as_ref();
    std::array::from_fn(|i| {
        let seconds = median_answer(&law?.answered[i])?;
        ((seconds * 1e9).ceil() as u64).checked_next_power_of_two()
    })
}

#[test]
fn disjoint_paths_match_only_the_forecast_clocks() {
    let [lag, h, release] = [1 << 21, 1 << 29, 1 << 32];
    let mut surface = Surface::default();
    let mut b = BookCut { at: 1, price: [99, 101], depth: [2, 2], ..BookCut::default() };
    for _ in 0..2 {
        surface.observe(b.clone(), Some((h, lag, release)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += h;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += release;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += 1; // distinct next book update
    }
    let x = Surface::coordinates(&b);
    let mut excluded = [0; 5];
    let query = surface.window_at(b.clone(), h, lag, release, &mut excluded, x, None).unwrap();
    assert_eq!((query.paths(), query.time_blocks()), (2, 2));
    assert!(surface.window_at(b, h, lag, release / 2, &mut excluded, x, None).is_err());
    assert_eq!(excluded[1], 2);
}

// Execution authorization and forecast exposure have different clocks.
// The quote certificate, activation and writes remain inside the current
// proof. The predicted terminal book is never a permission to send then.
fn validate_clocks(now: u64, lag: u64, h: u64, release: u64, proof: u64,
    settlement: u64, fee_until: Option<u64>) -> Result<()> {
    let arrival = now.checked_add(lag).ok_or("Unknown: placement clock overflow")?;
    let end = now.checked_add(h).and_then(|t| t.checked_add(release))
        .ok_or("Unknown: execution horizon overflows clock")?;
    if end >= settlement {
        return Err("Unknown: execution crosses funding settlement".into());
    }
    if arrival >= proof {
        return Err("Unknown: placement exceeds exchange clock proof".into());
    }
    if fee_until.is_some_and(|until| end >= until) {
        return Err("Unknown: fee schedule changes within execution horizon".into());
    }
    Ok(())
}

#[test]
fn proof_covers_placement_and_calendar_covers_full_path() {
    let check = |proof, settlement, fee| validate_clocks(100, 2, 8, 16, proof, settlement, fee);
    assert!(check(103, 125, Some(125)).is_ok());
    assert!(check(102, 125, Some(125)).is_err());
    assert!(check(103, 124, Some(125)).is_err());
    assert!(check(103, 125, Some(124)).is_err());
    assert!(validate_clocks(u64::MAX - 10, 2, 8, 16, u64::MAX, u64::MAX, None).is_err());
}

/// QR law coordinates shared by frozen samples and current decisions.
/// Positive signs denote buys consuming the ask. The packet multiplicity
/// is common to both directions and cancels in the directional pressure ratios.
type OriginClocks = ((u64,u64,u64), Option<[u64;3]>);
fn minimum_touch(b: &BookCut, contract: &crate::contracts::Contract) -> [Option<i64>;2] {
    b.price.map(|p| p.checked_mul(contract.units().tick)
        .and_then(|price| contract.minimum_post_lots(price).ok()))
}

#[allow(clippy::too_many_arguments)]
fn condition_cut<'a>(
    b: &mut BookCut, m: &Model, memory: &[Vec<f64>], features: &[f64],
    clocks: [Option<u64>; 3], mut opening: Option<&mut super::select::OpeningEvidence>,
    decision: Option<(&'a Surface, &ControlInputs<'_>, Option<u64>)>,
    minimum: [Option<i64>;2],
) -> Result<(OriginClocks, Option<(Query<'a>, [usize;5])>)> {
    let mut selected = None;
    let law = &m.market;
    let params = &law.parameters;
    let (base, rates) = super::condition::intensities(law, memory, features)?;
    let buy = law.channel_for_aggressor(1)?;
    let sell = law.channel_for_aggressor(-1)?;
    let total = rates[buy] + rates[sell];
    let moments = super::condition::moments(law)?;
    let lag = clocks[0].ok_or("Unknown: no passive placement clock")?;
    let ([mut horizon_ns, mut release], mut counts) =
        super::condition::packet_windows(params, memory, &base, total, lag, moments)?;
    let packet = [lag,horizon_ns,release];
    let queue = super::condition::queue_label(packet,b.depth,b.price[1]-b.price[0],
        [sell,buy],counts,moments,minimum);
    if let Some(o) = opening.as_deref_mut() {
        o.packet_ns = Some(packet);
        o.queue_ns = queue;
    }
    let [_, imbalance] = features else { return Err("Unknown: QR depth coordinate".into()) };
    // Only use an alternate supported by exact, disjoint mature labels.
    // No fills, returns or candidate scores enter this choice. Identical
    // selection for valuation and forward forecasts, before scoring Keep.
    if let (Some((surface,c,until)),Some([_,h,r])) = (decision,queue)
        && c.inventory_lots == 0 && c.orders.is_empty() && c.pending.is_empty()
        && c.reductions.is_empty() && c.depth.full()
        && validate_clocks(c.now_ns,lag,h,r,c.funding_review_limit_ns,c.earliest_funding_ns,until).is_ok()
        && let Ok(next) = crate::joint::response::conditional_marks(params,memory,&base,
            [lag,h,r],moments.packet,moments.strength)
        && next[2].iter().all(|&v| v >= moments.packet)
        && let Ok(qr) = super::condition::coordinates(next,lag,h,moments,[buy,sell],*imbalance)
    {
        let mut probe = b.clone();
        probe.qr = qr;
        let x = Surface::coordinates(&probe);
        let mut excluded = [0;5];
        let mut audit = opening.as_deref().copied();
        if let Ok(q) = surface.window_at(probe,h,lag,r,&mut excluded,x,audit.as_mut())
            && q.time_blocks() >= 2
        {
            if let (Some(output), Some(input)) = (opening.as_deref_mut(), audit) {
                output.windows = input.windows;
            }
            selected = Some((q, excluded));
            horizon_ns = h;
            release = r;
            counts = next;
        }
    }
    if let Some(o) = opening {
        o.flow_microlots = [counts[1],counts[2]].map(|flow| [sell,buy].map(|i| {
            let value = (flow[i] * moments.lots[i] * 1e6).round();
            (value.is_finite() && value >= 0. && value < i64::MAX as f64).then_some(value as i64)
        }));
    }
    b.cancel = clocks[1].filter(|&t| t < horizon_ns);
    b.amend = clocks[2].filter(|&t| t < horizon_ns);
    b.qr = super::condition::coordinates(
        counts, lag, horizon_ns, moments, [buy, sell], *imbalance,
    )?;
    Ok((((horizon_ns, lag, release),queue),selected))
}
pub(crate) fn external_book(
    book: &crate::facts::Book,
    at: u64,
    gross_lots: Option<i64>,
    own: &std::collections::BTreeMap<(i64, i64), i128>,
) -> Result<BookCut> {
    let mut b = BookCut {
        at,
        ..Default::default()
    };
    for s in 0..2 {
        // Before a funded domain exists we need only the external touch.
        // Never copy the entire ladder as a substitute for a missing bound.
        let mut remaining = gross_lots.unwrap_or_default().max(1);
        let mut levels = Vec::new();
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
                let lots = i64::try_from(q).map_err(|_| "level overflow")? / book.units.lot;
                if lots <= 0 || q % i128::from(book.units.lot) != 0 {
                    return Err("Unknown: external quantity off lattice".into());
                }
                levels.push((price/book.units.tick,lots));
                remaining = remaining.saturating_sub(lots);
            }
            Ok(remaining <= 0)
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
        (b.price[s], b.depth[s]) = *levels.first().ok_or("Unknown: no external depth")?;
        b.levels[s] = std::sync::Arc::new(levels);
        if b.depth[s] <= 0 {
            return Err("Unknown: no external depth".into());
        }
    }
    for (&(side, price), &amount) in own {
        if amount > 0 && price % book.units.tick == 0 {
            b.bind_working(usize::from(side < 0), price / book.units.tick);
        }
    }
    Ok(b)
}

pub(crate) fn origin_clocks(
    b: &mut BookCut, model: &Model, memory: &[Vec<f64>], features: &[f64],
    contract: &crate::contracts::Contract,
) -> Result<OriginClocks> {
    let minimum = minimum_touch(b,contract);
    condition_cut(b, model, memory, features, command_clocks(model), None, None, minimum).map(|(clocks, _)| clocks)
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
    search: Search,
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
    evidence.termination_missing = clock.is_none_or(|law| law.basis[2].termination_share.is_none());
    for i in 0..3 {
        evidence.outcome_missing[i] = clock.is_none_or(|law| {
            law.basis[i].rejection_share.is_none() || (i == 2 && law.basis[i].termination_share.is_none())
        });
        if let Some(law) = clock {
            evidence.answer_mass_ppm[i] = law.answered[i].last()
                .map(|p| (p.point * 1e6).round() as u64);
            evidence.clock_source[i] = law.basis[i].source;
            evidence.rejection_source[i] = law.basis[i].rejection_source;
            evidence.channel_samples[i] = law.basis[i].channel_samples;
            evidence.own_samples[i] = law.basis[i].own_samples;
        }
    }
    let clocks = command_clocks(m);
    evidence.operation_ns = clocks;
    evidence.timing_missing = clocks.map(|t| t.is_none());
    if c.official_mark.price_atoms <= 0
        || c.official_mark.receive_ns > c.now_ns
        || c.isolated_basis.is_some_and(|[lo, hi]| lo > hi)
    {
        return Err("Unknown: accounting boundary".into());
    }
    // A native top may only narrow public support when its update
    // follows a continuous depth cut. Final Maker checks still require
    // the independently validated depth and execution evidence.
    if !c.depth.usable() {
        return Err(c.depth.reason().into());
    }
    let top = c.economic_bbo.ok_or("Unknown: depth has no current consistent ticker")?;
    let mut b = surface.current();
    if b.at == 0 {
        return Err("Unknown: surface lacks active depth cut".into());
    }
    if b.at != c.book.receive_ns {
        return Err("Unknown: surface depth timestamp mismatch".into());
    }
    if b.price != [c.touch.bid_ticks, c.touch.ask_ticks] {
        return Err("Unknown: surface depth price mismatch".into());
    }
    if !c.depth.full() {
        // Keep multi-level QR imbalance at its own observation watermark.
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
            b.levels[s] = Default::default();
            // A native observation can condition the path distribution
            // without proving that this quantity is still executable.
            // The starting sweep reads levels, never the conditioning size.
            if c.depth.touch()[s] {
                b.levels[s] = std::sync::Arc::new(vec![(ticks, external)]);
            }
        }
    }
    b.bind_fee_distance(maker.schedule_identity().rate_millibp);
    b.working = [None; 2];
    b.resting = [false; 2];
    for order in c.orders.iter().filter(|o| o.resting && !o.reduce_only && o.remaining_lots > 0) {
        b.bind_working(usize::from(order.side < 0), order.price_ticks);
    }
    let minimum = minimum_touch(&b,c.contract);
    if let Some(o) = &mut evidence.opening {
        o.fee_distance_ticks = b.fee_distance.map(|v| v.get());
        o.touch_ticks = Some(b.price);
        o.external_lots = Some(b.depth);
        o.minimum_touch_lots = minimum;
        o.tick_picobp = fixed(1e4 / b.mid());
        o.spread_after_maker_pico = maker.split_lot(b.price[0]).zip(maker.split_lot(b.price[1]))
            .and_then(|(bid,ask)| fixed((b.price[1]-b.price[0]) as f64 * c.money_per_lot_tick
                - bid.upper - ask.upper));
        if let Some(basis) = clock.map(|law| &law.basis[0])
            && basis.rejection_source == super::model::ShareSource::OwnAnswers {
            o.observed_post_refusal_pico = basis.rejection_share.and_then(fixed);
        }
    }
    let (((h,l,release),_), selected) = condition_cut(&mut b,m,&c.memory_h,
        c.features.as_deref().ok_or("Unknown: features")?,clocks,evidence.opening.as_mut(),
        Some((surface,c,fee_until_ns)),minimum)?;
    evidence.clocks_ns = Some([l,h,release]);
    if let Some(o) = &mut evidence.opening {
        o.min_touch_coverage_pico = std::array::from_fn(|s| {
            let volume = o.flow_microlots[0][s]? as f64 * 1e-6;
            fixed(volume / (b.depth[s] as f64 + o.minimum_touch_lots[s]? as f64))
        });
        o.post_shift_pico = m.execution.post_risk.shift(h).map(fixed);
        o.tilt_pico = m.execution.price_residual.tilt.map(fixed);
        o.tilt_labels = m.execution.price_residual.labels;
    }
    evidence.timing_missing = clocks.map(|t| t.is_none_or(|v| v >= h));
    // Disabled operations must not constrain Keep or the other side.
    if !c.amend_allowed || evidence.outcome_missing[2] { b.amend = None; }
    if !c.cancel_allowed || evidence.outcome_missing[1] { b.cancel = None; }
    validate_clocks(c.now_ns, l, h, release, c.funding_review_limit_ns,
        c.earliest_funding_ns, fee_until_ns)?;
    let mut exclusions = [0; 5];
    let x = Surface::coordinates(&b);
    if taker.is_some() {
        let values = x.map(|v| (v * 1e9).round());
        evidence.features_nano = values.iter().all(|v| v.abs() < i64::MAX as f64)
            .then(|| values.map(|v| v as i64));
    }
    if !surface.bound_to(&m.market) {
        return Err("Unknown: valuation law differs from projected market".into());
    }
    // Reuse the normalized queue measure. Its probe ran on this exact
    // flat cut, before operation availability finalized the command clocks.
    let window = match selected {
        Some((mut q, counts)) => {
            q.b = b;
            exclusions = counts;
            Ok(q)
        }
        None => surface.window_at(b, h, l, release, &mut exclusions, x, evidence.opening.as_mut()),
    };
    evidence.match_excluded = exclusions.map(|count| count as u64);
    // One matched path is evidence of coverage even when variance
    // cannot be estimated. Weighted support is reported separately.
    evidence.incompatible_origins = surface.incompatible() as u64;
    evidence.matched = surface.len().saturating_sub(exclusions.iter().sum::<usize>()
        + evidence.incompatible_origins as usize) as u64;
    let mut q = window.map_err(|reason| {
        if reason.starts_with("Unknown: insufficient effective") {
            evidence.insufficient_support += 1;
        }
        reason
    })?;
    let movement = (q.move_ticks() * 1e6).round();
    evidence.path_move_microticks = (movement.abs() < i64::MAX as f64).then_some(movement as i64);
    evidence.weighted_paths = q.paths() as u64;
    evidence.effective_milli = (q.effective_paths() * 1e3).round() as u64;
    evidence.max_weight_ppm = (q.max_weight() * 1e6).round() as u64;
    evidence.time_blocks = q.time_blocks() as u64;
    evidence.block_effective_milli = (q.effective_blocks() * 1e3).round() as u64;
    // No command tilt can create another occupied block. Forecasts can
    // still use the matched rows without certifying economic uncertainty.
    if taker.is_some() && q.time_blocks() < 2 {
        evidence.insufficient_support += 1;
        return Err("Unknown: insufficient effective blocks".into());
    }
    let e = Economics {
        wealth: c.economic_wealth.ok_or("Unknown: wealth")?.lower,
        tick: c.money_per_lot_tick,
        inventory: c.inventory_lots,
    };
    let b = &q.b;
    let mut old = [None; 2];
    // Charge capacity growth, including the merged tail. Charging one
    // atom per push misses Vec's spare capacity and repeats admission
    // checks even for pushes that do not allocate.
    let push_rank = |ranks: &mut Vec<(i64, f64)>, atom, work: &mut dyn SolverWork| -> Result<()> {
        if ranks.len() == ranks.capacity() {
            let extra = ranks.len().max(1);
            let bytes = extra.checked_mul(std::mem::size_of::<(i64, f64)>())
                .ok_or("Unknown: FIFO rank byte overflow")?;
            work.reserve(bytes)?;
            ranks.try_reserve_exact(extra).map_err(|_| "Unknown: FIFO rank allocation")?;
        }
        ranks.push(atom);
        Ok(())
    };
    let mut queue = [Vec::new(), Vec::new()];
    for o in c.orders.iter().filter(|o| o.remaining_lots > 0) {
        let s = usize::from(o.side < 0);
        if !o.resting || o.command_pending || o.reduce_only || old[s].is_some() {
            return Err("Unknown: unresolved existing order".into());
        }
        let k = (0..GRID + usize::from(b.working[s].is_some()))
            .find(|&k| b.px(s, k) == o.price_ticks)
            .ok_or("Unknown: working price outside evidence")?;
        if !c.depth.full() && !(c.depth.touch()[s] && o.price_ticks == b.price[s])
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
        work.charge(q.paths())?;
        let ceiling = q.rank_ceiling(s, k);
        let mut tail = 0.;
        for (z, u, w) in belief.joint_atoms() {
            work.charge(1)?;
            if u > 0 { return Err("Unknown: unreported fill".into()); }
            if w == 0. { continue; }
            evidence.fifo_atoms[s] += 1;
            if z >= ceiling {
                tail += w;
                continue;
            }
            push_rank(&mut queue[s], (z, w), work)?;
        }
        if tail > 0. {
            push_rank(&mut queue[s], (ceiling, tail), work)?;
        }
        evidence.fifo_classes[s] = queue[s].len() as u64;
    }
    for s in 0..2 {
        if old[s].is_none() {
            push_rank(&mut queue[s], (0, 1.), work)?;
        }
    }
    let ranks = queue[0].len().checked_mul(queue[1].len()).ok_or("Unknown: FIFO product overflow")?;
    let n = ranks.checked_mul(q.paths()).ok_or("Unknown: FIFO path product overflow")?;
    let law = m
        .execution
        .confirmation_latency
        .as_ref()
        .ok_or("Unknown: command law")?;
    let baseline = if let Some(taker) = taker {
        let (levels,bytes) = q.fee_workspace(e.inventory);
        work.charge(levels)?;
        work.reserve(bytes)?;
        q.price_fees(e, maker, taker)
            .ok_or_else(|| {
                if e.inventory != 0 { evidence.exit_uncovered += 1; }
                "Unknown: fee lattice or starting depth"
            })?;
        work.reserve(n.checked_mul(std::mem::size_of::<KeepValue>()).ok_or("Unknown: Keep byte overflow")?)?;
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
        search: Search::default(),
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
type BranchResult = std::result::Result<(Score, Vec<Point>), &'static str>;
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
        work: &mut dyn SolverWork, paths_out: &mut Mixture,
        compute: impl FnOnce(&mut Mixture) -> std::result::Result<Score, &'static str>,
    ) -> Result<Score> {
        let values = &mut self.0[index].1;
        // Every nonzero branch visits queue pairs in the same order.
        // A depth refusal is intrinsic to the branch. Budget refusals
        // happen before the solve and must never be stored.
        if rank == values.len() {
            work.charge(paths)?;
            match compute(paths_out) {
                Ok(score) => {
                    work.reserve(std::mem::size_of_val(paths_out.rows(paths)))?;
                    let mut saved = Vec::new();
                    saved.try_reserve_exact(paths).map_err(|_| {
                        work.refuse(super::inventory::ResourceRefusal::Memory);
                        "Unknown: branch influences"
                    })?;
                    saved.extend_from_slice(paths_out.rows(paths));
                    values.push(Ok((score, saved)));
                    Ok(score)
                }
                Err(reason) => { values.push(Err(reason)); Err(reason.into()) }
            }
        } else {
            work.charge(paths)?;
            let (score, saved) = values[rank].as_ref().map_err(|e| *e)?;
            paths_out.restore(saved);
            Ok(*score)
        }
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
    let mut paths = Mixture::default();
    let priced = |_: &mut Mixture| Ok(Score { gain: 2., ..Default::default() });
    assert_eq!(cache.value(bid, 0, 7, &mut work, &mut paths, priced).unwrap().gain, 2.);
    assert_eq!(cache.value(repeated, 0, 7, &mut work, &mut paths, |_| panic!()).unwrap().gain, 2.);
    assert!(cache.value(bid, 1, 7, &mut work, &mut paths, |_| Err("depth")).is_err());
    assert!(cache.value(repeated, 1, 7, &mut work, &mut paths, |_| panic!()).is_err());
    let mut exhausted = 0usize;
    assert!(cache.value(ask, 0, 7, &mut exhausted, &mut paths, priced).is_err());
    assert!(cache.value(ask, 0, 7, &mut work, &mut paths, priced).is_ok());
}

impl Cut<'_> {
    fn score(
        &mut self,
        a: Proposal,
        trials: usize,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, Score)> {
        let score = self.integrate(a, trials, work)?;
        Ok((score_interval(&score)?, score))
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
            // The common market horizon uses the Post clock;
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
            let unavailable = reject + stop;
            if !(0.0..=1.0).contains(&reject) || !(0.0..=1.0).contains(&stop)
                || unavailable > 1.
            {
                return Err("Unknown: invalid command outcome probabilities".into());
            }
            Ok([
                (Some(p), 1. - unavailable),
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
                // A rejected flat post contributes zero utility but still
                // carries path mass in the joint influence normalization.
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
        let amend_trace = [0, 1].map(|s| self.old[s].is_some() && a[s].is_some_and(|op| op.new.is_some()));
        let cancel_trace = a.map(|p| p.is_some_and(|op| op.new.is_none()));
        let mut result = Score::default();
        let mut variance = super::surface::GainVariance::default();
        let mut joint = Mixture::default();
        let mut branch = Mixture::default();
        let mut by_rank = Mixture::default();
        let mut rank_bounds = [f64::INFINITY, f64::NEG_INFINITY];
        let slots = trials.saturating_sub(1).max(1); // Keep is identically zero
        let rank_scale = (2. * (2. * slots as f64 * ranks as f64).ln()).sqrt();
        for (i, &(z0, p0)) in self.queue[0].iter().enumerate() {
            for (j, &(z1, p1)) in self.queue[1].iter().enumerate() {
                let rank = i * self.queue[1].len() + j;
                let baseline = self.baseline.as_ref().map(|cache| {
                    let start = rank * self.q.paths();
                    &cache[start..start + self.q.paths()]
                });
                // Nonzero posterior atoms whose product underflows cannot
                // be skipped: the branch cache uses dense rank coordinates.
                if p0 * p1 == 0. { return Err("Unknown: FIFO probability underflow".into()); }
                let mut conditional = 0.;
                if baseline.is_some() && ranks > 1 { by_rank.clear(self.q.paths()); }
                for &(a, p, r, slot) in &branches[..used] {
                    if work.time_left().is_some_and(|t| t.is_zero()) {
                        work.refuse(super::inventory::ResourceRefusal::Work);
                        return Err("Unknown: conditional execution deadline".into());
                    }
                    let actions = std::array::from_fn(|s| {
                        let mut v = a[s].unwrap_or_default();
                        v.cancel_trace = baseline.is_none() && cancel_trace[s];
                        v.amend_trace = baseline.is_none() && amend_trace[s];
                        v.old = self.old[s].map(|l| (l, [z0, z1][s]));
                        v
                    });
                    let evaluate = |values: &mut Mixture| self.q.tilted(
                        actions, self.e, values, self.tilt, self.post_shift, baseline,
                    );
                    let score = if let Some(slot) = slot {
                        self.branches.value(slot, rank, self.q.paths(), work, &mut branch, evaluate)?
                    } else {
                        work.charge(self.q.paths())?;
                        evaluate(&mut branch)?
                    };
                    let w = p0 * p1 * p * r;
                    if baseline.is_some() {
                        result.entry_spread += w * score.entry_spread;
                        result.maker_paid += w * score.maker_paid;
                        result.movement += w * score.movement;
                        result.reverse_maker += w * score.reverse_maker;
                        result.exit_needed += w * score.exit_needed;
                        result.reverse_fill += w * score.reverse_fill;
                        result.reverse_complete += w * score.reverse_complete;
                        for i in 0..2 {
                            result.signed_mass[i] += w * score.signed_mass[i];
                            result.service_edge[i] += w * score.service_edge[i];
                            result.service_move[i] += w * score.service_move[i];
                            result.service_age_ns[i] += w * score.service_age_ns[i];
                            result.unobserved_service[i] |= w > 0. && score.unobserved_service[i];
                            result.lots[i] += w * score.lots[i];
                            result.mark[i] += w * score.mark[i];
                        }
                        result.initial_credit += w * score.initial_credit;
                        result.maker_notional += w * score.maker_notional;
                        result.raw_cash += w * score.raw_cash;
                        result.fees_paid += w * score.fees_paid;
                        result.release_cost += w * score.release_cost;
                        result.net_cash += w * score.net_cash;
                        result.joint += w * score.joint;
                        for side in 0..2 { result.fills[side] += w * score.fills[side]; }
                        conditional += p * r * score.gain;
                        result.gain += w * score.gain;
                        result.keep_cash += w * score.keep_cash;
                        joint.add(branch.rows(self.q.paths()), w);
                        if ranks > 1 { by_rank.add(branch.rows(self.q.paths()), p * r); }
                        result.stress += w * score.stress;
                        for i in 0..2 {
                            result.hold_cash[i] += w * score.hold_cash[i];
                            result.released_cash[i] += w * score.released_cash[i];
                        }
                        result.hold_gain += w * score.hold_gain;
                        result.marked_gain += w * score.marked_gain;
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
                if baseline.is_some() && ranks > 1 {
                    let mut rank_score = Score { gain: conditional, ..Score::default() };
                    self.q.column(&by_rank, &mut rank_score)?;
                    let error = support_error(&rank_score, rank_scale)?;
                    rank_bounds[0] = rank_bounds[0].min(conditional - error);
                    rank_bounds[1] = rank_bounds[1].max(conditional + error);
                }
                variance.add(p0 * p1, conditional);
            }
        }
        if !variance.centered.is_finite() {
            return Err("Unknown: nonfinite FIFO variance".into());
        }
        if self.baseline.is_some() {
            result.fifo_dispersion = variance.centered.sqrt();
            let column = self.q.column(&joint, &mut result)?;
            let shape = match a { [Some(_), None] => 0, [None, Some(_)] => 1, _ => 2 };
            result.multiplier = self.search.charge(shape, column, slots)?;
            apply_rank_envelope(&mut result, (ranks > 1).then_some(rank_bounds))?;
        }
        Ok(result)
    }
}
/// Deleting the only contributing block ties Keep. Include zero once,
/// without multiplying this structural bound by the search penalty.
fn support_error(score: &Score, scale: f64) -> Result<f64> {
    let statistical = score.sampling * scale;
    if !statistical.is_finite() || statistical < 0. || !score.gain.is_finite() {
        return Err("Unknown: invalid statistical error".into());
    }
    Ok(if score.gain_blocks < 2 { statistical.max(score.gain.abs()) } else { statistical })
}

/// Without a calibrated ambiguity set for the probabilities of the
/// observed ranks, use their convex hull. Keep the endpoints distinct:
/// a large upside tail cannot invalidate a positive worst-case floor.
fn apply_rank_envelope(score: &mut Score, ranks: Option<[f64;2]>) -> Result<()> {
    let search = support_error(score, score.multiplier)?;
    score.error = search;
    score.upper_error = search;
    if let Some([lo,hi]) = ranks {
        if !lo.is_finite() || !hi.is_finite() || hi < lo {
            return Err("Unknown: invalid conditional rank envelope".into());
        }
        score.error = search.max(score.gain - lo);
        score.upper_error = search.max(hi - score.gain);
    }
    score.fifo = score.error - search;
    if !score.error.is_finite() || !score.upper_error.is_finite() {
        return Err("Unknown: nonfinite joint error".into());
    }
    Ok(())
}

#[test]
fn rank_bounds_preserve_positive_floor_and_charge_sampling_only_once() {
    let mut score = Score {gain: 2., gain_blocks: 2, sampling: 0.25, multiplier: 2., ..Default::default()};
    apply_rank_envelope(&mut score,Some([1.,10.])).unwrap();
    let interval = score_interval(&score).unwrap();
    assert!(interval.lower > 0. && interval.lower <= 1. && interval.upper >= 10.);
    assert_eq!(score.fifo, 0.5);
    apply_rank_envelope(&mut score,Some([1.75,2.25])).unwrap();
    assert_eq!((score.fifo,score.error,score.upper_error),(0.,0.5,0.5));
    apply_rank_envelope(&mut score,Some([-0.25,2.25])).unwrap();
    assert!(score_interval(&score).unwrap().lower < 0.);
}

fn proposal(c: &ControlInputs<'_>, a: Proposal, b: &BookCut) -> Result<Candidate> {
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
fn leg_verdict(lower: f64, score: &Score) -> u8 {
    if lower > 0. { 2 } else { u8::from(score.gain > 0.) }
}

fn economic_verdict(m: &Score, lower: f64, independent: bool) -> EconomicVerdict {
    use EconomicVerdict::*;
    if m.gain <= 0. { Nonpositive }
    else if lower > 0. {
        if independent { Eligible } else { IndependentLeg }
    } else if m.gain_blocks < 2 { SingleBlock }
    else if m.gain <= m.sampling { Sampling }
    else if m.fifo > 0. && m.gain > m.sampling * m.multiplier { Fifo }
    else { Search }
}

fn fixed(v: f64) -> Option<i64> {
    let n = (v * 1e12).round();
    (n.abs() < i64::MAX as f64).then_some(n as i64)
}
fn release_parts(m: &Score) -> [Option<i64>;5] {
    [m.hold_cash[0],m.hold_cash[1],m.hold_gain,m.released_cash[0],m.released_cash[1]].map(fixed)
}
fn candidate_audit(index: usize, plan: [i64;4], m: &Score, interval: Interval, legs: [Option<u8>;2],
    independent: bool) -> CandidateAudit {
    let verdict = economic_verdict(m, interval.lower, independent);
    let ratio = |a: f64, b: f64| if b > 0. { fixed(a / b) } else { None };
    CandidateAudit {
        service_by_side: std::array::from_fn(|i| {
            if m.unobserved_service[i] || m.lots[i] <= 0. { return None; }
            let ns = (m.service_age_ns[i] / m.lots[i]).round();
            if !ns.is_finite() || ns < 0. || ns >= i64::MAX as f64 { return None; }
            Some([ratio(m.service_edge[i],m.lots[i])?, ratio(m.service_move[i],m.lots[i])?, ns as i64])
        }),
        signed_fill_rows: Some(m.signed_rows),
        signed_fill_mass_pico: Some(m.signed_mass.map(fixed)),
        touch_coverage_pico: None,
        execution_pico: Some([ratio(m.mark[0],m.lots[0]),ratio(-m.mark[1],m.lots[1]),
            fixed(m.exit_needed),ratio(m.reverse_fill,m.exit_needed),ratio(m.reverse_complete,m.exit_needed),
            ratio(m.gain,m.sampling),fixed(m.marked_gain-m.gain),fixed(m.net_cash-m.keep_cash)]),
        index, plan, verdict, legs, fill_blocks: m.fill_blocks, gain_blocks: m.gain_blocks,
        cash_positive: m.net_cash > 0., cash_over_keep: m.net_cash > m.keep_cash,
        gain_positive: m.gain > 0.,
        fills_pico: [m.fills[0],m.fills[1],m.joint].map(fixed),
        release_pico: release_parts(m),
        cash_pico: [m.raw_cash,m.fees_paid,m.release_cost,m.net_cash,m.keep_cash,
            m.initial_credit,m.entry_spread,m.movement,m.reverse_maker,m.maker_paid,m.stress,m.remaining].map(fixed),
        utility_pico: [m.gain,m.independent,m.clustered,m.hac,m.sampling,m.multiplier,
            m.sampling*(m.multiplier-1.),m.fifo_dispersion,m.fifo,m.error,
            interval.lower,interval.upper,m.marked_gain,m.homogeneous].map(fixed),
    }
}

#[test]
fn audit_separates_net_cash_from_advantage_and_non_atomic_legs() {
    let mut score = Score { net_cash: 1., gain: -1., ..Score::default() };
    let check = |m: &Score, legs, ok| candidate_audit(1,[1,2,1,2],m,
        score_interval(m).unwrap(),legs,ok);
    let cash = check(&score,[None,None],true);
    assert!(cash.cash_positive && !cash.gain_positive);
    assert_eq!(cash.verdict,EconomicVerdict::Nonpositive);
    score.gain = 1.;
    score.gain_blocks = 2;
    assert_eq!(check(&score,[Some(1),Some(2)],false).verdict,EconomicVerdict::IndependentLeg);
    score.sampling = 0.6;
    score.multiplier = 2.;
    score.error = 1.2;
    assert_eq!(check(&score,[None,None],true).verdict,EconomicVerdict::Search);
    score.gain_blocks = 1;
    assert_eq!(check(&score,[None,None],true).verdict,EconomicVerdict::SingleBlock);
}

fn attribution(score: &Score) -> Option<[i64;7]> {
    let values = [score.gain, score.sampling, score.fifo,
        score.sampling * (score.multiplier - 1.).max(0.),
        score.marked_gain, score.stress, score.remaining].map(|x| (x*1e12).round());
    values.iter().all(|x| x.abs() < i64::MAX as f64).then(|| values.map(|x| x as i64))
}
fn cash_parts(score: &Score) -> Option<[i64; 6]> {
    let parts = [score.initial_credit, score.entry_spread, -score.maker_paid,
        score.movement, score.reverse_maker, -score.stress].map(|x| (x * 1e12).round());
    parts.iter().all(|x| x.abs() < i64::MAX as f64).then(|| parts.map(|x| x as i64))
}
fn record_moments(evidence: &mut ScanEvidence, score: &Score) {
    let values = [score.raw_cash, score.fees_paid, score.release_cost, score.net_cash, score.error];
    evidence.economics = values.iter().all(|v| v.is_finite() && (v * 1e12).abs() < i64::MAX as f64)
        .then(|| values.map(|v| (v * 1e12).round() as i64));
    evidence.attribution_pico = attribution(score);
    evidence.cash_parts_pico = cash_parts(score);
    evidence.release_pico = release_parts(score);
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
    if c.inventory_lots == 0 && c.orders.is_empty() && c.pending.is_empty() && c.reductions.is_empty() {
        evidence.opening = Some(super::select::OpeningEvidence {
            parameters_sha256: crate::journal::parse_hex(&m.market.parameters_sha256),
            path_counts: surface.path_counts(),
            capacity_lots: [c.bid_lots, c.ask_lots],
            request_headroom: c.request_headroom,
            fee_version: maker.schedule_identity().version,
            fees_millibp: [maker,taker].map(|f| f.schedule_identity().rate_millibp),
            ..Default::default()
        });
    }
    let mut cut = prepare(surface, c, m, maker, Some(taker), fees.until_ns, work, evidence)?;
    let b = cut.q.b.clone();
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
    let mut profiles: [[super::surface::ServiceProfile; GRID];2] = Default::default();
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
        if c.protective || cut.old[s].is_some() && !c.amend_allowed { continue; }
        let op = if cut.old[s].is_some() { 2 } else { 0 };
        if evidence.timing_missing[op] || evidence.outcome_missing[op] {
            evidence.operation_missing[op] += 1;
            result.model_unidentified = true;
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
            let probe_uncovered = k == 3 && b.fee_distance.is_some()
                && !price.checked_mul(c.tick_atoms).zip(c.book.coverage.as_ref())
                    .is_some_and(|(p,cover)| (cover.bid_floor..=cover.ask_ceiling).contains(&p));
            if probe_uncovered || !c.depth.permits(s, price, b.price) {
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
            work.reserve(cut.q.paths() * std::mem::size_of::<(i64,f64,f64,f64,f64)>())?;
            let mut audit = super::select::ServiceEvidence { minimum_lots: min, ..Default::default() };
            let profile = cut.q.service_profile(s,leg,cap,cut.e,&mut audit);
            if let Some(o) = &mut evidence.opening { o.service[s][k] = Some(audit); }
            let Some((max_service, first, profile)) = profile else {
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
            profiles[s][k] = profile;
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
                let cap = limits[s][leg.k].ok_or("missing price quantity bounds")?.1;
                let n = size.unwrap_or(leg.n);
                if n < leg.n || n > cap || (size.is_none() && reference == n) {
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
    // pair can add four joint lattice neighbours and four distinct singles.
    let mut refinement = 0;
    for s in 0..2 {
        let reducing = (s == 1 && c.inventory_lots > 0) || (s == 0 && c.inventory_lots < 0);
        for leg in &prices[s] {
            let (_, cap, _) = limits[s][leg.k].unwrap();
            let available = cap.checked_sub(leg.n)
                .and_then(|n| n.checked_sub(i64::from(reference > leg.n && reference <= cap)))
                .filter(|&n| n >= 0).ok_or("invalid quantity refinement bounds")?;
            // sizes() returns at most one stationary size and one endpoint.
            // For a fresh Post the endpoint is the cap by construction.
            // For Amend it can be smaller. Reference was already enumerated.
            let upper = 1 + usize::from(cap != reference)
                + usize::from(reducing) + 2 * usize::from(cut.old[s].is_some());
            refinement += upper.min(usize::try_from(available).map_err(|_| "quantity refinement overflow")?);
        }
    }
    let cancels = [0, 1].map(|s| usize::from(cut.old[s].is_some() && c.cancel_allowed));
    let mut pairs = cancels[0] * (prices[1].len() + cancels[1]) + cancels[1] * prices[0].len();
    let mut joint_extra = 0;
    for x in &prices[0] {
        for y in &prices[1] {
            if b.px(0,x.k) >= b.px(1,y.k) { continue; }
            pairs += 1;
            // Only one leading pair is refined. A free axis has at most
            // floor/ceil, a fixed axis only its previously scored minimum.
            // singles[s] caches every independently attempted leg, so the
            // Cartesian product cannot spend a second slot on a repeat.
            let axes = usize::from(limits[0][x.k].unwrap().1 > x.n)
                + usize::from(limits[1][y.k].unwrap().1 > y.n);
            if axes > 0 { joint_extra = joint_extra.max((1usize << axes) + 2 * axes); }
        }
    }
    let count = 1 + candidates.len() + refinement + pairs + joint_extra;
    evidence.family_bound = count as u64;
    // Diagnostic storage is independent of statistical multiplicity.
    // Per side: seven sizes per price and one cancel. Pairs include
    // cancels. Retain spare trace storage independently of the search bound.
    const TRACE_ROWS: usize = 2 * (7 * GRID + 1) + (GRID + 1) * (GRID + 1) + 12;
    let mut trace = [([0_i64; 5], None::<[i64; 3]>); TRACE_ROWS];
    let mut traced = 0;
    let mut rejected_index = None;
    result.coverage.plans = 1;
    result.coverage.valued = 1;
    let mut seen = [[false; GRID]; 2];
    let mut singles: [Vec<(Move, Option<u8>)>; 2] = [Vec::new(), Vec::new()];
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
                    let mut sizes = std::mem::take(&mut profiles[s][k]).sizes(leg.n,cut.e);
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
            let index = traced;
            let mut discard = ([0; 5], None);
            let row = trace.get_mut(index).unwrap_or(&mut discard);
            row.0 = [bk, bn, ak, an, 0];
            traced += 1;
            // Individual proposals precede every pair. A failed or unidentified
            // single cannot become admissible by retrying it on the same cut.
            let single = (bid.is_some() != ask.is_some()).then(|| {
                let s = usize::from(bid.is_none());
                singles[s].push((a[s].unwrap(), None));
                s
            });
            let candidate = proposal(c, a, &b)?;
            if !mandate_permits(c, &candidate.plan) {
                row.0[4] = 1;
                if let Some(s) = single { evidence.single_illegal[s] += 1; }
                result.coverage.mandate_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            if candidate.plan.commands.len() > c.request_headroom as usize
                || !quota_admits(c, &candidate.plan, &mut capacity)?
            {
                row.0[4] = 2;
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
                row.0[4] = 3;
                result.coverage.legal_refused += 1;
                if let Some(s) = single { evidence.single_illegal[s] += 1; }
                result.coverage.refused += 1;
                continue;
            }
            evidence.legal += 1;
            // Safety and identifiability precede joint valuation. Economic
            // eligibility for sequential dispatch is checked after valuation.
            let mut independently_positive = true;
            let mut legs = [None;2];
            if bid.is_some() && ask.is_some() {
                let mut safe = true;
                for s in 0..2 {
                    let leg = a[s].unwrap();
                    let ok = if let Some((_, ok)) = singles[s].iter().find(|(p, _)| *p == leg) {
                        *ok
                    } else {
                        let mut one = [None; 2];
                        one[s] = Some(leg);
                        let plan = proposal(c, one, &b)?;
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
                            Ok((interval, score)) => Some(leg_verdict(interval.lower, &score)),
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
                    legs[s] = Some(positive);
                    if positive != 2 { evidence.pair_blocked[s] += 1; }
                    independently_positive &= positive == 2;
                }
                if !safe {
                    row.0[4] = 4;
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
                        row.0[4] = 5;
                        evidence.exit_uncovered += 1;
                        result.coverage.terminal_unavailable += 1;
                    } else {
                        row.0[4] = match reason.as_str() {
                            r if r.starts_with("Unknown: insufficient effective") => {
                                evidence.insufficient_support += 1;
                                11
                            }
                            "Unknown: operation has no response clock" => 12,
                            "Unknown: command rejection share" => 13,
                            "Unknown: amendment termination share" => 14,
                            "Unknown: entry queue coverage" => 15,
                            _ => 6,
                        };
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
            evidence.positive_cash += u64::from(moments.net_cash > moments.keep_cash);
            match economic_verdict(&moments, lower, independently_positive) {
                EconomicVerdict::SingleBlock => evidence.single_block_blocked += 1,
                EconomicVerdict::Sampling => evidence.sampling_blocked += 1,
                EconomicVerdict::Search => evidence.search_blocked += 1,
                EconomicVerdict::Fifo => evidence.fifo_blocked += 1,
                _ => {}
            }
            let positive = moments.net_cash > 0. || moments.net_cash > moments.keep_cash || moments.gain > 0.;
            if positive || evidence.opening.is_some() {
                let audits = if positive { &mut result.coverage.positive_audits }
                    else { &mut result.coverage.opening_nonpositive };
                let room = audits.len() < audits.capacity() || {
                    let target = (2 * audits.len()).clamp(1, TRACE_ROWS);
                    let bytes = target * std::mem::size_of::<CandidateAudit>();
                    target > audits.len() && work.memory_left().is_none_or(|left| bytes as u64 <= left)
                        && audits.try_reserve_exact(target - audits.len()).is_ok()
                };
                if room && audits.len() < TRACE_ROWS {
                    let mut audit = candidate_audit(index, [bk,bn,ak,an], &moments, score, legs, independently_positive);
                    if let Some(o) = &evidence.opening {
                        audit.touch_coverage_pico = Some(std::array::from_fn(|s| {
                            let leg = a[s]?.new?;
                            if leg.k != 0 { return None; }
                            let volume = o.flow_microlots[0][s]? as f64 * 1e-6;
                            fixed(volume / (b.depth[s] as f64 + leg.n as f64))
                        }));
                    }
                    audits.push(audit);
                } else if positive {
                    evidence.omitted_positive_audits += 1;
                } else if let Some(o) = &mut evidence.opening {
                    o.omitted_nonpositive += 1;
                }
            }
            let values = [moments.net_cash, moments.gain, moments.error].map(|v| (v * 1e12).round());
            row.1 = values.iter()
                .all(|v| v.is_finite() && v.abs() < i64::MAX as f64)
                .then(|| values.map(|v| v as i64));
            if lower > 0. {
                row.0[4] = 9;
                result.coverage.positive_gain += 1;
            } else {
                if moments.gain > 0. {
                    row.0[4] = 8;
                    if let Some(s) = single { evidence.single_uncertain[s] += 1; }
                    result.coverage.uncertain_gain += 1;
                } else {
                    row.0[4] = 7;
                    if let Some(s) = single { evidence.single_nonpositive[s] += 1; }
                    result.coverage.nonpositive_gain += 1;
                }
                if lower > best_rejected {
                    best_rejected = lower;
                    evidence.rejected_attribution_pico = attribution(&moments);
                    evidence.rejected_cash_parts_pico = cash_parts(&moments);
                    evidence.rejected_release_pico = release_parts(&moments);
                    rejected_index = Some(index);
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
                singles[s].last_mut().unwrap().1 = Some(leg_verdict(lower, &moments));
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
                if lower > 0. { row.0[4] = 10; }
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
    // Export only visited rows, as a complete pair of aligned vectors.
    // Diagnostics must not consume the solver's admission or invalidate a winner.
    let bytes = traced.saturating_mul(std::mem::size_of::<([i64; 5], Option<[i64; 3]>)>());
    let coverage = &mut result.coverage;
    if traced <= TRACE_ROWS && work.memory_left().is_none_or(|left| bytes as u64 <= left)
        && coverage.candidates.try_reserve_exact(traced).is_ok()
        && coverage.candidate_values_pico.try_reserve_exact(traced).is_ok()
    {
        coverage.rejected_index = rejected_index;
        for &(plan, value) in &trace[..traced] {
            coverage.candidates.push(plan);
            coverage.candidate_values_pico.push(value);
        }
    } else {
        coverage.rejected_index = None;
        coverage.candidates = Vec::new();
        coverage.candidate_values_pico = Vec::new();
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
        let cancel = matches!(o.change,ForecastChange::Cancel);
        let lag = if cancel {
            cut.q.b.cancel.ok_or("Unknown: no cancel clock")?
        } else if matches!(o.change, ForecastChange::Place(_)) && cut.old[s].is_some() {
            cut.q.b.amend.ok_or("Unknown: no amend clock")?
        } else { cut.lag };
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
                levels: if cancel || h - lag < 2 {
                    vec![(lag,v.cumulative[s][0]),(h,v.fills[s])]
                } else {
                    vec![(lag,v.cumulative[s][0]),(lag+(h-lag)/2,v.cumulative[s][1]),(h,v.fills[s])]
                },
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

#[test]
fn rejected_post_scales_gain_and_joint_error_on_the_same_path_population() {
    super::surface::paired_fixture(|q| {
        let e = Economics { wealth: 100., tick: 1., inventory: 0 };
        let mut cut = Cut {
            horizon: 8, lag: 2, timed: [true; 3],
            outcomes: [(Some(0.),Some(0.));3],
            tilt: [0.;2], post_shift: [0.;2], q, e, old: [None;2],
            queue: [vec![(0,1.)],vec![(0,1.)]],
            baseline: Some(vec![KeepValue::new();2]),
            branches: BranchValues::default(), search: Search::default(),
        };
        let proposal = [Some(Move::post(Leg { k: 0, n: 2, fee: 0.25 })),None];
        let mut work = 1000usize;
        let (_, all) = cut.score(proposal, 2, &mut work).unwrap();
        assert_eq!(all.fills, [1.,0.]);
        assert!(all.sampling > 0. && all.gain > 0.);
        assert_eq!(all.gain_blocks,2);
        cut.outcomes[0].0 = Some(0.5);
        cut.search = Search::default();
        let (interval, half) = cut.score(proposal, 2, &mut work).unwrap();
        assert_eq!(half.net_cash, 0.5*all.net_cash);
        assert_eq!(half.gain, 0.5*all.gain);
        assert_eq!(half.sampling, 0.5*all.sampling);
        let audit = candidate_audit(0,[1,2,-1,0],&half,interval,[None,None],true);
        assert_eq!(audit.fills_pico,[Some(500_000_000_000),Some(0),Some(0)]);
        assert!(audit.cash_over_keep && audit.gain_positive);
        assert_eq!(audit.release_pico[0], Some(375_000_000_000));
        assert_eq!(audit.release_pico[1], Some(0));
        assert_eq!(audit.release_pico[3], Some(875_000_000_000));
        assert_eq!(audit.release_pico[4], Some(0));
        assert_eq!(half.keep_cash, 0.);
        assert_eq!(half.fifo,0.);
        assert!(interval.lower < 0. && interval.upper > 0.);
        cut.outcomes[0].0 = Some(1.);
        cut.search = Search::default();
        let (_, rejected) = cut.score(proposal, 2, &mut work).unwrap();
        assert_eq!((rejected.net_cash, rejected.gain, rejected.sampling), (0.,0.,0.));
    });
}

#[test]
fn opening_post_with_reverse_service_can_clear_a_positive_lower_bound() {
    super::surface::opening_fixture(|q| {
        let mut cut = Cut {
            horizon: 8, lag: 2, timed: [true; 3],
            outcomes: [(Some(0.25),Some(0.));3],
            tilt: [0.;2], post_shift: [0.;2], q,
            e: Economics { wealth: 100., tick: 1., inventory: 0 },
            old: [None;2], queue: [vec![(0,1.)],vec![(0,1.)]],
            baseline: Some(vec![KeepValue::new();2]),
            branches: BranchValues::default(), search: Search::default(),
        };
        let price = |cut: &mut Cut, fee| {
            cut.search = Search::default();
            let action = [Some(Move::post(Leg { k: 0, n: 1, fee })),None];
            cut.score(action, 2, &mut 1000usize).unwrap()
        };
        let (interval, score) = price(&mut cut, 0.25);
        assert!(interval.lower > 0.);
        assert_eq!(score.net_cash, 0.75 * (2. - 0.25 - 0.25));
        assert_eq!(score.keep_cash, 0.);
        assert_eq!(score.gain_blocks, 2);
        assert_eq!(score.remaining, 0.);
        let audit = candidate_audit(0,[1,1,-1,0],&score,interval,[None,None],true);
        assert_eq!(audit.verdict, EconomicVerdict::Eligible);
        assert_eq!(audit.execution_pico.unwrap()[..5],
            [Some(0),None,Some(750_000_000_000),fixed(1.),fixed(1.)]);
        assert!(price(&mut cut, 2.).0.upper < 0.);
    });
}
