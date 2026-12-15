//! Production event law of the joint generator (final design §3; #407 the generator
//! interface, inputs from #409 the learner and the installed model).
//!
//! At a model state with public condition leaf c it predicts:
//!
//! * the condition chain's trades (rate per channel, total quantity and
//!   successor leaf). The joint mark of a trade — service at the resting
//!   side's level and the BBO change of its event node — comes from the
//!   aligned trade shares of that exact total quantity. Per the
//!   maintainer's decision (2026-12-09) a share without an aligned quote is
//!   Unknown: an event with unresolved mass makes the row Unknown, never
//!   a renormalized or default mark;
//! * the condition's decay exits (not observed by the Trader);
//! * touch shifts: the empirical joint law of (Δbid, Δask) frames over the
//!   covered exposure. A side whose own order rests at its best cannot move
//!   away (the own lots stay displayed): those marks are structurally
//!   impossible there and their rate is removed, the rest keep theirs.
//!   Unresolved frames make the shift law Unknown;
//! * commands in flight: the finite-phase answer law of the operation at
//!   the side's phase (answer by outcome → resolution at the receipt,
//!   ageing → next phase, unobserved).
//!
//! Inputs the model state does not carry are Unknown where needed: the
//! displayed level behind the queue ahead (queue removal), the queue a new
//! generation joins (an applied Post/Amend), the report clock of an own
//! fill, and the forward law of the Official Mark for a state whose
//! capital reads it.

mod conditional;
mod fifo_window;
mod packet;

use std::sync::Arc;
use super::generator::{JointMark, ModelState, PredictedEvent};
use super::joint_fill::{Change, CommandKind, Effect};
use super::phases::PhaseLaw;
use crate::Result;
use crate::control::inventory::SolverWork;
use crate::control::interval::Interval;
use crate::control::condition::ConditionRow;
use crate::joint::response::PriceResponse;

/// The empirical touch-shift law: frames per second and the joint marks
/// in ticks with their shares.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct ShiftLaw {
    pub rate: f64,
    pub marks: Vec<([i64; 2], f64)>,
}

impl ShiftLaw {
    /// From the published evidence; Unknown with unresolved frames, no
    /// exposure, or a change that is not a whole number of ticks.
    pub(crate) fn of(evidence: &crate::control::model::ExecutionEvidence, tick_atoms: i64) -> Result<Self> {
        if evidence.touch_shift_unresolved > 0 {
            return Err("Unknown: touch-shift frames without retained marks".into());
        }
        if !(evidence.touch_exposure_seconds.is_finite() && evidence.touch_exposure_seconds > 0.0) || tick_atoms <= 0 {
            return Err("Unknown: no covered touch exposure".into());
        }
        let frames = evidence.touch_shift_marks.iter().try_fold(0_u64, |sum, (_, count)| sum.checked_add(*count))
            .ok_or("Unknown: touch shift count overflow")?;
        let rate = frames as f64 / evidence.touch_exposure_seconds;
        if !rate.is_finite() { return Err("Unknown: nonfinite touch shift rate".into()); }
        let mut marks = Vec::with_capacity(evidence.touch_shift_marks.len());
        for &([bid, ask], count) in &evidence.touch_shift_marks {
            if count == 0 { continue; }
            if bid % tick_atoms != 0 || ask % tick_atoms != 0 || (bid == 0 && ask == 0) {
                return Err("touch-shift mark is not a nonzero whole-tick change".into());
            }
            marks.push(([bid / tick_atoms, ask / tick_atoms], count as f64 / frames as f64));
        }
        Ok(Self { rate, marks })
    }
}

/// The forward law of the Official Mark: its update clock and, at an
/// update, its basis to the economic BBO mid (final design §2–§3: the joint
/// mark carries M; M only enters margin, accounting and Funding). From the
/// published receipt statistics (`mark_risk::MarkUpdateStatistics`, each
/// pair weighted exp(−η·age) at the published forgetting rate): the rate is
/// the weighted pairs over their weighted covered receipt intervals (the
/// venue's discrete update clock read as an exponential clock of the same
/// mean: the declared clock approximation), and each closing basis
/// 2M − (bid + ask) has its weighted share. The learner censors gaps before
/// forming either the arrival clock or the conditional distribution.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct MarkUpdateLaw {
    pub rate: f64,
    /// Doubled basis in units of 10^-MARK_EXACT_SCALE price atoms, with
    /// its share.
    pub bases: Vec<(i128, f64)>,
}

impl MarkUpdateLaw {
    pub(crate) fn of(statistics: Option<&crate::control::mark_risk::MarkUpdateStatistics>) -> Result<Self> {
        let statistics = statistics.ok_or("Unknown: no Official Mark receipt pairs")?;
        statistics.validate(statistics.through_sequence)?;
        let based: f64 = statistics.bases.iter().map(|(_, weight)| weight).sum();
        let rate = statistics.weight / statistics.seconds;
        if !rate.is_finite() || rate <= 0.0 {
            return Err("Unknown: invalid Official Mark update rate".into());
        }
        Ok(Self {
            rate,
            bases: statistics.bases.iter().map(|&(basis, weight)| (basis, weight / based)).collect(),
        })
    }

    fn visit(&self, bbo: [i64; 2], mut emit: impl FnMut(i128, f64)) -> Result<()> {
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mid = (i128::from(bbo[0]) + i128::from(bbo[1])).checked_mul(scale).ok_or("Official Mark basis overflow")?;
        let mut total = 0.;
        for &(basis, share) in &self.bases {
            let doubled = mid.checked_add(basis).ok_or("Official Mark overflow")?;
            if doubled <= 0 || doubled % 2 != 0 {
                return Err("Official Mark basis does not give a native Mark at this BBO".into());
            }
            if !(0.0..=1.0).contains(&share) { return Err("invalid Mark probability".into()); }
            total += share;
            emit(doubled / 2, share);
        }
        if (total - 1.).abs() > 64. * f64::EPSILON * self.bases.len().max(1) as f64 {
            return Err("event marks are not one law".into());
        }
        Ok(())
    }

    fn event(&self, bbo: [i64; 2], condition: usize) -> Result<PredictedEvent> {
        let mut marks = Vec::with_capacity(self.bases.len());
        self.visit(bbo, |exact_atoms, share| {
            marks.push(JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                probability: share,
                changes: vec![Change::OfficialMark { exact_atoms }],
                condition,
                phase: None,
                observed: true,
            });
        })?;
        Ok(PredictedEvent { rate: self.rate, marks })
    }
}

/// The price growth of the frozen law for the first-exit certificate
/// (`ProductionLaw::committed_boundary`). No deterministic price maximum
/// exists: a compound Poisson price can rise any number of times. What is
/// bounded is each event's rise and the rate of events that can rise:
///
/// Track the running price range, including the initial mid. A primary
/// move extends it by at most bid⁻ + ask⁺. Completion can additionally
/// vacate one side. Commands can only cause the latter outward move:
/// posting inside the spread is inward and advancing a phase changes
/// no price. Use separate dominating clocks for market and answer jumps.
/// Queue removals cannot vacate the last unheld lot. Reports, condition
/// decay and Mark changes do not move the BBO.
#[derive(Clone, Copy, Debug)]
struct PriceGrowth {
    basis: i128,
    sweep_atoms: i64,
    step_atoms: i64,
    // Single-print expansion and first two raw moments of packet size.
    packet: Option<(i64, [f64; 2])>,
    answer_step: i64,
    max_service: Option<u64>,
    side_rate: [f64; 2],
    static_print: bool,
    shift_rate: f64,
    answer_rate: f64,
    reduction_rate: f64,
    rate: f64,
}

// Packet counts, not label counts, weight the jump moments. A single
// shift uses one unit and so is dominated by the same K >= 1.
fn packet_moments(histogram: &[(u64, u64)]) -> Result<[f64; 2]> {
    let mut total = Interval::point(0.);
    let mut first = total;
    let mut second = total;
    for &(k, count) in histogram {
        if k == 0 || count == 0 { return Err("invalid packet support".into()); }
        let k = Interval::from_integer(k.into());
        let weight = Interval::from_integer(count.into());
        total = total.add(weight)?;
        first = first.add(k.mul(weight)?)?;
        second = second.add(k.square()?.mul(weight)?)?;
    }
    Ok([first.div_positive(total)?.upper, second.div_positive(total)?.upper])
}

// For the dominating marked clock E[S]=nu E[Y], E[S²]=E[S]²+nu E[Y²].
// Intersect each moment with the original worst-K bound. The FIFO
// restriction and the packet size need not be independent.
fn marked_bounds(nu: Interval, unit: f64, moments: [f64; 2]) -> Result<(Interval, Interval)> {
    let mean = nu.scale(moments[0])?.scale(unit)?;
    let second = mean.square()?.add(nu.scale(moments[1])?.mul(Interval::point(unit).square()?)?)?;
    Ok((mean, second))
}

#[test]
fn compound_jump_uses_raw_second_moment_and_packet_weights() {
    let moments = packet_moments(&[(1, 9), (11, 1)]).unwrap();
    // E[K] = 2, E[K²] = 13. A rate-time product of 3 and unit cost 2.
    let (m, s) = marked_bounds(Interval::point(3.), 2., moments).unwrap();
    assert!(m.upper >= 12. && m.upper < 12.000000001);
    assert!(s.upper >= 300. && s.upper < 300.000000001);
    assert!(packet_moments(&[(0, 1)]).is_err());
}

impl PriceGrowth {
    #[allow(clippy::too_many_arguments)]
    fn of(shift: &ShiftLaw, mark: &MarkUpdateLaw, response: &PriceResponse, condition: &[ConditionRow], aggressor: &[i8],
        phases: &[std::result::Result<PhaseLaw, String>; 3],
        depth: Option<&crate::control::model::DisposalDepthLaw>, tick: i64,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        work.charge(shift.marks.len().saturating_add(mark.bases.len()).saturating_add(condition.len()))?;
        let extension = |bid: i64, ask: i64| {
            ask.max(0).checked_sub(bid.min(0)).ok_or("Unknown: price range overflow")
        };
        let mut shift_up = 0_i64;
        for (delta, p) in &shift.marks {
            if *p > 0.0 { shift_up = shift_up.max(extension(delta[0], delta[1])?); }
        }
        let mut max_service = Some(1_u64);
        let mut static_print = true;
        let mut trade_up = 0_i64;
        for class in response.joint_classes.iter().flatten() {
            work.charge(class.aligned_marks.len().saturating_add(1))?;
            for (m, w) in &class.aligned_marks {
                if *w > 0.0 {
                    trade_up = trade_up.max(extension(m.bid_change_ticks, m.ask_change_ticks)?);
                    static_print &= m.bid_change_ticks == 0 && m.ask_change_ticks == 0
                        && m.price_offset_ticks == 0 && m.touch_quantities.is_none();
                    max_service = max_service.and_then(|previous| {
                        Some(previous.max(u64::try_from(m.ordinary_lots?).ok()?))
                    });
                }
            }
        }
        let Some(basis) = mark.bases.iter().try_fold(0_i128, |held, (basis, _)|
            basis.checked_abs().map(|b| held.max(b))) else { return Ok(None) };
        // Costs are total lot-ticks. Even assigning the entire adverse
        // cost to one filled lot bounds its execution above the mid.
        let mut worst = 0.0_f64;
        if let Some(depth) = depth {
            if depth.tick_atoms != tick { return Ok(None); }
            for side in depth.sides.iter().flatten() {
                work.charge(1)?;
                worst = worst.max(side.maximum_cost());
            }
        }
        if worst.ceil() >= i64::MAX as f64 { return Ok(None); }
        let sweep = worst.ceil() as i64;
        let Some(sweep_atoms) = sweep.checked_mul(tick) else { return Ok(None) };
        let Some(step_atoms) = shift_up.max(trade_up).checked_add(shift_up)
            .and_then(|ticks| ticks.checked_mul(tick)) else { return Ok(None) };
        // Λ̄: every clock that can move the ask, each at its largest rate
        // over the finite law tables (outward sums).
        let valid_rate = |rate: f64| rate.is_finite() && rate >= 0.0;
        if !valid_rate(shift.rate) || tick <= 0 { return Ok(None); }
        let mut trades = 0.0_f64;
        let mut side_rate = [0.0_f64; 2];
        for row in condition {
            if let ConditionRow::Built { trades: transitions, .. } = row {
                work.charge(transitions.len())?;
                if transitions.iter().any(|t| !valid_rate(t.rate)) { return Ok(None); }
                let mut rates = [Interval::point(0.0); 2];
                let total = transitions.iter().try_fold(Interval::point(0.0), |sum, transition| {
                    let side = match aggressor.get(transition.channel) {
                        Some(-1) => 0, Some(1) => 1,
                        _ => return Err("Unknown: missing trade side".into()),
                    };
                    rates[side] = rates[side].add(Interval::point(transition.rate))?;
                    sum.add(Interval::point(transition.rate))
                })?;
                for side in 0..2 { side_rate[side] = side_rate[side].max(rates[side].upper); }
                trades = trades.max(total.upper);
            }
        }
        let fastest = |law: &PhaseLaw| -> Result<f64> {
            law.phases.iter().try_fold(0.0_f64, |held, phase| {
                let total = phase.answer.iter().try_fold(Interval::point(0.0), |sum, rate| sum.add(Interval::point(*rate)))?;
                Ok::<_, String>(held.max(total.upper))
            })
        };
        let mut command = 0.0_f64;
        // The reference sends only Post and Cancel. A missing Amend
        // clock precludes inherited amendments (checked at the state),
        // but contributes no clock to a path that cannot issue one.
        for (op, law) in phases.iter().enumerate() {
            if op == 2 && law.is_err() {
                continue;
            }
            let Ok(law) = law else { return Ok(None) };
            if law.phases.iter().any(|p| !valid_rate(p.advance) || p.answer.iter().any(|&r| !valid_rate(r))) {
                return Ok(None);
            }
            command = command.max(fastest(law)?);
        }
        let Ok(post) = &phases[0] else { return Ok(None) };
        // shifts() sums a state-dependent subsequence in table order.
        // Bound the floating sum itself, even if normalization rounded up.
        let mut mass = Interval::point(0.0);
        for &(_, share) in &shift.marks {
            if !valid_rate(share) { return Ok(None); }
            mass = mass.add(Interval::point(share))?;
        }
        let shift_rate = Interval::point(shift.rate).mul(mass)?.upper;
        let rate = Interval::point(shift_rate).add(Interval::point(trades))?.upper;
        let answer_step = shift_up * tick;
        let answer_rate = Interval::point(command).scale(2.0)?.upper;
        let reduction_rate = fastest(post)?;
        if !rate.is_finite() || !answer_rate.is_finite() { return Ok(None); }
        Ok(Some(Self { basis, sweep_atoms, step_atoms, packet: None, rate, answer_step, answer_rate, reduction_rate, max_service, side_rate, static_print, shift_rate }))
    }
}

/// Before a shift, a flat touch order needs at least k queue/print
/// events (each print serves at most B lots). Count joins too: before
/// the kth event the displayed level cannot exceed its initial size
/// plus k-1. This bounds removal rates without treating a join as a fill.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FifoGate {
    events: u64,
    service: f64,
    removal: f64,
    addition: f64,
    shift: f64,
}

impl FifoGate {
    // The survival is increasing in the mean. At its upper endpoint,
    // p(k+n+1)/p(k+n) <= mu/(k+1). Use the same certified point mass
    // as uniformization. No fixed truncation order or work per queue lot.
    fn tail(mean: Interval, k: u64) -> Result<Interval> {
        use crate::control::value::{poisson_pmf, reward_moments::pmf_interval};
        let one = Interval::point(1.0);
        if k == 0 { return Ok(one); }
        if mean.upper == 0.0 { return Ok(Interval::point(0.0)); }
        let ratio = Interval::point(mean.upper).div_positive(Interval::from_integer(i128::from(k) + 1))?;
        if ratio.upper >= 1.0 { return Ok(one); }
        let mass = pmf_interval(poisson_pmf(k, mean.upper))?;
        let bound = mass.div_positive(one.sub(ratio)?)?;
        Ok(Interval::point(bound.upper.min(1.0)))
    }

    // For market count N use E[(N)_j 1_G] = nu^j P(G with j extra
    // points). Each inserted point may itself be a shift. Count that
    // possibility by union bound, without dividing by a small rate.
    fn restricted(self, t: Interval, nu: Interval) -> Result<[Interval; 3]> {
        let shift = t.scale(self.shift)?;
        let count = t.scale(self.service)?.add(t.scale(self.removal)?)?.add(t.scale(self.addition)?)?;
        let gate = |j| -> Result<Interval> {
            // A shift cannot execute the first maker fill. With no
            // inserted point, both a shift and an independent trade
            // are necessary on the exceptional path.
            let exceptional = if j == 0 { shift.mul(Interval::point(nu.upper.min(1.0)))? } else { shift };
            exceptional.add(Self::tail(count, self.events.saturating_sub(j))?)
        };
        let first = nu.mul(gate(1)?)?.add(shift)?.upper.min(nu.upper);
        let second = nu.square()?.mul(gate(2)?)?.add(nu.mul(shift)?.scale(2.0)?)?.upper.min(nu.square()?.upper);
        Ok([Interval::point(gate(0)?.upper.min(nu.upper).min(1.0)), Interval::point(first), Interval::point(second)])
    }
}

/// Pathwise growth is bounded by a constant plus independent dominating
/// market and command Poisson counts times their respective jump costs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CashGrowth {
    lower: f64,
    upper: f64,
    slope: f64,
    packet: Option<(f64, [f64; 2])>,
    rate: f64,
    answer_limit: Option<i128>,
    reduction_limit: i128,
    flat: bool,
    fifo: Option<FifoGate>,
    static_print: Option<(f64, i128, bool)>,
    no_shift: Option<Interval>,
    // A guaranteed mass settled before cutoff and its known cash. Set
    // only after the growth lookup, using the current queue, Post phases and Hawkes service floor.
    settled: Option<(f64, Interval)>,
    answer_slope: f64,
    answer_rate: f64,
    reduction_rate: f64,
}

impl CashGrowth {
    /// Full commitment from the decision root. Only the pathwise price
    /// increments survive the projection. No projected Poisson trade rate,
    /// FIFO discount, quiet-price mass or early completion is used here.
    fn continuous_moments(
        self, horizon: Interval, shift_rate: f64, counts: crate::control::condition::projection::Projection,
    ) -> Result<crate::control::value::reward_moments::RewardMoments> {
        let poisson = |rate: f64| -> Result<(Interval, Interval)> {
            let mean = horizon.scale(rate)?.max(Interval::point(0.));
            Ok((mean, mean.square()?.add(mean)?.sqrt()?))
        };
        let (shift, shift_rms) = poisson(shift_rate)?;
        let (answers, answers_rms) = poisson(self.answer_rate)?;
        let (reductions, reductions_rms) = poisson(self.reduction_rate)?;
        let expansion = |shifts: Interval, packets: f64, labels: f64| -> Result<Interval> {
            let worst = shifts.add(Interval::point(packets))?.scale(self.slope)?;
            Ok(match self.packet {
                Some((unit, _)) => worst.min(shifts.add(Interval::point(labels))?.scale(unit)?),
                None => worst,
            })
        };
        let drift = expansion(shift, counts.mean, counts.labels_mean)?
            .add(answers.add(reductions)?.scale(self.answer_slope)?)?;
        // Minkowski covers even perfectly correlated service and prices.
        let rms = Interval::point(self.lower.abs().max(self.upper.abs()))
            .add(expansion(shift_rms, counts.rms, counts.labels_rms)?)?
            .add(answers_rms.add(reductions_rms)?.scale(self.answer_slope)?)?;
        Ok(crate::control::value::reward_moments::RewardMoments {
            mean: Interval::new(self.lower.min(0.), self.upper.max(0.))?
                .add(Interval::new(-drift.upper, drift.upper)?)?,
            second: Interval::new(0., rms.square()?.upper)?,
        })
    }

    /// Moment bounds at any remaining duration up to the horizon.
    fn certificate(self, horizon: Interval) -> Result<crate::control::value::reward_moments::BoundaryCertificate> {
        use crate::control::value::reward_moments::{BoundaryCertificate, RewardMoments};
        horizon.validate()?;
        Interval::new(self.lower, self.upper)?;
        if horizon.lower < 0.0 || !self.rate.is_finite() || !self.slope.is_finite()
            || self.rate < 0.0 || self.slope < 0.0
        {
            return Err("Unknown: invalid first-exit growth law".into());
        }
        // For independent dominating Poisson clocks, variance adds.
        // The cross term is in the square of the total drift.
        let duration = Interval::point(horizon.upper);
        let nu = Interval::point(self.rate).mul(duration)?;
        // A price-moving reduction consumes at least one lot. Its
        // independent dominating count is capped pathwise even when
        // the venue permits repeated zero-fill attempts. Var(min(N,k))
        // <= Var(N) by the independent-copy variance identity.
        let reductions = Interval::point(self.reduction_rate).mul(duration)?;
        let limit = Interval::from_integer(self.reduction_limit);
        let answers = Interval::point(self.answer_rate).mul(duration)?;
        let (answer_mean, answer_variance) = match self.answer_limit {
            None => (answers, answers),
            Some(maximum) => {
                let ceiling = Interval::from_integer(maximum);
                (Interval::point(answers.upper.min(ceiling.upper)),
                    Interval::point(answers.upper.min(ceiling.square()?.upper)))
            }
        };
        let reduction_mean = Interval::point(reductions.upper.min(limit.upper));
        let reduction_variance = Interval::point(reductions.upper.min(limit.square()?.upper));
        let count = answer_mean.add(reduction_mean)?;
        let variance = answer_variance.add(reduction_variance)?;
        let jump = Interval::point(self.slope);
        let answer = Interval::point(self.answer_slope);
        let commands = answer.mul(count)?;
        let fixed = Interval::point(self.lower.abs().max(self.upper.abs())).add(commands)?;
        // No market event from flat implies no execution and no cash.
        // Condition only on independent dominating clocks, never on an
        // assumption of independence between a fill and the price path.
        let [active, first, second_factorial] = match self.fifo {
            Some(gate) if self.flat => gate.restricted(duration, nu)?,
            _ => [Interval::point(if self.flat { nu.upper.min(1.0) } else { 1.0 }), nu, nu.square()?],
        };
        let mut market = jump.mul(first)?;
        let mut market_second = jump.square()?.mul(second_factorial.add(first)?)?;
        if let Some((unit, moments)) = self.packet {
            let (mean, second) = marked_bounds(nu, unit, moments)?;
            market = market.min(mean);
            market_second = market_second.min(second);
        }
        // Keep the two endpoints distinct for inventory carried into
        // this state. The raw second moment still uses absolute growth.
        let directional = |variable: Interval| -> Result<Interval> {
            Interval::new(self.lower.min(0.0), self.upper.max(0.0))?.mul(active)?
                .add(Interval::new(-variable.upper, variable.upper)?)
        };
        let mut mean = directional(commands.mul(active)?.add(market)?)?;
        let mut second = fixed.square()?.add(answer.square()?.mul(variance)?)?.mul(active)?
            .add(fixed.mul(market)?.scale(2.0)?)?
            .add(market_second)?.upper;
        // With unchanged aligned touch prices a print can move the
        // best only on removing the last own lot. An unheld touch keeps
        // its last external lot. Charge at most one vacate per maker
        // fill, independently of the number of public prints. Shifts
        // still pay the full primary + completion cost.
        if let Some((rate, lots, shared)) = self.static_print {
            let shifts = duration.scale(rate)?;
            // With no cancellation before T, a vacate by fill and one
            // by cancellation spend distinct lots of the same potential.
            // Only protective reductions have a separate clock.
            let (mean_count, var) = if shared {
                (reduction_mean, reduction_variance)
            } else { (count, variance) };
            let retire = answer.mul(Interval::from_integer(lots).add(mean_count)?)?;
            let base = Interval::point(self.lower.abs().max(self.upper.abs())).add(retire)?;
            let shift_cash = jump.mul(shifts)?;
            let cap = directional(retire.mul(active)?.add(shift_cash)?)?;
            mean = Interval::new(mean.lower.max(cap.lower), mean.upper.min(cap.upper))?;
            second = second.min(base.square()?.add(answer.square()?.mul(var)?)?.mul(active)?
                .add(base.mul(shift_cash)?.scale(2.0)?)?
                .add(jump.square()?.mul(shifts.square()?.add(shifts)?)?)?.upper);
            if let Some(quiet) = self.no_shift {
                // E[1{J>0}] <= min(E[J],1). The adverse path has
                // |C| <= bound + jump*J, even after forced reversal.
                // Never multiply a conditional cash cost by an unrelated
                // execution probability on this path.
                let rare = Interval::point(shifts.upper.min(1.0));
                let bound = Interval::point(self.lower.abs().max(self.upper.abs()))
                    .add(answer.mul(Interval::from_integer(lots + self.reduction_limit))?)?;
                let extra = bound.mul(rare)?.add(shift_cash)?.upper;
                // Take exactly the certified submass, not an independent
                // draw. All other quiet paths retain the original interval,
                // including zero and the entire possible protection fee.
                // The exceptional shift allowance is never thinned.
                let (p, cash) = self.settled.unwrap_or((0.0, Interval::point(0.0)));
                let other = Interval::point(1.0).sub(Interval::point(p))?.probability()?;
                let remainder = active.min(Interval::point(other.upper));
                let tighter = quiet.mul(remainder)?.add(cash.scale(p)?)?
                    .add(Interval::new(-extra, extra)?)?;
                mean = Interval::new(mean.lower.max(tighter.lower), mean.upper.min(tighter.upper))?;
                let rare_square = bound.square()?.mul(rare)?
                    .add(bound.mul(shift_cash)?.scale(2.0)?)?
                    .add(jump.square()?.mul(shifts.square()?.add(shifts)?)?)?;
                second = second.min(quiet.square()?.mul(remainder)?.add(cash.square()?.scale(p)?)?.add(rare_square)?.upper);
            }
        }
        Ok(BoundaryCertificate { moments: RewardMoments {
            mean,
            second: Interval::new(mean.square()?.lower, second)?,
        } })
    }
}

/// The anchor of the relative price structure (A1.1–A1.2): the event
/// prediction of the frozen law is equivariant under a whole-tick
/// translation of every price coordinate (`joint_fill::PriceShift`), as
/// long as no positivity test of a price it reaches changes outcome. Every
/// law it reads is relative (shift and aligned marks, Mark bases to the
/// mid, depth and service by distance, the fill tilt by mid jumps, GTX by
/// the opposite best); the only absolute tests are a best above zero and a
/// doubled Mark above zero. One prediction moves the bid down at most
/// `down_ticks` (a primary move, a shift or a print's aligned move, plus
/// one vacated-best completion by a shift: 2·shift⁻ + aligned⁻) and reads
/// the Mark at the state's own BBO with the least basis `basis_floor`.
///
/// A state is predicted at its canonical anchor: translated so that its
/// bid sits at R = down_ticks + (bid − lowest own price)⁺ + mark margin
/// + 1 ticks, the least anchor at which no positivity test can fail; a
/// state whose own bid is below R is predicted where it is. Every state
/// with the same relative structure has the same canonical state and so
/// one shared template; reads translate it back. A template is shared
/// only between states that are exact translations of each other, so no
/// value is merged: the generator still forms every successor, cash,
/// liquidation and reaction at its own absolute prices.
#[derive(Clone, Copy, Debug)]
struct Translation {
    down_ticks: i64,
    basis_floor: i128,
}

impl Translation {
    fn of(shift: &ShiftLaw, mark: &MarkUpdateLaw, response: &PriceResponse) -> Option<Self> {
        let mut shift_down = 0_i64;
        for (delta, p) in &shift.marks {
            if *p > 0.0 { shift_down = shift_down.max(delta[0].checked_neg()?).max(delta[1].checked_neg()?); }
        }
        let mut trade_down = 0_i64;
        for class in response.joint_classes.iter().flatten() {
            for (m, w) in &class.aligned_marks {
                if *w > 0.0 {
                    trade_down = trade_down.max(m.bid_change_ticks.checked_neg()?).max(m.ask_change_ticks.checked_neg()?);
                }
            }
        }
        let down_ticks = shift_down.checked_mul(2)?.checked_add(trade_down)?;
        let basis_floor = mark.bases.iter().map(|(basis, _)| *basis).min().unwrap_or(0);
        Some(Self { down_ticks, basis_floor })
    }

    /// The canonical state of `state` and the translation back to it, or
    /// None where the state is predicted at its own prices.
    fn anchor(self, state: &ModelState, tick_atoms: i64, contract: &crate::contracts::Contract) -> Option<(ModelState, super::joint_fill::PriceShift)> {
        use super::joint_fill::{CommandKind, PriceShift};
        let core = &state.core;
        let Some([bid, _]) = core.economic_bbo_atoms else { return None };
        if bid <= 0 || tick_atoms <= 0 || bid % tick_atoms != 0 { return None; }
        let bid_ticks = bid / tick_atoms;
        let commands = core.pending.iter().flatten()
            .chain(core.deferred.iter().flatten().map(|deferred| &deferred.command))
            .chain(core.reduce.iter().map(|reduce| &reduce.command))
            .filter_map(|command| command.replacement.filter(|order| !(command.kind == CommandKind::Reduce && order.price_ticks == 0)))
            .map(|order| order.price_ticks);
        let lowest = core.orders.iter().flatten().map(|order| order.price_ticks)
            .chain(core.own_level.iter().flatten().map(|level| level.price_ticks))
            .chain(core.unreported.iter().flatten().map(|unreported| unreported.view.price_ticks))
            .chain(commands)
            .fold(bid_ticks, i64::min);
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let unit = i128::from(tick_atoms).checked_mul(scale)?.checked_mul(2)?;
        let deficit = self.basis_floor.checked_neg()?.max(0);
        let margin = i64::try_from(deficit / unit + i128::from(deficit % unit != 0)).ok()?;
        let anchor = self.down_ticks.checked_add(bid_ticks.checked_sub(lowest)?)?
            .checked_add(margin)?.checked_add(1)?;
        let offset = bid_ticks.checked_sub(anchor)?;
        if offset <= 0 { return None; }
        // The current Mark need not follow the next update's basis law.
        // If translation leaves its domain, use the original event key.
        let canonical = PriceShift { ticks: -offset, tick_atoms }.state(state.core, contract).ok()?;
        if canonical.official_mark_exact_atoms.is_some_and(|mark| mark <= 0) { return None; }
        Some((ModelState { core: canonical, ..*state }, PriceShift { ticks: offset, tick_atoms }))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ProductionLaw<'a> {
    pub condition: &'a [ConditionRow],
    pub response: &'a PriceResponse,
    /// The installed market law: its mark laws split a quantity range.
    pub market: &'a crate::joint::hawkes::Parameters,
    /// The aggressor side of each market law channel (+1 buyer, −1 seller).
    pub aggressor: &'a [i8],
    growth: Option<PriceGrowth>,
    translation: Option<Translation>,
    pub shift: &'a std::result::Result<ShiftLaw, String>,
    pub mark: &'a std::result::Result<MarkUpdateLaw, String>,
    /// Price atoms per tick: the BBO is in atoms, order prices in ticks.
    pub tick_atoms: i64,
    /// The removal law of the external queue ahead of an own order.
    pub queue: Option<&'a crate::control::model::QueueRemovalLaw>,
    pub service: &'a crate::control::model::ConditionalServiceLaw,
    /// Post, Cancel, Amend.
    pub phases: &'a [std::result::Result<PhaseLaw, String>; 3],
    /// The external depth a protective reduction sweeps (§5.2 disposal).
    pub disposal: Option<&'a crate::control::model::DisposalDepthLaw>,
    /// The external lots at a new best level.
    pub touch: Option<&'a crate::control::model::TouchDepthLaw>,
    /// The private report clock of own fills.
    pub report: Option<&'a crate::control::model::ReportDelayLaw>,
    /// The private fill price tilt θ (own bids, own asks; 1/(lot·tick)) the
    /// frozen model publishes (`ExecutionLaw::price_residual`): applied to
    /// every event's joint marks (`forecast::tilt_fill_marks`, final design
    /// §3 price: the private residual updates the same joint mark law);
    /// zero, the public law, until the Learner's window fit is identified.
    pub fill_tilt: [f64; 2],
    /// The most atoms an installation's level law took under this law
    /// (`untracked_level`; 1 for a followed level): the scale of the deep
    /// reactions' branching, for the run log (`OwnedProductionLaw::
    /// level_law_atoms`). None: not recorded.
    pub level_law_atoms: Option<&'a std::sync::atomic::AtomicUsize>,
    /// Where resolved trade transitions are kept for this law; None:
    /// resolved at every prediction.
    pub resolutions: Option<&'a TradeResolutions>,
    /// Retained predictions of this law across passes; None: none kept.
    pub predictions: Option<&'a PredictionMemo>,
    rates: &'a [Arc<[f64]>],
    template_hits: &'a std::sync::atomic::AtomicUsize,
    /// The first-exit certificates of this release build
    /// (`committed_boundary`); None: computed at every read.
    pub boundaries: Option<&'a BoundaryMemo>,
}

/// Exact inputs remaining after condition closure, price support and
/// commitments and the optional FIFO stopping barrier have been evaluated.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GrowthKey {
    fifo: Option<[u64; 4]>,
    passive_only: bool,
    single_switch: bool,
    touch: bool,
    mark: i128,
    bid: i64, ask: i64, cap: i64, floor: i64, max_mark: i64,
    purchases: i64, sales: i64, q: i64, cursor: usize,
    basis_low: Option<i128>,
}

/// Largest integer expansion of the price envelope certified free of
/// liquidation, or None if even the starting band cannot be certified.
/// Funding must be absent. Debit all fees to each surviving lot. This
/// deliberately overcharges multi-lot positions but remains valid after
/// any sequence of pro-rata reductions, additions and reversals.
/// The bound is per LOT, in integer settlement atoms, as in collateral_fill.
/// A partial reduction preserves an integer per-lot lower bound even after
/// flooring. A reversal resets the basis before the new opening.
fn solvent_radius(
    contract: &crate::contracts::Contract, basis_low: i128, q: i64, peak: i64, floor: i64, cap: i64,
    debit: impl Fn(i64) -> Option<i128>,
) -> Option<i64> {
    let lot = contract.units().lot;
    let leverage = i128::from(contract.account_policy.leverage);
    if lot <= 0 || leverage <= 0 || peak <= 0 || floor <= 0 || floor > cap { return None; }
    let held = i128::from(q).abs().checked_div(i128::from(lot))?;
    let prior = if held > 0 { basis_low.div_euclid(held) } else { i128::MAX };
    let first = contract.maintenance.first()?;
    if first.floor != 0 || first.cumulative != 0 { return None; }
    let safe = |dx: i64| -> Option<bool> {
        // Include one atom on both ends for the rounded official Mark.
        let lo = floor.checked_sub(dx)?.checked_sub(1)?;
        let hi = cap.checked_add(dx)?.checked_add(1)?;
        if lo <= 0 || contract.notional(hi, peak).ok()? >= first.cap { return Some(false); }
        let low = contract.notional(lo, lot).ok()?;
        let high = contract.notional(hi, lot).ok()?;
        let requirement = crate::risk::maintenance(high, &contract.maintenance).ok()?.checked_add(debit(hi)?)?;
        // At most n * ceil(rate * high) maintenance for n lots.
        let margin = low / leverage;
        let mut long = margin.checked_sub(high)?;
        let mut short = margin.checked_add(low)?;
        if q > 0 { long = long.min(prior); }
        if q < 0 { short = short.min(prior); }
        Some(long.checked_add(low)? > requirement && short.checked_sub(high)? > requirement)
    };
    if !safe(0)? { return None; }
    let (mut good, mut bad) = (0, floor);
    while bad - good > 1 {
        let mid = good + (bad - good) / 2;
        if safe(mid).unwrap_or(false) { good = mid; } else { bad = mid; }
    }
    Some(good)
}

/// The first-exit cash growth of each state under one release build
/// (`ProductionLaw::committed_boundary`): a function of the state and of
/// release inputs that do not change within the build (contract, Funding
/// schedule, disposal cutoff, fee schedules, contract), not of
/// H or of the piece; each horizon reads its moments from it
/// (`CashGrowth::certificate`). The expansion priority (`boundary_width`),
/// every candidate H and every piece read the one growth instead of
/// deriving it again.
#[derive(Default)]
pub(crate) struct BoundaryMemo {
    pub(crate) proofs: std::sync::Arc<ExitProofs>,
    pub(crate) reused_proofs: std::sync::atomic::AtomicUsize,
    derived: std::sync::Mutex<std::collections::BTreeMap<GrowthKey, CashGrowth>>,
    /// Per Funding cursor, the outward-rounded sum of the largest absolute
    /// signed rate of every settlement from it through the disposal cutoff
    /// (`funding_rate_tail`).
    funding_tail: std::sync::OnceLock<Vec<f64>>,
    condition_closed: std::sync::OnceLock<Vec<bool>>,
    completion: conditional::Completion,
}

/// Per Funding cursor c, an upper bound of Σ_{k ≥ c, t_k ≤ cutoff}
/// max(|r_k.lower|, |r_k.upper|), summed with outward rounding from the
/// last settlement back: the release's calendar read once, not per state.
fn funding_rate_tail(release: &crate::control::publication::ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<Vec<f64>> {
    let count = release.funding.len().checked_add(1).ok_or("funding tail overflow")?;
    crate::control::inventory::reserve_solver_items::<f64>(work, count)?;
    let mut tail = vec![0.0; count];
    for (cursor, settlement) in release.funding.iter().enumerate().rev() {
        let rate = if settlement.at_ns <= release.cutoff_ns {
            settlement.rate.validate()?;
            settlement.rate.lower.abs().max(settlement.rate.upper.abs())
        } else { 0.0 };
        tail[cursor] = Interval::point(tail[cursor + 1]).add(Interval::point(rate))?.upper;
    }
    Ok(tail)
}

/// A maximum over built leaves dominates a continuation only if every
/// positive-rate successor stays in those leaves. Propagate holes backwards
/// once per frozen chain. Deterministic decay crossings within the
/// release horizon are merged before construction, never read as rates.
fn closed_conditions(rows: &[ConditionRow], work: &mut dyn SolverWork) -> Result<Vec<bool>> {
    use crate::control::inventory::{reserve_solver_items, vec_heap, with_workspace};
    with_workspace(work, vec_heap, |work| {
        // Count reverse edges before allocating. Separate growing vectors
        // for each successor used to leave spare capacity unaccounted.
        let n = rows.len();
        reserve_solver_items::<usize>(work, n.checked_add(1).ok_or("condition shape overflow")?)?;
        reserve_solver_items::<usize>(work, n)?;
        reserve_solver_items::<bool>(work, n)?;
        let mut offsets = vec![0usize; n + 1];
        let mut closed = vec![true; n];
        let mut holes = Vec::with_capacity(n);
        for (i, row) in rows.iter().enumerate() {
            if let ConditionRow::Built { trades, .. } = row {
                work.charge(trades.len().saturating_add(1))?;
                for t in trades {
                    if t.rate == 0.0 { continue; }
                    if !t.rate.is_finite() || t.rate < 0.0 || t.successor >= n {
                        closed[i] = false;
                        continue;
                    }
                    offsets[t.successor] += 1;
                }
            } else {
                closed[i] = false;
            }
            if !closed[i] { holes.push(i); }
        }
        for j in 1..=n {
            offsets[j] = offsets[j].checked_add(offsets[j - 1]).ok_or("condition edge overflow")?;
        }
        reserve_solver_items::<usize>(work, offsets[n])?;
        let mut incoming = vec![0usize; offsets[n]];
        // Each end cursor becomes the start of its own incoming slice.
        for (i, row) in rows.iter().enumerate() {
            if let ConditionRow::Built { trades, .. } = row {
                work.charge(trades.len())?;
                for t in trades {
                    if t.rate.is_finite() && t.rate > 0.0 && t.successor < n {
                        offsets[t.successor] -= 1;
                        incoming[offsets[t.successor]] = i;
                    }
                }
            }
        }
        while let Some(j) = holes.pop() {
            let predecessors = &incoming[offsets[j]..offsets[j + 1]];
            work.charge(predecessors.len().saturating_add(1))?;
            for &i in predecessors {
                if std::mem::replace(&mut closed[i], false) { holes.push(i); }
            }
        }
        Ok(closed)
    })
}

/// Admit optional memo entries outside the map lock. Host admission may
/// yield to foreground work. A competing insertion may change the node
/// estimate in the meantime, in which case skip this cache write.
fn cache_entry<K: Ord, V>(
    map: &std::sync::Mutex<std::collections::BTreeMap<K, V>>, key: K,
    extra: usize, value: impl FnOnce() -> V, work: &mut dyn SolverWork,
) -> Result<()> {
    use crate::control::inventory::tree_bytes;
    let before = work.refusals();
    if before.count != before.handled { return Ok(()); }
    let len = map.lock().map_err(|_| "event cache poisoned")?.len();
    let node = tree_bytes::<K, V>(len + 1) - tree_bytes::<K, V>(len);
    let bytes = (node as usize).saturating_add(extra);
    if bytes > 0 {
        if work.memory_left().is_some_and(|left| left < bytes as u64) { return Ok(()); }
        if let Err(reason) = work.reserve_memory(bytes) {
            if !work.refused_since(before) { return Err(reason); }
            work.recovered();
            return Ok(());
        }
    }
    let mut entries = map.lock().map_err(|_| "event cache poisoned")?;
    if entries.len() == len && let std::collections::btree_map::Entry::Vacant(slot) = entries.entry(key) {
        slot.insert(value());
    } else {
        drop(entries);
        work.release_scratch(bytes as u64);
    }
    Ok(())
}

impl BoundaryMemo {
    fn read(&self, key: &GrowthKey) -> Option<CashGrowth> {
        self.derived.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key).copied()
    }

    fn keep(&self, key: GrowthKey, growth: CashGrowth, work: &mut dyn SolverWork) -> Result<()> {
        cache_entry(&self.derived, key, 0, || growth, work)
    }
}

/// The condition chain of one frozen market law and its exposure evidence
/// (`condition::build_evidence_rows`): a pure function of the two, built
/// once and read by every decision and release of the model. Not
/// journaled: it is rebuilt from the model after a restart.
#[derive(Debug, Default)]
pub(crate) struct ConditionCache {
    built: std::sync::Mutex<Option<std::sync::Arc<CachedCondition>>>,
    /// The event predictions of the one law releases are currently solved
    /// under, kept across passes (`PredictionMemo`).
    predictions: std::sync::Mutex<Option<(String, std::sync::Arc<PredictionMemo>)>>,
    /// The state-independent laws derived from the frozen model of the
    /// current law identity (`FrozenLaws`), shared by every release build
    /// and every decision's fill forecast under it.
    frozen: std::sync::Mutex<Option<(String, std::sync::Arc<FrozenLaws>)>>,
}

/// What `ProductionLaw::from_model` derives from the frozen model, Official
/// Mark evidence and tick alone: the channel aggressors, the command phase
/// laws, the BBO shift and Mark update laws and their price growth. A
/// pure function of `law_identity`; derived once per identity.
pub(crate) struct FrozenLaws {
    pub(crate) template_identity: String,
    rates: Vec<Arc<[f64]>>,
    aggressor: Vec<i8>,
    pub(crate) phases: [std::result::Result<PhaseLaw, String>; 3],
    shift: std::result::Result<ShiftLaw, String>,
    mark: std::result::Result<MarkUpdateLaw, String>,
    growth: Option<PriceGrowth>,
    translation: Option<Translation>,
}

// Both outcomes are shared. Materialize the caller's error string only
// after releasing the map lock.
type CachedResult<T> = std::result::Result<std::sync::Arc<T>, std::sync::Arc<str>>;

/// Immutable physical marks and the first trade event offset. Discard
/// on changes to support or mark laws and on memory pressure. The full
/// law's current rates are rebound even when a prior pass was interrupted.
#[derive(Debug, Default)]
pub(crate) struct PredictionMemo {
    states: std::sync::Mutex<std::collections::BTreeMap<ModelState, MemoEntry>>,
    /// The most atoms an installation's level law took under this law.
    level_law_atoms: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
pub(crate) struct ExitProofs(std::sync::Mutex<CertificateCache>);

type ExitProof = crate::control::value::reward_moments::BoundaryCertificate;

// Only memoize the pure numerical map (growth, remaining time) -> moments.
// Never cache eligibility, a price, a decision, or a validity deadline.
// Re-derive growth under the new account, fee and calendar cut before lookup.
// Equality includes FIFO, static print constraints and all rate/size bounds.
#[derive(Debug, Default)]
struct CertificateCache {
    entries: Vec<(CashGrowth, Interval, ExitProof)>,
    cursor: usize,
}

impl CertificateCache {
    fn evaluate(&mut self, growth: CashGrowth, horizon: Interval, work: &mut dyn SolverWork)
        -> Result<(ExitProof, bool)>
    {
        if let Some((_, _, proof)) = self.entries.iter().rev()
            .find(|(g, h, _)| *h == horizon && *g == growth)
        {
            return Ok((*proof, true));
        }
        let proof = growth.certificate(horizon)?;
        // Bound retained storage independently of trading activity. Eviction
        // can only cause recomputation. Never retain a failed evaluation.
        const SLOTS: usize = 64;
        if self.entries.is_empty() {
            let bytes = SLOTS * std::mem::size_of::<(CashGrowth, Interval, ExitProof)>();
            if work.memory_left().is_some_and(|n| n < bytes as u64) {
                return Ok((proof, false));
            }
            work.reserve(bytes)?;
            self.entries.try_reserve_exact(SLOTS).map_err(|_| "exit proof allocation failed")?;
        }
        if self.entries.len() < SLOTS {
            self.entries.push((growth, horizon, proof));
        } else {
            self.entries[self.cursor] = (growth, horizon, proof);
            self.cursor = (self.cursor + 1) % SLOTS;
        }
        Ok((proof, false))
    }
}

#[derive(Debug)]
struct MemoEntry {
    used: bool,
    first: usize,
    result: CachedResult<Vec<PredictedEvent>>,
}

impl PredictionMemo {
    /// Only templates used by the previous pass enter the next pass.
    /// Removing an entry cannot revoke an Arc held by an active reader.
    pub(crate) fn begin_pass(&self) -> Result<usize> {
        let mut states = self.states.lock().map_err(|_| "prediction memo poisoned")?;
        states.retain(|_, entry| std::mem::take(&mut entry.used));
        Ok(states.len())
    }
}

#[derive(Debug)]
struct CachedCondition {
    parameters: crate::joint::hawkes::Parameters,
    // The input points are already owned by chain.0.stays.
    through: crate::control::model::Watermark,
    parameters_sha256: String,
    covered_seconds: f64,
    evidence_partition: Option<crate::control::condition::ConditionPartition>,
    partition: crate::control::condition::ConditionPartition,
    chain: std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>,
}

impl std::fmt::Debug for FrozenLaws {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FrozenLaws")
            .field("aggressor", &self.aggressor)
            .field("phases", &self.phases)
            .field("shift", &self.shift)
            .field("mark", &self.mark)
            .field("growth", &self.growth)
            .field("translation", &self.translation)
            .finish()
    }
}

impl ConditionCache {
    /// The frozen laws of `key`: the retained ones when the key is the
    /// same, otherwise derived by `derive` and retained.
    fn frozen(&self, key: String, derive: impl FnOnce() -> Result<FrozenLaws>) -> Result<std::sync::Arc<FrozenLaws>> {
        let held = self.frozen.lock().map_err(|_| "frozen law cache poisoned")?;
        if let Some((current, laws)) = held.as_ref()
            && *current == key
        {
            return Ok(laws.clone());
        }
        drop(held);
        let laws = std::sync::Arc::new(derive()?);
        let mut held = self.frozen.lock().map_err(|_| "frozen law cache poisoned")?;
        if let Some((current, cached)) = held.as_ref() && *current == key {
            return Ok(cached.clone());
        }
        let old = held.replace((key, laws.clone()));
        drop(held);
        drop(old);
        Ok(laws)
    }

    /// The prediction memo of the mark support identified by `key`: the retained
    /// one when the key is the same, otherwise a new one replacing it.
    pub(crate) fn predictions(&self, key: String) -> Result<std::sync::Arc<PredictionMemo>> {
        let mut held = self.predictions.lock().map_err(|_| "prediction cache poisoned")?;
        if let Some((current, memo)) = held.as_ref()
            && *current == key
        {
            return Ok(memo.clone());
        }
        let memo = std::sync::Arc::new(PredictionMemo::default());
        let old = held.replace((key, memo.clone()));
        drop(held);
        drop(old);
        Ok(memo)
    }

    /// Release the retained predictions (a pass was refused memory).
    pub(crate) fn release_predictions(&self, refused: &std::sync::Arc<PredictionMemo>) {
        if let Ok(mut held) = self.predictions.lock()
            && held.as_ref().is_some_and(|(_, memo)| std::sync::Arc::ptr_eq(memo, refused))
        {
            let old = held.take();
            drop(held);
            drop(old);
        }
    }

    /// The chain of `parameters` at `exposure` on `partition`: the cached
    /// one when all three are equal to those it was built from, otherwise
    /// built and cached.
    pub(crate) fn chain(
        &self,
        parameters: &crate::joint::hawkes::Parameters,
        exposure: &crate::control::model::ConditionalExposureEvidence,
        partition: &crate::control::condition::ConditionPartition,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>> {
        let snapshot = self.built.lock().map_err(|_| "condition cache poisoned")?.clone();
        if let Some(cached) = snapshot.as_ref()
            && exposure.complete && cached.through == exposure.through
            && cached.parameters_sha256 == exposure.parameters_sha256
            && cached.covered_seconds == exposure.covered_seconds
            && cached.partition == *partition && cached.evidence_partition == exposure.partition
            && cached.parameters == *parameters && cached.chain.0.stays == exposure.points
        {
            return Ok(cached.chain.clone());
        }
        // Release only the version we compared, before allocating its
        // successor. Active readers hold their own immutable references.
        if let Some(previous) = snapshot {
            let mut built = self.built.lock().map_err(|_| "condition cache poisoned")?;
            if built.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &previous)) {
                *built = None;
            }
            drop(built);
            drop(previous);
        }
        let chain = std::sync::Arc::new(crate::control::condition::build_evidence_rows(parameters, exposure, partition, work)?);
        let replacement = std::sync::Arc::new(CachedCondition {
            parameters: parameters.clone(), through: exposure.through.clone(),
            parameters_sha256: exposure.parameters_sha256.clone(), covered_seconds: exposure.covered_seconds,
            evidence_partition: exposure.partition.clone(), partition: partition.clone(), chain: chain.clone(),
        });
        // A concurrent builder may have published another version. Never
        // evict it on the strength of an older miss.
        let mut built = self.built.lock().map_err(|_| "condition cache poisoned")?;
        if built.is_none() {
            *built = Some(replacement);
        }
        drop(built);
        Ok(chain)
    }
}

/// The state-independent part of one trade transition (row, index) of a
/// condition chain: each covered quantity's aligned marks and mark mass,
/// the unbounded range's unobserved mass beyond its largest print, and the
/// covered mass. A pure function of the transition, the price response and
/// the mark law, so it is resolved once per law instead of once per state
/// the transition is predicted from; the FIFO-saturated tail successor
/// depends on the state and is formed where it is read.
#[derive(Debug)]
pub(crate) struct ResolvedTransition {
    entries: Vec<(i64, crate::joint::response::AlignedTradeShares, f64)>,
    unobserved: Option<(i64, f64)>,
    covered: f64,
    missing: f64,
}

/// Leaf-level evidence for the state-dependent FIFO test. Each side
/// must saturate *every* positive unbounded transition on that side.
#[derive(Debug, Clone, Copy)]
struct GapSupport {
    fixed: bool,
    saturated_through: [u64; 2],
}

impl GapSupport {
    fn missing(self, state: &ModelState) -> bool {
        self.fixed || (0..2).any(|side| service_cap(state, side) > self.saturated_through[side])
    }
}

/// Resolved trade transitions of one law, by (condition leaf, transition).
#[derive(Debug, Default)]
pub(crate) struct TradeResolutions {
    gaps: std::sync::Mutex<std::collections::BTreeMap<usize, GapSupport>>,
    resolved: std::sync::Mutex<std::collections::BTreeMap<(usize, usize), CachedResult<ResolvedTransition>>>,
}

pub(crate) struct OwnedProductionLaw<'a> {
    pub chain: std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>,
    pub response: &'a PriceResponse,
    pub market: &'a crate::joint::hawkes::Parameters,
    pub(crate) frozen: std::sync::Arc<FrozenLaws>,
    pub tick_atoms: i64,
    pub queue: Option<&'a crate::control::model::QueueRemovalLaw>,
    pub service: &'a crate::control::model::ConditionalServiceLaw,
    pub disposal: Option<&'a crate::control::model::DisposalDepthLaw>,
    pub touch: Option<&'a crate::control::model::TouchDepthLaw>,
    pub report: Option<&'a crate::control::model::ReportDelayLaw>,
    pub fill_tilt: [f64; 2],
    /// The most atoms an installation's level law took under every law
    /// this one lent (`ProductionLaw::level_law_atoms`).
    pub level_law_atoms: std::sync::atomic::AtomicUsize,
    /// Every lent law's resolved trade transitions (`ProductionLaw::trades`).
    pub resolutions: TradeResolutions,
    /// The prediction memo this law reads and fills (`attach_predictions`).
    pub predictions: Option<std::sync::Arc<PredictionMemo>>,
    pub template_hits: std::sync::atomic::AtomicUsize,
    /// The first-exit certificates of this build (`BoundaryMemo`).
    pub boundaries: BoundaryMemo,
    /// `law_identity` of this law, when it was built through a cache.
    pub identity: Option<String>,
}

impl OwnedProductionLaw<'_> {
    /// The frozen template identity selects event marks, never rates.
    pub(crate) fn attach_predictions(&mut self, memo: std::sync::Arc<PredictionMemo>) {
        self.level_law_atoms.fetch_max(memo.level_law_atoms.load(std::sync::atomic::Ordering::Relaxed), std::sync::atomic::Ordering::Relaxed);
        self.predictions = Some(memo);
    }

    pub(crate) fn as_law(&self) -> ProductionLaw<'_> {
        ProductionLaw {
            condition: &self.chain.1,
            response: self.response,
            market: self.market,
            aggressor: &self.frozen.aggressor,
            growth: self.frozen.growth,
            translation: self.frozen.translation,
            shift: &self.frozen.shift,
            mark: &self.frozen.mark,
            tick_atoms: self.tick_atoms,
            queue: self.queue,
            service: self.service,
            phases: &self.frozen.phases,
            disposal: self.disposal,
            touch: self.touch,
            report: self.report,
            fill_tilt: self.fill_tilt,
            level_law_atoms: Some(&self.level_law_atoms),
            resolutions: Some(&self.resolutions),
            predictions: self.predictions.as_deref(),
            rates: &self.frozen.rates,
            template_hits: &self.template_hits,
            boundaries: Some(&self.boundaries),
        }
    }
}

impl<'a> ProductionLaw<'a> {
    /// Construct the event law exclusively from a frozen market model and
    /// its parameter-bound, complete stay-time evidence.
    pub(crate) fn from_model(
        model: &'a crate::control::model::Model,
        mark: &'a crate::control::mark_risk::OfficialMarkRiskEvidence,
        tick_atoms: i64,
        lot_atoms: i64,
        partition: &crate::control::condition::ConditionPartition,
        cache: Option<&ConditionCache>,
        work: &mut dyn SolverWork,
    ) -> Result<OwnedProductionLaw<'a>> {
        model.execution.check_depth_units(tick_atoms, lot_atoms)?;
        if !model.built_through.covers(&model.market.conditional_exposure.through) {
            return Err("Unknown: condition exposure is outside the frozen model cut".into());
        }
        if let Some(reason) = &mark.price_response_unavailable {
            return Err(format!("Unknown: conditional price response: {reason}"));
        }
        let response = mark.price_response.as_ref()
            .ok_or("Unknown: no conditional price response")?;
        let chain = match cache {
            Some(cache) => cache.chain(&model.market.parameters, &model.market.conditional_exposure, partition, work)?,
            None => std::sync::Arc::new(crate::control::condition::build_evidence_rows(
                &model.market.parameters, &model.market.conditional_exposure, partition, work,
            )?),
        };
        if response.market_parameters_sha256 != model.market.parameters_sha256 {
            return Err("conditional price response belongs to another frozen market law".into());
        }
        let queue = model.execution.queue_removal.as_ref();
        let mut derive = || -> Result<FrozenLaws> {
            // Only trade channels have a joint mark in the model state. A book,
            // reference or Mark channel changes coordinates the state does not
            // carry (the visible depth), and a book removal would count the
            // queue-ahead removal law a second time: Unknown, not a mapping.
            let aggressor = model.market.parameters.channels.iter().map(|channel| {
                match channel.kind {
                    crate::joint::hawkes::EventKind::ConsumeAsk => Ok(1),
                    crate::joint::hawkes::EventKind::ConsumeBid => Ok(-1),
                    kind => Err(format!("Unknown: Hawkes channel {kind:?} has no joint mark in the model state")),
                }
            }).collect::<Result<Vec<_>>>()?;
            let phases = [
                crate::control::model::CommandOperation::Post,
                crate::control::model::CommandOperation::Cancel,
                crate::control::model::CommandOperation::Amend,
            ].map(|operation| {
                model.execution.confirmation_latency.as_ref()
                    .ok_or_else(|| "Unknown: no command resolution law".to_string())
                    .and_then(|latency| PhaseLaw::of(latency, operation, latency.phase_breakpoints(operation)).map_err(|reason| unknown(&reason)))
            });
            let shift = ShiftLaw::of(&model.execution.evidence, tick_atoms).map_err(|reason| unknown(&reason));
            let mark = MarkUpdateLaw::of(mark.mark_updates.as_ref()).map_err(|reason| unknown(&reason));
            let mut growth = match (&shift, &mark) {
                (Ok(shifts), Ok(marks)) => PriceGrowth::of(shifts, marks, response, &chain.1, &aggressor, &phases,
                    model.execution.disposal_depth.as_ref(), tick_atoms, work)?,
                _ => None,
            };
            if let Some(envelope) = &mut growth {
                for channel in &model.market.parameters.channels {
                    work.charge(channel.marks.bins.len().saturating_add(1))?;
                    if channel.marks.tail_probability != 0.0 {
                        envelope.max_service = None;
                    }
                    for bin in &channel.marks.bins {
                        envelope.max_service = envelope.max_service.and_then(|m| Some(m.max(u64::try_from(bin.upper).ok()?)));
                    }
                }
            }
            if let Some((k, _)) = model.market.parameters.packet_sizes.last().copied().filter(|x| x.0 > 1)
                && let Some(envelope) = &mut growth
            {
                envelope.max_service = envelope.max_service.and_then(|m| m.checked_mul(k));
                // A private tilt can change the conditional mixture.
                // Retain worst-K in that case and for an already stopped
                // packet (selection into a stop can depend on its size).
                if !model.execution.price_residual.identified || model.execution.price_residual.tilt == [0.; 2] {
                    work.charge(model.market.parameters.packet_sizes.len())?;
                    envelope.packet = Some((envelope.step_atoms, packet_moments(&model.market.parameters.packet_sizes)?));
                }
                envelope.step_atoms = envelope.step_atoms.checked_mul(i64::try_from(k).map_err(|_| "packet too large")?)
                    .ok_or("compound price envelope overflow")?;
                // A packet can serve either side even if its first label
                // belongs to the other. Count the entire packet clock.
                envelope.side_rate = [envelope.rate; 2];
            }
            let translation = match (&shift, &mark) {
                (Ok(shifts), Ok(marks)) => Translation::of(shifts, marks, response),
                _ => None,
            };
            // Only release solves attach a memo. Keep full law identity
            // for the generator, coefficients, exit proofs and publication.
            let (template_identity, rates) = if cache.is_some() {
                let channels = model.market.parameters.channels.iter()
                    .map(|c| (c.kind, &c.marks)).collect::<Vec<_>>();
                let (support, mut rates) = template_support(&chain.1, work)?;
                let sizes = &model.market.parameters.packet_sizes;
                // Label probabilities depend on rate ratios. Until they
                // are re-proved, only identical rates share compound marks.
                let mixture = packet_template(sizes, &mut rates)?;
                let key = crate::joint::controller::fingerprint(&(
                    tick_atoms, channels, &response.joint_classes, &mark, &shift, &phases,
                    queue, &model.execution.service, &model.execution.disposal_depth,
                    &model.execution.touch_depth, &model.execution.report_delay,
                    &model.execution.price_residual, support, sizes, (mixture, model.market.parameters.shared_direction),
                ))?;
                (key, rates)
            } else { (String::new(), Vec::new()) };
            Ok(FrozenLaws { aggressor, phases, shift, mark, growth, translation, template_identity, rates })
        };
        let identity = cache.map(|_| law_identity(model, mark, tick_atoms, partition)).transpose()?;
        let frozen = match (cache, &identity) {
            (Some(cache), Some(identity)) => cache.frozen(identity.clone(), derive)?,
            _ => std::sync::Arc::new(derive()?),
        };
        Ok(OwnedProductionLaw {
            frozen,
            chain,
            response,
            market: &model.market.parameters,
            tick_atoms,
            queue,
            service: &model.execution.service,
            disposal: model.execution.disposal_depth.as_ref(),
            touch: model.execution.touch_depth.as_ref(),
            report: model.execution.report_delay.as_ref(),
            fill_tilt: if model.execution.price_residual.identified { model.execution.price_residual.tilt } else { [0.0; 2] },
            level_law_atoms: std::sync::atomic::AtomicUsize::new(0),
            resolutions: TradeResolutions::default(),
            predictions: None,
            template_hits: std::sync::atomic::AtomicUsize::new(0),
            boundaries: BoundaryMemo::default(),
            identity,
        })
    }
}

// A mixed packet law already stores singleton rates times P(K=1)
// followed by the compound clock. Its complete rate vector is part
// of the cache key, so no event may be rebound on a hit.
fn packet_template(sizes: &[(u64,u64)], rates: &mut [Arc<[f64]>]) -> Result<Option<String>> {
    if sizes.last().is_none_or(|p| p.0 <= 1) { return Ok(None); }
    let identity = crate::joint::controller::fingerprint(&rates)?;
    for row in rates { *row = Arc::default(); }
    Ok(Some(identity))
}

#[cfg(test)]
#[test]
fn mixed_packet_cache_preserves_split_clocks() {
    let mut rates = [Arc::<[f64]>::from([2., 6.])];
    assert_eq!(packet_template(&[(1,1)], &mut rates).unwrap(), None);
    assert_eq!(&*rates[0], &[2.,6.]);
    let id = packet_template(&[(1,3),(2,1)], &mut rates).unwrap().unwrap();
    let clocks = [1.5,4.5,2.];
    let rebound = std::array::from_fn::<_,3,_>(|i| rates[0].get(i).copied().unwrap_or(clocks[i]));
    assert_eq!(rebound, clocks);
    let mut other = [Arc::<[f64]>::from([6., 2.])];
    assert_ne!(packet_template(&[(1,3),(2,1)], &mut other).unwrap().unwrap(), id);
}

// Match exactly the event order in trades() and predict_state(). Only
// positive trade rates emit an event. A zero crossing changes support.
// Include destinations and quantities even if the event count is unchanged.
fn template_support(rows: &[ConditionRow], work: &mut dyn SolverWork) -> Result<(String, Vec<Arc<[f64]>>)> {
    type Trade = (usize, i64, (i64, Option<i64>), usize);
    type Shape = Option<(Vec<Trade>, Vec<usize>)>;
    use crate::control::inventory::reserve_solver_items;
    reserve_solver_items::<(Shape, Arc<[f64]>)>(work, rows.len())?;
    let mut shapes: Vec<Shape> = Vec::with_capacity(rows.len());
    let mut rates = Vec::with_capacity(rows.len());
    for row in rows {
        let ConditionRow::Built { trades, decay, .. } = row else {
            shapes.push(None);
            rates.push(Arc::<[f64]>::from([]));
            continue;
        };
        work.charge(trades.len().saturating_add(decay.len()).saturating_add(1))?;
        reserve_solver_items::<Trade>(work, trades.len())?;
        reserve_solver_items::<usize>(work, decay.len())?;
        reserve_solver_items::<f64>(work, trades.len().saturating_add(decay.len()).saturating_mul(2))?;
        let mut keys = Vec::with_capacity(trades.len());
        let mut current = Vec::with_capacity(trades.len() + decay.len());
        for t in trades.iter().filter(|t| t.rate > 0.) {
            keys.push((t.channel, t.offset, t.quantity, t.successor));
            current.push(t.rate);
        }
        shapes.push(Some((keys, decay.iter().map(|x| x.0).collect())));
        // A crossing is a time, never a rate to rebind.
        rates.push(current.into());
    }
    Ok((crate::joint::controller::fingerprint(&shapes)?, rates))
}

/// Everything `ProductionLaw::from_model` reads, as one identity: the
/// model (its SHA-256 covers market, execution and support laws), the
/// Official Mark evidence's price response and update statistics, the tick
/// and the condition partition. Equal identities give equal predictions.
pub(crate) fn law_identity(
    model: &crate::control::model::Model,
    mark: &crate::control::mark_risk::OfficialMarkRiskEvidence,
    tick_atoms: i64,
    partition: &crate::control::condition::ConditionPartition,
) -> Result<String> {
    crate::joint::controller::fingerprint(&(
        model.sha256()?, &mark.price_response, &mark.price_response_unavailable, &mark.mark_updates, tick_atoms, partition,
    ))
}

impl ProductionLaw<'_> {
    /// The events of the reduction slot (`State::reduce`): unanswered, its
    /// new-order answer clock at the slot's phase — the accepting answers
    /// (outcomes 0 and 1) execute it (`reduction_marks`), the rejecting one
    /// resolves it, ageing moves the phase (latent); executed, its report
    /// (`reduction_settlement`). A reduction is a new order
    /// (immediate-or-cancel) on the same endpoint as Post: the Post answer
    /// law (declared: the venue answers both new-order kinds alike).
    fn reduction(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        let Some(reduce) = state.core.reduce else { return Ok(()) };
        if let Some(event) = reduction_settlement(state, self.report)? {
            out.push(event);
            return Ok(());
        }
        let law = self.phases[0].as_ref().map_err(|reason| unknown(reason))?;
        let current = law.phases.get(usize::from(reduce.phase)).ok_or("reduction phase outside its law")?;
        let mark = |changes: Vec<Change>, observed: bool| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
            probability: 1.0, changes, condition: state.core.market, phase: None, observed,
        };
        let accept = current.answer[0] + current.answer[1];
        if accept > 0.0 {
            out.push(PredictedEvent {
                rate: accept,
                marks: reduction_marks(state, self.disposal, self.touch, self.tick_atoms, self.report, work)?,
            });
        }
        if current.answer[2] > 0.0 {
            out.push(PredictedEvent { rate: current.answer[2], marks: vec![mark(vec![Change::Resolve {
                side: reduce.side, command: reduce.command.id, effect: Effect::Reject,
            }], true)] });
        }
        if current.advance > 0.0 {
            let phase = reduce.phase.checked_add(1).ok_or("reduction phase overflow")?;
            out.push(PredictedEvent { rate: current.advance, marks: vec![mark(vec![Change::ReducePhase { phase }], false)] });
        }
        Ok(())
    }
}

/// The execution of a protective reduction at its answer, its size first
/// capped at the actual position (reduce-only; the Trader may not yet have
/// seen every fill, and the touch rule takes no inventory, so the cap comes
/// first on both paths):
///
/// * a market reduction sweeps the disposal depth law, f = min(lots, D),
///   one mark per f with its expected cost;
/// * a touch-limit IOC fills by the one disposal rule
///   (`terminal::touch_limit_fill`), the rest expiring: at the opposite
///   best, and, when that best improved past the limit and the order is
///   larger than it, at the one next non-empty level behind it, whose lots
///   are drawn once from the touch depth law of a best that moves back
///   (`TouchDepthLaw::conditioned`, worsened) and whose cost is an enclosure
///   between one tick past the best and the limit — one mark per filled
///   lot count (branches merged by filled lots, the cost an interval). The filled lots leave the tracked opposite best; a best it
///   empties moves away by the completion of the levels (deeper levels are
///   not state coordinates, as for a sweep). Displayed lots are measured
///   on the contract grid from covered L2, including the new-best law.
///
/// The taker fee is charged once, by the row's taker reduction economics
/// (`EventPricing::taker_reduction`), never here. An executed reduction
/// stays in flight until its report: the position moves at the execution,
/// the Trader still sees the Reduce in flight and the position before it
/// (Core's reduce_in_flight / terminal_execution_unreconciled), and the
/// report comes with the answer with the report law's immediate share or
/// later at its clock (`reduction_settlement`). The report law is measured
/// on Maker fills; using it for a taker IOC's report is a declared
/// transfer assumption until taker reports are measured apart. A
/// reduction that fills nothing ends at its answer. An execution whose
/// report has not come and that changes no public level is not observed
/// by the Trader (no reaction).
pub(crate) fn reduction_marks(
    state: &ModelState, disposal: Option<&crate::control::model::DisposalDepthLaw>,
    touch: Option<&crate::control::model::TouchDepthLaw>, tick_atoms: i64,
    report: Option<&crate::control::model::ReportDelayLaw>, work: &mut dyn SolverWork,
) -> Result<Vec<JointMark>> {
    let reduce = state.core.reduce.ok_or("reduction marks without a reduction in flight")?;
    let (side, command) = (reduce.side, reduce.command);
    if command.kind != CommandKind::Reduce || reduce.executed.is_some() {
        return Err("reduction marks of a command that is not an unanswered reduction".into());
    }
    let requested = command.replacement.ok_or("joint reduction lacks its size")?;
    let reducible = if side == 1 { state.core.inventory.max(0) } else { state.core.inventory.min(0) };
    let lots = requested.lots.min(reducible.unsigned_abs());
    let mark = |probability: f64, changes: Vec<Change>| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
        probability, changes, condition: state.core.market, phase: None, observed: true,
    };
    // A competing execution can exhaust the position before the IOC
    // reaches the venue. Neither a limit nor a market IOC can trade in
    // that case, so no depth or private report law is needed.
    if lots == 0 {
        return Ok(vec![mark(1.0, vec![Change::Reduction {
            side, command: command.id, filled_lots: 0, cost_ticks: Interval::point(0.0),
        }])]);
    }
    // Core never sends a reduction with an own order working on the other
    // side (exit_reduce: own_order_on_opposite_side); one found there could
    // trade against it, and the venue's self-trade handling is not
    // modelled: Unknown, not a guess.
    if state.core.orders[1 - side].is_some() {
        return Err("Unknown: a reduction with an own order resting on the side it trades into".into());
    }
    // The filled lots leave the tracked opposite best; a best they empty
    // drops to zero external lots and the completion of the event's levels
    // moves it away by the shift law and sets the new level
    // (`ProductionLaw::complete`), so no lots remain at a price that holds none.
    let take_touch = |filled: u64, changes: &mut Vec<Change>| {
        if let Some(available) = state.core.touch_lots[1 - side]
            && filled > 0
        {
            changes.push(Change::LevelRemove { side: 1 - side, lots: filled.min(available) });
        }
    };
    // Consume both IOC laws in one pass, reserving the final marks and
    // their change vectors before allocation. Zero fills end at answer.
    let emit = |outcomes: &mut dyn ExactSizeIterator<Item = Result<crate::control::model::SweepOutcome>>,
                work: &mut dyn SolverWork| -> Result<Vec<JointMark>> {
        use crate::control::inventory::{allocation_refused, reserve_solver_buffers};
        let immediate = report.map(|law| law.immediate_share());
        let split = immediate.is_some_and(|p| p > 0.0 && p < 1.0);
        let bound = outcomes.len().checked_mul(if split { 2 } else { 1 })
            .ok_or("reduction mark count overflow")?;
        work.charge(bound)?;
        reserve_solver_buffers(work, &[(bound, size_of::<JointMark>() + 3 * size_of::<Change>())])?;
        let mut marks = Vec::new();
        marks.try_reserve_exact(bound).map_err(|_| allocation_refused(work, "reduction marks"))?;
        for outcome in outcomes {
            let outcome = outcome?;
            let filled = outcome.filled_lots;
            let mut append = |share: f64, receipt: bool| -> Result<()> {
                let mut changes = Vec::new();
                changes.try_reserve_exact(3).map_err(|_| allocation_refused(work, "reduction changes"))?;
                changes.push(Change::Reduction {
                    side, command: command.id, filled_lots: filled, cost_ticks: outcome.cost_ticks,
                });
                take_touch(filled, &mut changes);
                if receipt { changes.push(Change::Receipt { side, command: command.id }); }
                let mut event = mark(outcome.probability * share, changes);
                if filled != 0 && !receipt {
                    event.observed = event.changes.iter().any(|change| matches!(change,
                        Change::LevelRemove { .. } | Change::EconomicBbo(_)));
                }
                marks.push(event);
                Ok(())
            };
            if filled == 0 {
                append(1.0, false)?;
            } else {
                let p = immediate.ok_or("Unknown: no fill report clock for an executed reduction")?;
                if p > 0.0 { append(p, true)?; }
                if p < 1.0 { append(1.0 - p, false)?; }
            }
        }
        Ok(marks)
    };
    if requested.price_ticks != 0 {
        let mut outcomes = crate::control::terminal::touch_limit_fill(
            side, lots, requested.price_ticks, state.core.economic_bbo_atoms, state.core.touch_lots,
            tick_atoms, touch, work,
        )?;
        emit(&mut outcomes, work)
    } else {
        let law = disposal.ok_or("Unknown: no disposal depth law for a protective reduction")?;
        if law.tick_atoms != tick_atoms {
            return Err("disposal depth law is in another tick basis".into());
        }
        // The swept best is removed. The fresh level drawn by completion
        // is independent of deeper swept quantities absent from the state.
        emit(&mut law.sweep(1 - side, lots)?, work)
    }
}

/// The report of an executed reduction still in flight, at the report
/// law's delayed clock (`reduction_marks`): the Receipt ends the command and
/// clears its unreported execution.
pub(crate) fn reduction_settlement(
    state: &ModelState, report: Option<&crate::control::model::ReportDelayLaw>,
) -> Result<Option<PredictedEvent>> {
    let Some(reduce) = state.core.reduce.filter(|reduce| reduce.executed.is_some()) else {
        return Ok(None);
    };
    let (side, command) = (reduce.side, reduce.command);
    let law = report.ok_or("Unknown: no fill report clock for an executed reduction")?;
    let Some(rate) = law.rate() else {
        return Err("an executed reduction awaits a report the law always gives at once".into());
    };
    Ok(Some(PredictedEvent { rate, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
        probability: 1.0,
        changes: vec![Change::Receipt { side, command: command.id }],
        condition: state.core.market,
        phase: None,
        observed: true,
    }] }))
}

fn service_cap(state: &ModelState, side: usize) -> u64 {
    let core = &state.core;
    let level = core.own_level[side].map_or(0, |level| level.lots)
        .max(core.touch_lots[side].unwrap_or(0))
        .max(core.orders[side].map_or(0, |order| order.ahead));
    core.orders[side].map_or(0, |order| order.remaining).saturating_add(level)
}

/// The joint marks that carry an unbounded trade range beyond its largest
/// observed print (final design: the unbounded volume tail aggregates by the
/// real FIFO-saturated successor and the joint tail of price, risk and
/// obligations it has evidence for). A print whose ordinary lots reach
/// `ordinary_cap` (the own order's remainder and the external lots of the
/// level it can take, those ahead of it among them) serves, wherever it
/// prints, everything a larger one would at the resting side when all its
/// lots go to the queue; where the allocation law gives a share below one
/// the tail's service is taken exactly (`tail_service`). The tail's joint law
/// of price offset, BBO change and ordinary lots is the observed one of
/// those saturating prints, each weighted by its quantity's fitted mass and
/// its share among that quantity's prints (declared: beyond the observed
/// support, the marks of a saturating print do not depend on its exact
/// quantity). None without one such print: no evidence for the tail.
fn saturated_tail(
    state: &ModelState, resting: usize,
    resolved: &[(i64, crate::joint::response::AlignedTradeShares, f64)],
    work: &mut dyn SolverWork,
) -> Result<Option<crate::joint::response::AlignedTradeShares>> {
    // The external lots of the level a print can take (the own order's
    // level behind the best, or the best; the lots ahead are among them),
    // and the own order behind them.
    let ordinary_cap = service_cap(state, resting);
    let mut marks = Vec::new();
    let mut total = 0.0;
    for (_, shares, mass) in resolved {
        work.charge(shares.marks.len())?;
        for (mark, probability) in &shares.marks {
            if mark.ordinary_lots.and_then(|lots| u64::try_from(lots).ok()).is_some_and(|lots| lots >= ordinary_cap) {
                let weight = mass * probability.midpoint();
                if weight > 0.0 {
                    total += weight;
                    crate::control::inventory::reserve_push(work, &mut marks, "tail marks")?;
                    marks.push((*mark, Interval::point(weight)));
                }
            }
        }
    }
    if !(total > 0.0) || !total.is_finite() {
        return Ok(None);
    }
    for (_, weight) in &mut marks {
        *weight = Interval::point(weight.lower / total);
    }
    Ok(Some(crate::joint::response::AlignedTradeShares {
        marks,
        unresolved: Interval::point(0.0),
    }))
}

/// The service law of a print of the unbounded tail (quantities from
/// `from`, conditional on reaching it) carried by the saturating observed
/// `mark` at the own order's price (`condition`, its ordinary lots
/// aside). A tail print of quantity Q keeps the mark's unordinary part,
/// so its ordinary lots are V = Q − (total − ordinary) (declared: the
/// lots beyond the observed support are ordinary). Its served lots are
/// Binomial(V, p(V)) under the production allocation law, as the Core
/// serves a real print; p(V) departs from the structural prior 1 only at
/// the finitely many quantities with a private row or a public cell
/// (`ConditionalServiceLaw::allocated_quantities`), each taken exactly
/// with its fitted point mass. At every other tail quantity p = 1: the
/// print serves V ≥ the mark's ordinary lots, which already saturate
/// the side (`saturated_tail`), so that mass is the mark's saturated
/// successor. No tail mass is dropped or renormalized.
#[allow(clippy::too_many_arguments)]
fn tail_service(
    service: &crate::control::model::ConditionalServiceLaw, marks_law: &crate::joint::hawkes::MarkLaw, offset: i64, from: i64,
    mark: &crate::joint::response::AlignedTradeMark, condition: crate::control::model::ServiceCondition,
    work: &mut dyn SolverWork,
) -> Result<Vec<(u64, f64)>> {
    let ordinary = condition.ordinary_lots;
    let unordinary = u64::try_from(mark.total_lots).ok().and_then(|total| total.checked_sub(ordinary))
        .ok_or("a print's ordinary lots exceed its quantity")?;
    let mut served = std::collections::BTreeMap::<u64, f64>::new();
    // Integrate the complement as disjoint intervals. Subtracting a
    // near-unit assigned mass erases a small but positive saturation
    // event. Quantities at the structural prior need no separate atom.
    let mut cursor = from;
    let mut saturated = 0.0;
    let mass = |lo, hi| marks_law.partition_weight(offset, from, lo, hi)?
        .ok_or_else(|| "Unknown: tail service requires a coarser mark partition".to_string());
    let lookup = |n: usize| n.max(1).ilog2() as usize + 1;
    let probes = lookup(service.rows.len()) + service.public.as_ref().map_or(0, |p| lookup(p.cells.len()));
    work.charge(probes)?;
    let minimum = u64::try_from(from).map_err(|_| "negative tail offset")?.saturating_sub(unordinary);
    let mut scanned = 0usize;
    for lots in service.allocated_quantities(condition.side, condition.distance_ticks, condition.order_lots, minimum) {
        work.charge(probes + 1)?;
        let Some(quantity) = lots.checked_add(unordinary).and_then(|quantity| i64::try_from(quantity).ok()) else { continue };
        if quantity < from {
            continue;
        }
        let p = service.allocation_probability(crate::control::model::ServiceCondition { ordinary_lots: lots, ..condition });
        if p == 1.0 { continue; }
        let weight = mass(quantity, Some(quantity))?;
        if !(weight > 0.0) {
            continue;
        }
        if cursor < quantity {
            saturated += mass(cursor, Some(quantity - 1))?;
        }
        scanned += 1;
        cursor = quantity.checked_add(1).ok_or("Unknown: tail quantity overflow")?;
        let before = work.held_bytes();
        let distribution = crate::control::model::service_distribution(lots, p, ordinary, work)?;
        let temporary = work.held_bytes().saturating_sub(before);
        for (lots, probability) in distribution {
            let lots = lots.min(ordinary);
            let share = weight * probability;
            if !(share > 0.0 && share.is_finite()) {
                return Err("Unknown: unrepresentable conditional tail service mass".into());
            }
            if !served.contains_key(&lots) {
                crate::control::inventory::reserve_tree_entry(work, &served)?;
            }
            *served.entry(lots).or_default() += share;
        }
        work.release_scratch(temporary);
    }
    saturated += mass(cursor, None)?;
    if saturated > 0.0 {
        if !served.contains_key(&ordinary) {
            crate::control::inventory::reserve_tree_entry(work, &served)?;
        }
        *served.entry(ordinary).or_default() += saturated;
    }
    let total: f64 = served.values().sum();
    if !total.is_finite() || (total - 1.).abs() > 64.0 * f64::EPSILON * (served.len() as f64 + scanned as f64 + 1.) {
        return Err("Unknown: tail service probability does not close".into());
    }
    crate::control::inventory::reserve_solver_items::<(u64, f64)>(work, served.len())?;
    let bytes = crate::control::inventory::btree_heap(&served);
    let result = served.into_iter().collect();
    work.release_scratch(bytes);
    Ok(result)
}

fn unknown(reason: &str) -> String {
    if reason.starts_with("Unknown") { reason.to_string() } else { format!("Unknown: {reason}") }
}

impl ProductionLaw<'_> {
    /// The state-independent part of trade transition `index` of leaf
    /// `leaf` (`ResolvedTransition`), resolved once per law.
    fn resolve(
        &self, leaf: usize, index: usize, transition: &crate::control::condition::TradeTransition, work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<ResolvedTransition>> {
        let make = |work: &mut dyn SolverWork| {
            let value = self.resolve_transition(transition, work)?;
            work.reserve(size_of::<(usize, usize, ResolvedTransition)>())?;
            Ok(std::sync::Arc::new(value))
        };
        let Some(resolutions) = self.resolutions else { return make(work); };
        let found = resolutions.resolved.lock().map_err(|_| "trade resolutions poisoned")?.get(&(leaf, index)).cloned();
        if let Some(found) = found {
            return found.map_err(|reason| reason.to_string());
        }
        let refused = work.refusals();
        let resolved = make(work);
        // A refusal for want of solver resources is the pass's, not the
        // transition's: it is not kept.
        if resolved.is_ok() || !work.refused_since(refused) {
            let extra = resolved.as_ref().err().map_or(0, |reason| reason.len() + size_of::<[usize; 2]>());
            cache_entry(&resolutions.resolved, (leaf, index), extra, || {
                resolved.as_ref().cloned().map_err(|reason| std::sync::Arc::from(reason.as_str()))
            }, work)?;
        }
        resolved
    }

    fn resolve_transition(
        &self, transition: &crate::control::condition::TradeTransition, work: &mut dyn SolverWork,
    ) -> Result<ResolvedTransition> {
        // Only retained shares enter TradeResolutions. The sorted lot
        // support and rejected classes die before the memo insertion.
        crate::control::inventory::with_workspace(work, |result: &ResolvedTransition| {
            result.entries.iter().fold(crate::control::inventory::vec_heap(&result.entries),
                |bytes, (_, shares, _)| bytes.saturating_add(crate::control::inventory::vec_heap(&shares.marks)))
        }, |work| self.partition_transition(transition, work))
    }

    fn partition_transition(
        &self, transition: &crate::control::condition::TradeTransition, work: &mut dyn SolverWork,
    ) -> Result<ResolvedTransition> {
        let (lower, upper) = transition.quantity;
        let marks_law = &self.market.channels.get(transition.channel).ok_or("unknown trade channel")?.marks;
        // A quantity without an aligned mark cannot be assigned a joint
        // successor. The observed support is checked against the entire
        // transition mass below, including an unbounded geometric tail.
        // Intersect the frozen physical support with the actual aligned
        // totals. Iterate observations, never the numerical width of a bin.
        // The mass check below still integrates the entire Hawkes interval.
        let mut quantities = self.response.aligned_totals(transition.channel, lower, work)?;
        if let Some(high) = upper {
            quantities.truncate(quantities.partition_point(|&q| q <= high));
        }
        crate::control::inventory::reserve_solver_items::<(i64, crate::joint::response::AlignedTradeShares, f64)>(work, quantities.len())?;
        let mut resolved = Vec::new();
        resolved.try_reserve_exact(quantities.len()).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: resolved trades"))?;
        let mut resolved_mass = 0.0;
        let weight = |lo, hi| marks_law.partition_weight(transition.offset, lower, lo, hi);
        let mass = |lo, hi| weight(lo, hi)?
            .ok_or_else(|| "Unknown: trade range requires a coarser mark partition".to_string());
        let total_mass = mass(lower, upper)?;
        let last_observation = quantities.last().copied();
        for lots in quantities {
            // Never isolate an atom (or leave a suffix) that cannot
            // carry its own weight. Observations are ordered. Stopping
            // here leaves the *entire* remaining interval in the last
            // hole below, including all its unobserved quantities.
            let Some(atom) = weight(lots, Some(lots))? else { break };
            if upper.is_none_or(|hi| lots < hi) {
                let Some(next) = lots.checked_add(1) else { break };
                if weight(next, upper)?.is_none() { break; }
            }
            let before = work.held_bytes();
            let shares = self.response.aligned_trade_shares(transition.channel, lots, |_| true, work)?;
            // Never scale the identified prints up to silently replace a
            // real observation without a contemporaneous book.
            let roundoff = 64.0 * f64::EPSILON * (shares.marks.len() as f64 + 2.0);
            if shares.marks.is_empty() || shares.unresolved.upper > roundoff
                // Reject before any midpoint is used, including for tail service.
                || shares.marks.iter().any(|(mark, p)| mark.ordinary_lots.is_none()
                    || p.width() > 64.0 * f64::EPSILON)
            {
                // Stop this entire lot class. A partially attributed
                // denominator is never conditioned on the successful part.
                // A matched BBO without a reported ordinary quantity
                // identifies price, but not the joint FIFO successor.
                drop(shares);
                work.release_scratch(work.held_bytes().saturating_sub(before));
                continue;
            }
            if atom > 0.0 {
                resolved_mass += atom;
                resolved.push((lots, shares, atom));
            } else {
                drop(shares);
                work.release_scratch(work.held_bytes().saturating_sub(before));
            }
        }
        // An unbounded range beyond its largest observed print: the
        // fitted law's own mass of the quantities above it (never the
        // observed mass renormalized), carried by the FIFO-saturated
        // successor (`saturated_tail`).
        let unobserved = match (upper, resolved.last()) {
            (None, Some(&(largest, _, _))) if Some(largest) == last_observation => {
                let from = largest.checked_add(1).ok_or("trade range overflow")?;
                // For any saturating observed mark its nonordinary part
                // is at most largest. A service exception at V therefore
                // has Q - from <= V - 1. If a required refinement can
                // lose even one atom, leave the extrapolation in the
                // stopped interval instead of assuming FIFO there.
                let side = match self.aggressor.get(transition.channel) {
                    Some(1) => 1,
                    Some(-1) => 0,
                    _ => return Err("trade channel has no aggressor side".into()),
                };
                let public = self.service.public.as_ref().filter(|table| table.strength.is_some());
                work.charge(self.service.rows.len().saturating_add(public.map_or(0, |table| table.cells.len())))?;
                let furthest = self.service.rows.iter()
                    .filter(|row| row.condition.side == side && row.allocation_probability != 1.0)
                    .map(|row| row.condition.ordinary_lots)
                    .chain(public.into_iter().flat_map(|table| table.cells.iter())
                        .filter(|cell| cell.side == side && cell.served < cell.ordinary)
                        .map(|cell| cell.ordinary_lots))
                    .max().unwrap_or(0);
                let can_split = match i64::try_from(furthest).ok().and_then(|n| from.checked_add(n)) {
                    Some(end) if end == from => true,
                    Some(end) => marks_law.partition_weight(transition.offset, from, end - 1, Some(end - 1))?.is_some()
                        && marks_law.partition_weight(transition.offset, from, end, None)?.is_some(),
                    None => false,
                };
                if can_split { Some((from, mass(from, None)?)) } else { None }
            }
            _ => None,
        };
        let covered = resolved_mass + unobserved.map_or(0.0, |(_, mass)| mass);
        // Integrate disjoint holes directly. Subtracting known mass from
        // one can erase small positive gaps, especially in a geometric tail.
        let mut missing = 0.;
        let mut cursor = Some(lower);
        for &(lots, _, _) in &resolved {
            if let Some(lo) = cursor && lo < lots {
                missing += mass(lo, Some(lots - 1))?;
            }
            cursor = lots.checked_add(1);
        }
        if let Some(lo) = cursor && unobserved.is_none() && upper.is_none_or(|hi| lo <= hi) {
            missing += mass(lo, upper)?;
        }
        let rounding = 64.0 * f64::EPSILON * total_mass.max(covered + missing)
            * (resolved.len() as f64 + 2.0);
        if !total_mass.is_finite() || total_mass <= 0.0 || !missing.is_finite()
            || (total_mass - (covered + missing)).abs() > rounding
        {
            return Err("Unknown: trade quantity partition does not close".into());
        }
        Ok(ResolvedTransition { entries: resolved, unobserved, covered, missing })
    }

    fn trades(&self, state: &ModelState, row: &ConditionRow, out: &mut Vec<PredictedEvent>,
        mut stopped: Option<&mut Vec<f64>>, projected_ns: Option<u64>, work: &mut dyn SolverWork) -> Result<()> {
        let ConditionRow::Built { trades, .. } = row else { unreachable!() };
        let bbo = bbo_ticks(state, self.tick_atoms, "a trade's marks")?;
        let projected = projected_ns.is_some();
        for (index, transition) in trades.iter().enumerate().filter(|(_, transition)| transition.rate > 0.0) {
            let resting = match self.aggressor.get(transition.channel) {
                Some(1) => 1,
                Some(-1) => 0,
                _ => return Err("trade channel has no aggressor side".into()),
            };
            let marks_law = &self.market.channels.get(transition.channel).ok_or("unknown trade channel")?.marks;
            let cached = self.resolve(state.core.market, index, transition, work)?;
            let before_tail = work.held_bytes();
            let tail = match cached.unobserved.filter(|_| !projected) {
                Some((from, mass)) => saturated_tail(state, resting, &cached.entries, work)?
                    .map(|shares| (from, shares, mass)),
                None => None,
            };
            let tail_bytes = work.held_bytes().saturating_sub(before_tail);
            let mut missing = cached.missing;
            let mut resolved_mass = cached.covered;
            if tail.is_none() && let Some((_, mass)) = cached.unobserved {
                missing += mass;
                resolved_mass = cached.entries.iter().map(|e| e.2).sum();
            }
            let total = resolved_mass + missing;
            let rate = transition.rate * (resolved_mass / total);
            let gap = transition.rate * (missing / total);
            if (missing > 0. && gap == 0.) || (resolved_mass > 0. && rate == 0.) {
                return Err("Unknown: trade partition intensity underflows".into());
            }
            if let Some(gaps) = stopped.as_mut() {
                gaps.push(gap);
            } else if missing > 0. {
                return Err("Unknown: trade quantity range has uncovered joint mark mass".into());
            }
            if resolved_mass == 0. {
                drop(tail);
                work.release_scratch(tail_bytes);
                out.push(PredictedEvent { rate: 0., marks: Vec::new() });
                continue;
            }
            let tail_entry = tail.as_ref().map(|(from, _, _)| (cached.entries.len(), *from));
            let resolved = cached.entries.iter().map(|(lots, shares, mass)| (*lots, shares, *mass))
                .chain(tail.iter().map(|(from, shares, mass)| (*from, shares, *mass)));
            // One event per transition: the quantities are marks of it,
            // each weighted by its share of the transition's mass, so marks
            // of different quantities with the same physical successor (a
            // print through the whole own order and level, the tail of the
            // range) merge in `predict` instead of being enumerated apart.
            let mut event_marks: Vec<JointMark> = Vec::new();
            let mut unresolved_share = 0.0;
            let mut identified_share = 0.0;
            'quantity: for (entry, (_lots, shares, mass)) in resolved.enumerate() {
                let share = mass / resolved_mass;
                let tail = tail_entry.filter(|(index, _)| *index == entry).map(|(_, from)| from);
                // Write directly into the event. Only this suffix is
                // conditional on the current quantity. Charging the
                // entire prefix on each append makes a linear support
                // look quadratic and can exhaust the first Post row.
                let begin = event_marks.len();
                for (mark, probability) in &shares.marks {
                    let driver = event_marks.len() + 1;
                    if probability.width() > 64.0 * f64::EPSILON {
                        return Err("aligned trade share is not a point".into());
                    }
                    let print_ticks = bbo[resting].checked_add(mark.price_offset_ticks).ok_or("Unknown: print price overflow")?;
                    let next = shifted_ticks(bbo, [mark.bid_change_ticks, mark.ask_change_ticks])?;
                    // As for shifts, condition on marks feasible at this
                    // spread, within this exact quantity only.
                    if next[0] <= 0 || next[1] <= next[0] { continue; }
                    let ordinary = u64::try_from(mark.ordinary_lots.ok_or("Unknown: no ordinary lots of a print")?)
                        .map_err(|_| "negative ordinary lots")?;
                    let same = projected && ordinary > 0 && state.core.orders[resting]
                        .is_some_and(|order| order.price_ticks == print_ticks);
                    // If a held remainder could cross the projected price,
                    // normalisation itself can depend on the unseen queue.
                    // Never take a favourable subset of such a class.
                    if same && ((resting == 0 && next[1] <= print_ticks)
                        || (resting == 1 && next[0] >= print_ticks))
                    {
                        event_marks.truncate(begin);
                        unresolved_share += share;
                        continue 'quantity;
                    }
                    let before_service = work.held_bytes();
                    let service = if ordinary == 0 {
                        crate::control::inventory::reserve_solver_items::<(u64, f64)>(work, 1)?;
                        vec![(0, 1.0)]
                    } else { match state.core.orders[resting].filter(|order| order.price_ticks == print_ticks) {
                        Some(order) => {
                            let condition = crate::control::model::ServiceCondition {
                                side: resting,
                                distance_ticks: if resting == 0 { bbo[resting] - print_ticks } else { print_ticks - bbo[resting] },
                                order_lots: order.remaining,
                                ordinary_lots: ordinary,
                            };
                            let before = work.refusals();
                            let service = if let Some(from) = tail {
                                tail_service(self.service, marks_law, transition.offset, from, mark, condition, work)
                            } else {
                                let p = self.service.allocation_probability(condition);
                                crate::control::model::service_distribution(ordinary, p, service_cap(state, resting), work)
                            };
                            match service {
                                Ok(s) => s,
                                Err(reason) if stopped.is_some() && !work.refused_since(before)
                                    && reason.starts_with("Unknown:") => {
                                    // A class with lost positive support cannot be
                                    // normalized onto its surviving price paths.
                                    // Charge the entire class to the first-exit clock.
                                    work.release_scratch(work.held_bytes().saturating_sub(before_service));
                                    event_marks.truncate(begin);
                                    unresolved_share += share;
                                    continue 'quantity;
                                }
                                Err(reason) => return Err(reason),
                            }
                        }
                        None => {
                            crate::control::inventory::reserve_solver_items::<(u64, f64)>(work, 1)?;
                            vec![(ordinary, 1.0)]
                        }
                    }};
                    let service_bytes = work.held_bytes().saturating_sub(before_service);
                    let required = event_marks.len().checked_add(service.len()).ok_or("service mark count overflow")?;
                    if required > event_marks.capacity() {
                        let capacity = required.max(event_marks.capacity().saturating_mul(2));
                        crate::control::inventory::grow_buffer(work, &mut event_marks, capacity, "trade marks")?;
                    }
                    // Serve + OwnLevelRemove + LevelRemove + EconomicBbo.
                    crate::control::inventory::reserve_solver_items::<[Change; 4]>(work, service.len())?;
                    for (served, service_probability) in service {
                        let mut next = next;
                        if let Some(order) = state.core.orders[resting]
                            && order.price_ticks == print_ticks && beyond(resting, next[resting], print_ticks)
                            && served.saturating_sub(order.ahead) < order.remaining
                        {
                            // The same demand may move the unoccupied book
                            // but cannot trade through our unfilled remainder.
                            next[resting] = print_ticks;
                            if next[0] >= next[1] {
                                if stopped.is_none() { return Err("Unknown: print crosses retained order".into()); }
                                // Preserve the full quantity-class mass. Conditioning on
                                // the surviving service draws would bias queue outcomes.
                                event_marks.truncate(begin);
                                work.release_scratch(service_bytes);
                                unresolved_share += share;
                                continue 'quantity;
                            }
                        }
                        let mut changes = Vec::with_capacity(4);
                        // Remove external lots while the old price is
                        // still tracked. A full Serve retires the order
                        // and may drop this coordinate immediately.
                        if let Some(level) = state.core.own_level[resting] {
                            if beyond(resting, print_ticks, level.price_ticks) {
                                // Swept through: its external lots are gone.
                                if level.lots > 0 {
                                    changes.push(Change::OwnLevelRemove { side: resting, lots: level.lots });
                                }
                            } else if print_ticks == level.price_ticks {
                                // At it: the external lots the FIFO service took,
                                // those ahead of a resting own order, then those
                                // behind it.
                                let external = match state.core.orders[resting].filter(|order| order.price_ticks == print_ticks) {
                                    Some(order) => served.min(order.ahead) + served.saturating_sub(order.ahead).saturating_sub(order.remaining),
                                    None => served,
                                }.min(level.lots);
                                if external > 0 {
                                    changes.push(Change::OwnLevelRemove { side: resting, lots: external });
                                }
                            } else if holding_own_level(&state.core, resting).is_some_and(|price| beyond(resting, next[resting], price)) {
                                // This print never reached the held level.
                                // Project the price without deleting demand.
                                next[resting] = level.price_ticks;
                            }
                        }
                        if let Some(order) = state.core.orders[resting] {
                            if order.price_ticks == print_ticks {
                                changes.push(Change::Serve { side: resting, price_ticks: print_ticks, lots: served });
                            } else if beyond(resting, print_ticks, order.price_ticks) {
                                // A swept level also loses the lots behind
                                // us. Compound packets reconstruct external
                                // depletion from aggregate FIFO service.
                                let external = state.core.own_level[resting]
                                    .filter(|level| level.price_ticks == order.price_ticks)
                                    .map_or(order.ahead, |level| level.lots.max(order.ahead));
                                changes.push(Change::Serve {
                                    side: resting, price_ticks: order.price_ticks,
                                    lots: external.checked_add(order.remaining).ok_or("Unknown: swept queue overflow")?,
                                });
                            }
                        }
                        let other = 1 - resting;
                        if let Some(order) = state.core.orders[other]
                            && beyond(other, next[other], order.price_ticks) {
                            next[other] = order.price_ticks;
                        }
                        if let Some(price) = holding_own_level(&state.core, other)
                            && beyond(other, next[other], price) {
                            next[other] = price;
                        }
                        if next[0] >= next[1] {
                            if stopped.is_none() { return Err("Unknown: crossed post-print book".into()); }
                            // Preserve the full quantity-class mass. Conditioning on
                            // the surviving service draws would bias queue outcomes.
                            event_marks.truncate(begin);
                            work.release_scratch(service_bytes);
                            unresolved_share += share;
                            continue 'quantity;
                        }
                        // A print at a kept best consumes its external lots: those
                        // ahead of an own order there, then the own order, then
                        // those behind. With no own order a kept best still shows
                        // at least one external lot (declared: the lots beyond the
                        // model's level are not a coordinate); a moved best takes
                        // its new level in `complete`.
                        if let Some(level) = state.core.touch_lots[resting]
                            && print_ticks == bbo[resting] && next[resting] == bbo[resting]
                        {
                            let external = match state.core.orders[resting].filter(|order| order.price_ticks == print_ticks) {
                                Some(order) => (served.min(order.ahead) + served.saturating_sub(order.ahead).saturating_sub(order.remaining)).min(level),
                                None => served.min(level.saturating_sub(1)),
                            };
                            if external > 0 {
                                changes.push(Change::LevelRemove { side: resting, lots: external });
                            }
                        }
                        changes.push(Change::EconomicBbo(Some(bbo_atoms(next, self.tick_atoms)?)));
                        if probability.midpoint() > 0. && probability.midpoint() * service_probability == 0. {
                            return Err("Unknown: conditional service probability underflow".into());
                        }
                        let raw = probability.midpoint() * service_probability;
                        if raw == 0. { continue; }
                        let mut swept = [false; 2];
                        swept[resting] = projected && state.core.orders[resting]
                            .is_some_and(|order| beyond(resting,print_ticks,order.price_ticks));
                        event_marks.push(JointMark { cash_exit: false, swept, driver, demand_delta: [mark.bid_change_ticks, mark.ask_change_ticks],
                            probability: raw,
                            changes,
                            condition: transition.successor,
                            phase: None,
                            observed: true,
                        });
                    }
                    work.release_scratch(service_bytes);
                }
                let marks = &mut event_marks[begin..];
                let identified: f64 = marks.iter().map(|mark| mark.probability).sum();
                if marks.is_empty() && stopped.is_some() {
                    // Never transfer a missing lot class to other sizes.
                    unresolved_share += share;
                    continue;
                }
                if !(identified > 0.0) {
                    return Err("Unknown: no identified print of this trade quantity carries a mark".into());
                }
                identified_share += share;
                for mark in marks {
                    let mass = mark.probability * (share / identified);
                    if mark.probability > 0. && share > 0. && mass == 0. {
                        return Err("Unknown: unresolved print intensity".into());
                    }
                    mark.probability = mass;
                }
            }
            drop(tail);
            work.release_scratch(tail_bytes);
            let rate = if unresolved_share > 0.0 {
                let total = identified_share + unresolved_share;
                if (total - 1.0).abs() > 64.0 * f64::EPSILON * (cached.entries.len() + 2) as f64 {
                    return Err("Unknown: feasible print partition does not close".into());
                }
                let missing = stopped.as_mut().and_then(|v| v.last_mut())
                    .ok_or("missing stopped print clock")?;
                *missing = rate.mul_add(unresolved_share / total, *missing);
                if identified_share == 0.0 {
                    out.push(PredictedEvent { rate: 0., marks: event_marks });
                    continue;
                }
                for mark in &mut event_marks { mark.probability /= identified_share; }
                let kept = rate * (identified_share / total);
                if kept == 0.0 { return Err("Unknown: feasible print clock underflows".into()); }
                kept
            } else { rate };
            normalize(&event_marks)?;
            out.push(PredictedEvent { rate, marks: event_marks });
        }
        Ok(())
    }

    // A withdrawal held by our quote can turn a valid external shift
    // into a cross. The mark then does not identify whether we traded.
    // Keep its clock and move it to the same full-commitment boundary
    // as a packet with unknown FIFO service. Never discard that mass.
    fn shifts(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, opening: bool) -> Result<f64> {
        let law = self.shift.as_ref().map_err(|reason| unknown(reason))?;
        let bbo = bbo_ticks(state, self.tick_atoms, "a touch shift")?;
        let at_touch = [0, 1].map(|side| state.core.orders[side].is_some_and(|order| order.price_ticks == bbo[side]));
        let held = [0, 1].map(|side| holding_own_level(&state.core, side));
        let mut kept = 0.0;
        let mut crossed = 0.0;
        let mut marks = Vec::new();
        for &([bid, ask], share) in &law.marks {
            if share == 0.0 { continue; }
            let mut next = shifted_ticks(bbo, [bid, ask])?;
            if next[0] <= 0 || next[1] <= next[0] { continue; }
            let mut changes = Vec::new();
            for side in 0..2 {
                // External withdrawal at a held best consumes all external
                // depth, never the resting order. Preserve the shock's
                // intensity and its other side even when our price holds.
                if at_touch[side] && beyond(side, next[side], bbo[side]) {
                    next[side] = bbo[side];
                    if let Some(order) = state.core.orders[side] && order.ahead > 0 {
                        changes.push(Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: order.ahead });
                    }
                    if state.core.touch_lots[side].is_some() {
                        changes.push(Change::LevelSet {side, lots:0});
                    }
                } else if let Some(price) = held[side] && beyond(side, next[side], price) {
                    next[side] = price;
                }
            }
            if next[0] >= next[1] {
                if !opening { return Err("Unknown: public shift crosses a retained order".into()); }
                crossed += share;
                continue;
            }
            kept += share;
            changes.push(Change::EconomicBbo(Some(bbo_atoms(next, self.tick_atoms)?)));
            marks.push(JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2], probability: share, changes,
                condition: state.core.market, phase: None, observed: true,
            });
        }
        if kept > 0.0 {
            for mark in &mut marks {
                mark.probability /= kept;
            }
            normalize(&mut marks)?;
            out.push(PredictedEvent { rate: law.rate * kept, marks });
        }
        let rate = law.rate * crossed;
        if crossed > 0. && law.rate > 0. && rate == 0. {
            return Err("Unknown: crossed shift intensity underflows".into());
        }
        Ok(rate)
    }

    /// Removal of the external queue ahead of an own order without a trade
    /// (§3 FIFO): each lot ahead leaves at κ, one lot per event, through the
    /// shared removal (`joint_fill::lot_removal_split`)
    /// (the per-lot exchangeability the base law states; the design's
    /// declared approximation). The base law is measured at the best level
    /// only, so an order behind its touch is Unknown. With ω ≠ 1 the rate
    /// reads the displayed level L, which the model state does not carry:
    /// Unknown. With ω = 1 the rate is κ for any L, exactly.
    fn queue_removals(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        // A tracked best level carries its own removals (`levels`).
        // So does a tracked own level behind the best (`own_levels`).
        let waiting: Vec<usize> = (0..2).filter(|&side| {
            state.core.touch_lots[side].is_none() && state.core.own_level[side].is_none()
                && state.core.orders[side].is_some_and(|order| order.ahead > 0)
        }).collect();
        if waiting.is_empty() {
            return Ok(());
        }
        let law = self.queue.ok_or("Unknown: no queue removal law")?;
        let bbo = bbo_ticks(state, self.tick_atoms, "the queue ahead")?;
        for side in waiting {
            let order = state.core.orders[side].expect("filtered");
            if order.price_ticks != bbo[side] {
                return Err("Unknown: the queue removal law is measured at the best level only".into());
            }
            if law.ahead_odds != 1.0 {
                return Err("Unknown: the displayed level behind the queue ahead is not in the model state".into());
            }
            // With ω = 1 a lot ahead leaves at κ whatever the lots behind:
            // the removals that move A are those among the a lots ahead, the
            // population of the shared removal (L = a, nothing behind it).
            let rate = order.ahead as f64 * law.per_lot_second[side];
            if !(rate.is_finite() && rate >= 0.0) {
                return Err("queue removal rate is not a rate".into());
            }
            if rate > 0.0 {
                let (from_ahead, _) = super::joint_fill::lot_removal_split(order.ahead, 0, law.ahead_odds)?;
                out.push(PredictedEvent { rate, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                    probability: from_ahead,
                    changes: vec![Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 }],
                    condition: state.core.market,
                    phase: None,
                    observed: true,
                }] });
            }
        }
        Ok(())
    }

    pub(super) fn command_law(&self, kind: CommandKind) -> Result<&PhaseLaw> {
        let operation = match kind {
            CommandKind::Post | CommandKind::Reduce => 0,
            CommandKind::Cancel => 1,
            CommandKind::Amend { .. } => 2,
        };
        self.phases[operation].as_ref().map_err(|reason| unknown(reason))
    }

    fn commands(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        for side in 0..2 {
            let Some(command) = state.core.pending[side] else { continue };
            // A reduction lives in its own slot (`reduction`).
            if command.kind == CommandKind::Reduce {
                return Err("Unknown: a reduction in flight outside the reduction slot".into());
            }
            let law = self.command_law(command.kind)?;
            let phase = usize::from(state.phase[side]);
            let current = law.phases.get(phase).ok_or("command phase outside its law")?;
            let mut answered = state.phase;
            answered[side] = 0;
            // An effect already applied (seen before its receipt): the
            // outcome is known, so every answer of the current phase is
            // the receipt — the same time-to-answer law, conditioned on
            // the outcome (§3 receipt clock).
            if state.core.awaiting_receipt[side].is_some() {
                let rate: f64 = current.answer.iter().sum();
                if rate > 0.0 {
                    out.push(PredictedEvent { rate, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                        probability: 1.0,
                        changes: vec![Change::Receipt { side, command: command.id }],
                        condition: state.core.market,
                        phase: Some(answered),
                        observed: true,
                    }] });
                }
            } else {
                for (outcome, &rate) in current.answer.iter().enumerate() {
                    if rate == 0.0 {
                        continue;
                    }
                    let effect = match (outcome, command.kind) {
                        (2, _) => Effect::Reject,
                        (_, CommandKind::Cancel) | (1, _) => Effect::Cancel,
                        (0, CommandKind::Post | CommandKind::Amend { .. }) => {
                            // The level the generation joins behind the best is
                            // a law where the model state does not follow it.
                            let law = installation(&state.core, side, command, self.tick_atoms, self.queue, work)?;
                            if let Some(largest) = self.level_law_atoms {
                                largest.fetch_max(law.len(), std::sync::atomic::Ordering::Relaxed);
                            }
                            let marks = law.into_iter().map(|(changes, probability)| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                                probability, changes, condition: state.core.market, phase: Some(answered), observed: true,
                            }).collect();
                            out.push(PredictedEvent { rate, marks });
                            continue;
                        }
                        _ => unreachable!(),
                    };
                    out.push(PredictedEvent { rate, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                        probability: 1.0,
                        changes: vec![Change::Resolve { side, command: command.id, effect }],
                        condition: state.core.market,
                        phase: Some(answered),
                        observed: true,
                    }] });
                }
            }
            if current.advance > 0.0 {
                let mut phases = state.phase;
                phases[side] = u8::try_from(phase + 1).map_err(|_| "command phase overflow")?;
                out.push(PredictedEvent { rate: current.advance, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                    probability: 1.0, changes: Vec::new(), condition: state.core.market, phase: Some(phases), observed: false,
                }] });
            }
        }
        Ok(())
    }
}

/// The changes of a new generation's installation (an applied Post or
/// Amend, final design §3: "新单真正生效时由条件可见同价队列…确定起始信念"),
/// as a law of change lists (probabilities summing to one): at the side's
/// best price it joins behind every external lot displayed there (FIFO,
/// the amended generation loses priority); strictly better than the best
/// it becomes the best with nothing ahead (the public best moves to it,
/// its external level is empty); behind the best it joins behind the
/// external lots of the level at its price: the level the model state
/// follows there (`own_level`, evolved while the order was in flight),
/// else, under `depth` (the depth queue law), the invariant law of that
/// distance's level (`untracked_level`), each atom setting the followed
/// level. Without either the level is not a coordinate of the model
/// state: Unknown. The live stage passes no depth law: a plan's level
/// there is read from the cut's covered book (`pipeline::track_own_levels`).
pub(crate) fn installation(
    core: &super::joint_fill::State, side: usize, command: super::joint_fill::PendingCommand, tick_atoms: i64,
    depth: Option<&crate::control::model::QueueRemovalLaw>, work: &mut dyn SolverWork,
) -> Result<Vec<(Vec<Change>, f64)>> {
    let requested = command.replacement.ok_or("installation lacks its requested order")?;
    // An amendment's acceptance needs the generation it amends to be the
    // working order when the venue applies it. If that order has left
    // (filled out or removed while the request was in flight), the venue
    // rejects the request for an unknown order: the answer is a rejection,
    // and no generation is installed.
    if let super::joint_fill::CommandKind::Amend { previous_generation } = command.kind
        && core.orders[side].is_none_or(|order| order.key.id != command.key.id || order.key.generation != previous_generation)
    {
        return Ok(vec![(vec![Change::Resolve { side, command: command.id, effect: Effect::Reject }], 1.0)]);
    }
    // Serve nets old-generation executions out of a requested amend.
    // Exhausting the amended size removes the remaining old order.
    if requested.lots == 0 && matches!(command.kind, super::joint_fill::CommandKind::Amend { .. }) {
        return Ok(vec![(vec![Change::Resolve { side, command: command.id, effect: Effect::Cancel }], 1.0)]);
    }
    let bbo = core.economic_bbo_atoms.ok_or("Unknown: no identified BBO for an installation")?;
    if tick_atoms <= 0 || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
        return Err("BBO is not on the tick grid".into());
    }
    let best = bbo.map(|atoms| atoms / tick_atoms);
    let price = requested.price_ticks;
    let order = |ahead| super::joint_fill::Order { key: command.key, price_ticks: price, ahead, remaining: requested.lots };
    let resolve = |ahead| Change::Resolve { side, command: command.id, effect: Effect::Replace(order(ahead)) };
    let better = if side == 0 { price > best[0] } else { price < best[1] };
    if price == best[side] {
        let ahead = core.touch_lots[side].ok_or("Unknown: the displayed best level is not tracked")?;
        Ok(vec![(vec![resolve(ahead)], 1.0)])
    } else if better {
        let crosses = if side == 0 { price >= best[1] } else { price <= best[0] };
        if crosses {
            // The book moved before the GTX reached the venue. Binance
            // rejects a crossing Post; a crossing Amend removes the old
            // order (the same outcome used by the private reconciliation).
            let effect = if matches!(command.kind, super::joint_fill::CommandKind::Amend { .. }) {
                Effect::Cancel
            } else {
                Effect::Reject
            };
            return Ok(vec![(vec![Change::Resolve { side, command: command.id, effect }], 1.0)]);
        }
        let mut next = best;
        next[side] = price;
        Ok(vec![(vec![
            Change::EconomicBbo(Some(bbo_atoms(next, tick_atoms)?)),
            Change::LevelSet { side, lots: 0 },
            resolve(0),
        ], 1.0)])
    } else if let Some(level) = core.own_level[side].filter(|level| level.price_ticks == price) {
        // Behind the best: the new generation joins behind the external
        // lots the own level has come to display while the order was in
        // flight (§3: the start belief from the visible same-price queue
        // and its evolution in flight, not the cut's depth).
        Ok(vec![(vec![resolve(level.lots)], 1.0)])
    } else {
        let queue = depth.ok_or("Unknown: the displayed level behind the best is not in the model state")?;
        let distance = u64::try_from(if side == 0 { best[0] - price } else { price - best[1] })
            .map_err(|_| "an installation behind the best has no distance")?;
        let law = untracked_level(queue, side, distance, work)?;
        crate::control::inventory::reserve_solver_items::<(Vec<Change>, f64)>(work, law.len())?;
        crate::control::inventory::reserve_solver_items::<Change>(work, 2 * law.len())?;
        // The generation's Resolve makes its price the own price; the level
        // it joins is followed from then on.
        Ok(law.into_iter().map(|(lots, probability)| (vec![
            resolve(lots),
            Change::OwnLevelSet { side, level: Some(super::joint_fill::OwnLevel { price_ticks: price, lots }) },
        ], probability)).collect())
    }
}

/// The law of the external lots displayed at the level `distance` ticks
/// behind the best on `side` where the model state does not follow it
/// (final design the integration: the deep levels' conditional support of a
/// future reference; the publication reference reactions at depth). The level's own
/// law is the depth law of its distance (`QueueRemovalLaw::depth_rates`,
/// the one `own_levels` evolves a followed level by): external lots join at
/// α_d per second and each leaves at κ_d per second, an immigration–death
/// chain whose invariant law is Poisson(α_d/κ_d) (a point at 0 without
/// additions; `QueueRemovalLaw::invariant_level_mean`). With nothing of
/// the level observed, it is taken at that invariant law. Two declared
/// hypotheses, the Learner scores the first against the covered book at
/// real deep entries (`queue_entry::DepthLevelFit`):
/// - the invariant law holds at a frozen distance only: the best moves,
///   the level's distance with it, and each distance has its own α_d, κ_d
///   (`own_levels` reads the current one), so in the full model the
///   level's stationary law is in general not Poisson(α_d/κ_d); it is the
///   law of the level's own evolution at the distance of the order's
///   effect, invariant over the flight only while that distance holds;
/// - the unobserved level is independent of the followed state (as the
///   disposal depth law's independence of the cut's book): the real depth
///   may correlate with recent moves and the best's depth, with no general
///   sign, so the gap is no one-sided bound.
/// Unknown at a distance without depth exposure (`depth_rates`) or whose
/// lots join and never leave (no invariant law): no depth is made up.
///
/// The atoms cover the Poisson law from its mode down and up until the
/// mass left on each side is at most the unit roundoff u of the law's unit
/// total (rigorous geometric tail bounds: below k ≤ x, P(N < k) ≤
/// p_{k−1}/(1 − (k−1)/x); above k ≥ x, P(N > k) ≤ p_{k+1}/(1 − x/(k+2))),
/// then normalized: the law moves by at most 2u in total variation, the
/// numerical precision of a normalized mark law (the generator's
/// normalization check), not a truncation of modelled mass.
pub(crate) fn untracked_level(
    queue: &crate::control::model::QueueRemovalLaw, side: usize, distance: u64, work: &mut dyn SolverWork,
) -> Result<Vec<(u64, f64)>> {
    let mean = queue.invariant_level_mean(side, distance)?;
    if mean == 0.0 {
        return Ok(vec![(0, 1.0)]);
    }
    let pmf = |k: u64| crate::control::value::poisson_pmf(k, mean).0;
    let mode = mean.floor() as u64;
    let mut low = mode;
    while low > 0 {
        work.charge(1)?;
        let below = low - 1;
        // P(N ≤ below) ≤ p_below / (1 − below/x), below < x.
        if pmf(below) / (1.0 - below as f64 / mean) <= f64::EPSILON {
            break;
        }
        low = below;
    }
    let mut high = mode;
    loop {
        work.charge(1)?;
        let above = high.checked_add(1).ok_or("depth level law index overflow")?;
        // P(N ≥ above) ≤ p_above / (1 − x/(above + 1)), above + 1 > x.
        if pmf(above) / (1.0 - mean / (above + 1) as f64) <= f64::EPSILON {
            break;
        }
        high = above;
    }
    let count = usize::try_from(high - low + 1).map_err(|_| "depth level law size overflow")?;
    crate::control::inventory::reserve_solver_items::<(u64, f64)>(work, count)?;
    let mut law = Vec::new();
    law.try_reserve_exact(count)
        .map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: depth level law"))?;
    law.extend((low..=high).map(|lots| (lots, pmf(lots))).filter(|(_, probability)| *probability > 0.0));
    let total: f64 = law.iter().map(|(_, probability)| probability).sum();
    if !(total > 0.0) {
        return Err("Unknown: the invariant depth level law has no representable mass".into());
    }
    for (_, probability) in &mut law {
        *probability /= total;
    }
    Ok(law)
}

impl ProductionLaw<'_> {
    /// The private reports of unreported own fills, one clock per side.
    fn reports(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            if state.core.unreported[side].is_none() {
                continue;
            }
            let law = self.report.ok_or("Unknown: no fill report clock")?;
            let rate = law.rate().ok_or("an unreported fill under a law whose reports all come with the print")?;
            out.push(PredictedEvent { rate, marks: vec![JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                probability: 1.0, changes: vec![Change::Report { side }], condition: state.core.market, phase: None, observed: true,
            }] });
        }
        Ok(())
    }

    /// A mark that fills an own order: its report comes with the print with
    /// the law's immediate share (the report carries the cumulative executed
    /// quantity, so it reports every unreported fill of the side), and is
    /// delayed otherwise.
    fn report_split(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>, work: &mut dyn SolverWork, original_len: usize) -> Result<()> {
        let mut emit = |mark: JointMark| -> Result<()> {
            work.charge(1)?;
            // An unchanged mark moves the input buffer. All branches
            // that clone it append a level change or an immediate report.
            if mark.changes.len() > original_len {
                crate::control::inventory::reserve_solver_items::<Change>(work, mark.changes.capacity())?;
            }
            crate::control::inventory::reserve_push(work, out, "display and fill report support")?;
            out.push(mark);
            Ok(())
        };
        // A reduction's execution is split by its own report (`reduction_marks`).
        if mark.changes.iter().any(|change| matches!(change, Change::Reduction { .. })) {
            return emit(mark);
        }
        let next = state_after_mark(state, &mark)?;
        let filled: Vec<usize> = (0..2).filter(|&side| {
            next.unreported[side].map(|unreported| unreported.lots) > state.core.unreported[side].map(|unreported| unreported.lots)
        }).collect();
        if filled.is_empty() {
            return emit(mark);
        }
        let law = self.report.ok_or("Unknown: no fill report clock")?;
        let immediate = law.immediate_share();
        let mut variants = vec![mark];
        for side in filled {
            let mut split = Vec::with_capacity(variants.len() * 2);
            for variant in variants {
                if immediate > 0.0 {
                    let mut now = variant.clone();
                    now.probability *= immediate;
                    now.changes.push(Change::Report { side });
                    split.push(now);
                }
                if immediate < 1.0 {
                    let mut later = variant;
                    later.probability *= 1.0 - immediate;
                    split.push(later);
                }
            }
            variants = split;
        }
        for variant in variants { emit(variant)?; }
        Ok(())
    }

    /// α (lots/s) and κ (1/s per lot) of one side's best level.
    fn level_rates(&self, side: usize) -> Result<(f64, f64)> {
        let law = self.queue.ok_or("Unknown: no displayed level law")?;
        let seconds = law.evidence.level_seconds[side];
        if !(seconds.is_finite() && seconds > 0.0) {
            return Err("Unknown: the best level was never followed".into());
        }
        let addition = law.evidence.added_lots[side] / seconds;
        let removal = law.per_lot_second[side];
        if !(addition.is_finite() && addition >= 0.0 && removal.is_finite() && removal >= 0.0) {
            return Err("displayed level rates are not rates".into());
        }
        Ok((addition, removal))
    }

    /// Lots added to and removed without a trade from each tracked best
    /// level (§3 FIFO): additions join behind at α; the level loses κ per
    /// displayed lot. With an own order at the best (a lots ahead, L
    /// external) the level loses a lot at κL, taken from ahead with the
    /// shared FIFO removal probability ωa/(ωa + L − a)
    /// (`joint_fill::lot_removal_split`, `execution::QueueBelief::remove`)
    /// and from behind otherwise. With no own order
    /// there the level's last lot leaves only with a move of the best (the
    /// shift law counts every move, depletions included), so the level
    /// loses κ(L − 1).
    fn levels(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            let Some(level) = state.core.touch_lots[side] else { continue };
            let (addition, removal) = self.level_rates(side)?;
            let bbo = bbo_ticks(state, self.tick_atoms, "a displayed level")?;
            let mark = |changes: Vec<Change>| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                probability: 1.0, changes, condition: state.core.market, phase: None, observed: true,
            };
            if addition > 0.0 {
                out.push(PredictedEvent { rate: addition, marks: vec![mark(vec![Change::LevelAdd { side, lots: 1 }])] });
            }
            let own = state.core.orders[side].filter(|order| order.price_ticks == bbo[side]);
            if let Some(order) = own {
                if order.ahead > level {
                    return Err("the queue ahead exceeds the displayed level".into());
                }
                let law = self.queue.expect("level_rates read it");
                // The level loses κ per displayed lot; which lot leaves is
                // the shared FIFO removal (hypergeometric with odds ω).
                if removal > 0.0 && level > 0 {
                    let (from_ahead, from_behind) = super::joint_fill::lot_removal_split(order.ahead, level - order.ahead, law.ahead_odds)?;
                    let mut marks = Vec::with_capacity(2);
                    if from_ahead > 0.0 {
                        marks.push(JointMark { probability: from_ahead, ..mark(vec![
                            Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 },
                            Change::LevelRemove { side, lots: 1 },
                        ]) });
                    }
                    if from_behind > 0.0 {
                        marks.push(JointMark { probability: from_behind, ..mark(vec![Change::LevelRemove { side, lots: 1 }]) });
                    }
                    out.push(PredictedEvent { rate: removal * level as f64, marks });
                }
            } else if level >= 2 && removal > 0.0 {
                out.push(PredictedEvent { rate: removal * (level - 1) as f64, marks: vec![mark(vec![Change::LevelRemove { side, lots: 1 }])] });
            }
        }
        Ok(())
    }

    /// The displayed level at an own price behind the best (§3 FIFO): it
    /// evolves by the depth law of its distance from the best
    /// (`QueueRemovalLaw::depth_rates`): additions join behind at α_d; the
    /// level loses κ_d per external lot. With the own order resting there
    /// (a lots ahead, L external) a lot leaves at κ_dL, from ahead with the
    /// shared FIFO removal probability, as at the best.
    /// While the own price only awaits an in-flight or held order, the
    /// level is the queue that order will join.
    fn own_levels(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            let Some(level) = state.core.own_level[side] else { continue };
            let law = self.queue.ok_or("Unknown: no displayed level law")?;
            let bbo = bbo_ticks(state, self.tick_atoms, "an own displayed level")?;
            let distance = if side == 0 { bbo[0] - level.price_ticks } else { level.price_ticks - bbo[1] };
            let distance = u64::try_from(distance).ok().filter(|distance| *distance > 0)
                .ok_or("an own displayed level is not behind the best")?;
            let (removal, addition) = law.depth_rates(side, distance)?;
            if !(removal.is_finite() && removal >= 0.0 && addition.is_finite() && addition >= 0.0) {
                return Err("depth level rates are not rates".into());
            }
            let mark = |changes: Vec<Change>| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2],
                probability: 1.0, changes, condition: state.core.market, phase: None, observed: true,
            };
            if addition > 0.0 {
                out.push(PredictedEvent { rate: addition, marks: vec![mark(vec![Change::OwnLevelAdd { side, lots: 1 }])] });
            }
            if removal == 0.0 || level.lots == 0 {
                continue;
            }
            let total = level.lots as f64;
            match state.core.orders[side].filter(|order| order.price_ticks == level.price_ticks) {
                Some(order) => {
                    if order.ahead > level.lots {
                        return Err("the queue ahead exceeds the own displayed level".into());
                    }
                    let (from_ahead, from_behind) =
                        super::joint_fill::lot_removal_split(order.ahead, level.lots - order.ahead, law.ahead_odds)?;
                    let mut marks = Vec::with_capacity(2);
                    if from_ahead > 0.0 {
                        marks.push(JointMark { probability: from_ahead, ..mark(vec![
                            Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 },
                            Change::OwnLevelRemove { side, lots: 1 },
                        ]) });
                    }
                    if from_behind > 0.0 {
                        marks.push(JointMark { probability: from_behind, ..mark(vec![Change::OwnLevelRemove { side, lots: 1 }]) });
                    }
                    out.push(PredictedEvent { rate: removal * total, marks });
                }
                None => out.push(PredictedEvent { rate: removal * total, marks: vec![mark(vec![Change::OwnLevelRemove { side, lots: 1 }])] }),
            }
        }
        Ok(())
    }

    /// Complete one mark's displayed levels (§3–§4): every tracked side
    /// whose best price the mark moves takes its new level's lots from the
    /// touch depth law (at least the lots ahead of an own order already at
    /// the new best); a tracked side whose best the mark leaves with no
    /// external lot and no own order (an own order that alone held it left
    /// or was filled) moves away by the shift law's moves of that side
    /// alone, with the new level from the worsened law. Probabilities
    /// multiply; the mark keeps its rate.
    fn complete(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>, depth: u8, work: &mut dyn SolverWork, original_len: usize) -> Result<()> {
        work.charge(mark.changes.len().saturating_add(1))?;
        if state.core.touch_lots == [None; 2] && state.core.own_level == [None; 2] {
            return self.report_split(state, mark, out, work, original_len);
        }
        let next = state_after_mark(state, &mark)?;
        let before = bbo_ticks(state, self.tick_atoms, "a displayed level")?;
        let after = bbo_ticks(&ModelState::normalized(next, state.phase), self.tick_atoms, "a displayed level")?;
        for side in 0..2 {
            // The own price behind the best and the best (§3): a best that
            // falls back to the own level takes that level; a best that
            // passes an empty, unheld own level leaves it better than the
            // best; a best that improves past the own price leaves the old
            // best's external lots as the own level.
            let own_set = mark.changes.iter().any(|change| matches!(change, Change::OwnLevelSet { side: s, .. } if *s == side));
            if !own_set && after[side] != before[side] {
                if let Some(level) = next.own_level[side] {
                    let mut handed = mark.clone();
                    if after[side] == level.price_ticks {
                        handed.changes.push(Change::LevelSet { side, lots: level.lots });
                        handed.changes.push(Change::OwnLevelSet { side, level: None });
                    } else if beyond(side, after[side], level.price_ticks) {
                        if holding_own_level(&next, side).is_some() {
                            return Err("a best moved past a held own level".into());
                        }
                        handed.changes.push(Change::OwnLevelSet { side, level: None });
                    } else {
                        handed.changes.push(Change::OwnLevelSet { side, level: Some(level) });
                    }
                    return self.complete(state, handed, out, depth, work, original_len);
                }
                if let (Some(price), Some(lots)) = (next.own_level_price(side), next.touch_lots[side])
                    && price == before[side] && beyond(side, price, after[side])
                {
                    let mut handed = mark.clone();
                    handed.changes.push(Change::OwnLevelSet {
                        side, level: Some(super::joint_fill::OwnLevel { price_ticks: price, lots }),
                    });
                    return self.complete(state, handed, out, depth, work, original_len);
                }
            }
            if state.core.touch_lots[side].is_none() {
                continue;
            }
            let set = mark.changes.iter().any(|change| matches!(change, Change::LevelSet { side: s, .. } if *s == side));
            if after[side] != before[side] && !set {
                let law = self.touch.ok_or("Unknown: no touch depth law for a new best level")?;
                let improved = if side == 0 { after[side] > before[side] } else { after[side] < before[side] };
                // A best without the own order shows at least one external
                // lot: only an own order there holds
                // a level of no external lots.
                let minimum = next.orders[side].filter(|order| order.price_ticks == after[side]).map_or(1, |order| order.ahead);
                let (levels, total) = law.conditioned(side, improved, minimum, work)?;
                for &(lots, share) in levels {
                    let probability = share / total;
                    let mut expanded = mark.clone();
                    expanded.probability *= probability;
                    expanded.changes.push(Change::LevelSet { side, lots });
                    self.complete(state, expanded, out, depth, work, original_len)?;
                }
                return Ok(());
            }
            let held = next.orders[side].is_some_and(|order| order.price_ticks == after[side]);
            if after[side] == before[side] && next.touch_lots[side] == Some(0) && !held {
                if depth > 0 {
                    return Err("Unknown: a vacated best level vacates again".into());
                }
                let shift = self.shift.as_ref().map_err(|reason| unknown(reason))?;
                // A held own level behind it stops the move (conditioned
                // out, as a move past an own order at the touch is).
                let held = holding_own_level(&next, side);
                let away: Vec<(i64, f64)> = shift.marks.iter().filter_map(|&([bid, ask], share)| {
                    let (own, other) = if side == 0 { (bid, ask) } else { (ask, bid) };
                    let moves_away = if side == 0 { own < 0 } else { own > 0 };
                    let passes = held.is_some_and(|price| beyond(side, after[side].saturating_add(own), price));
                    (moves_away && other == 0 && !passes).then_some((own, share))
                }).collect();
                let total: f64 = away.iter().map(|(_, share)| share).sum();
                if !(total > 0.0) {
                    return Err("Unknown: no observed move away of a vacated best level".into());
                }
                for (step, share) in away {
                    let mut moved = after;
                    moved[side] = moved[side].checked_add(step).ok_or("Unknown: depleted touch overflow")?;
                    if moved[0] <= 0 || moved[1] <= moved[0] {
                        return Err("Unknown: a vacated level's move crosses the book".into());
                    }
                    let mut expanded = mark.clone();
                    expanded.probability *= share / total;
                    expanded.changes.push(Change::EconomicBbo(Some(bbo_atoms(moved, self.tick_atoms)?)));
                    self.complete(state, expanded, out, depth + 1, work, original_len)?;
                }
                return Ok(());
            }
        }
        self.report_split(state, mark, out, work, original_len)
    }
}

/// Apply the economic changes needed to resolve reports and displayed depth.
fn state_after_mark(state: &ModelState, mark: &JointMark) -> Result<super::joint_fill::State> {
    let mut next = state.core;
    for &change in &mark.changes {
        if let Change::EconomicBbo(bbo) = change {
            next.economic_bbo_atoms = bbo;
        } else if !matches!(change, Change::OfficialMark { .. }) {
            next.apply_change([0; 2], change)?;
        }
    }
    Ok(next)
}

/// The own price behind the best that `side`'s best cannot move past: a
/// tracked own level with external lots displayed, or with the own order
/// resting there (its own displayed quantity holds the level).
fn holding_own_level(core: &super::joint_fill::State, side: usize) -> Option<i64> {
    let level = core.own_level[side]?;
    let resting = core.orders[side].is_some_and(|order| order.price_ticks == level.price_ticks);
    (level.lots > 0 || resting).then_some(level.price_ticks)
}

/// Whether `price` is past `limit` away from the inside on `side` (below a
/// bid, above an ask).
fn beyond(side: usize, price: i64, limit: i64) -> bool {
    if side == 0 { price < limit } else { price > limit }
}

// Summing the conditional packet law over K and all labels leaves
// the *packet* clock. All feasible external shifts count, including
// those that become a crossed quote after applying the retained order.
#[cfg(test)]
fn opening_clock(best: [i64; 2], shift: &ShiftLaw, trades: impl Iterator<Item=f64>) -> Result<f64> {
    let mut share = 0.;
    for &(delta, p) in &shift.marks {
        if p == 0. { continue; }
        let after = shifted_ticks(best, delta)?;
        if after[0] > 0 && after[1] > after[0] { share += p; }
    }
    let mut rate = shift.rate * share;
    if shift.rate > 0. && share > 0. && rate == 0. {
        return Err("Unknown: opening shift rate underflows".into());
    }
    for r in trades {
        if !(r >= 0. && r.is_finite()) { return Err("invalid opening trade rate".into()); }
        rate += r;
    }
    if !(rate >= 0. && rate.is_finite()) { return Err("invalid opening rate".into()); }
    Ok(rate)
}

#[test]
fn opening_clock_excludes_only_infeasible_external_shifts() {
    let shifts = ShiftLaw { rate: 4., marks: vec![([1, 1], 0.25), ([1, 0], 0.25), ([-1, 0], 0.5)] };
    assert_eq!(opening_clock([1, 2], &shifts, [2., 3.].into_iter()).unwrap(), 6.);
    assert_eq!(opening_clock([10, 12], &shifts, [2., 3.].into_iter()).unwrap(), 9.);
    assert!(opening_clock([10, 12], &shifts, [f64::NAN].into_iter()).is_err());
}

fn shifted_ticks(bbo: [i64; 2], delta: [i64; 2]) -> Result<[i64; 2]> {
    Ok([bbo[0].checked_add(delta[0]).ok_or("Unknown: bid shift overflow")?,
        bbo[1].checked_add(delta[1]).ok_or("Unknown: ask shift overflow")?])
}

fn bbo_atoms(ticks: [i64; 2], tick: i64) -> Result<[i64; 2]> {
    Ok([ticks[0].checked_mul(tick).ok_or("Unknown: bid price overflow")?,
        ticks[1].checked_mul(tick).ok_or("Unknown: ask price overflow")?])
}

fn bbo_ticks(state: &ModelState, tick_atoms: i64, what: &str) -> Result<[i64; 2]> {
    let bbo = state.core.economic_bbo_atoms.ok_or_else(|| format!("Unknown: no identified BBO for {what}"))?;
    if tick_atoms <= 0 || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
        return Err("BBO is not on the tick grid".into());
    }
    Ok(bbo.map(|atoms| atoms / tick_atoms))
}

/// Merge the marks of one event with the same physical successor (the same
/// changes in the same order, condition leaf, phases and observation):
/// their probabilities add, no mass is dropped (§4.2 "相同物理后继合并概率").
fn merge_identical(marks: &mut Vec<JointMark>, work: &mut dyn SolverWork) -> Result<()> {
    let n = marks.len();
    if n < 2 { return Ok(()) }
    // Sort indices only. Finite interval endpoints make the derived order
    // total here, including equality of signed zeros. Original index breaks
    // ties so additions and output both retain their original order.
    crate::control::inventory::reserve_solver_items::<usize>(work, n)?;
    let mut order = Vec::new();
    order.try_reserve_exact(n).map_err(|_| crate::control::inventory::allocation_refused(work, "event mark index"))?;
    let levels = (n - 1).ilog2() as usize + 1;
    for (i, mark) in marks.iter().enumerate() {
        work.charge(levels.saturating_mul(mark.changes.len().saturating_add(2)))?;
        for change in &mark.changes {
            if let Change::Reduction { cost_ticks, .. } = change { cost_ticks.validate()?; }
        }
        order.push(i);
    }
    let key = |i: usize| {
        let mark = &marks[i];
        (mark.driver, mark.condition, mark.phase, mark.observed, mark.cash_exit, &mark.changes)
    };
    order.sort_unstable_by(|&a, &b| key(a).partial_cmp(&key(b)).expect("finite event marks").then(a.cmp(&b)));
    let mut kept = 0;
    for i in 0..n {
        let next = order[i];
        if kept > 0 {
            let first = order[kept - 1];
            let (a, b) = (&marks[first], &marks[next]);
            if a.cash_exit == b.cash_exit && a.driver == b.driver && a.condition == b.condition && a.phase == b.phase && a.observed == b.observed && a.changes == b.changes {
                let mass = b.probability;
                marks[first].probability += mass;
                continue;
            }
        }
        order[kept] = next;
        kept += 1;
    }
    order[..kept].sort_unstable();
    for (to, &from) in order[..kept].iter().enumerate() { marks.swap(to, from); }
    marks.truncate(kept);
    Ok(())
}

/// A filled order can leave an empty touch. When the projected queue
/// hides whether the last external lot survives, keep both possibilities.
/// A single outward move has the same expansion bound as a cancellation.
fn vacancy_side(core: &super::joint_fill::State, tick: i64) -> Option<usize> {
    let best = core.economic_bbo_atoms?;
    (0..2).find(|&side| core.orders[side].is_none()
        && core.unreported[side].is_some_and(|r| r.view.price_ticks.checked_mul(tick) == Some(best[side])))
}

fn vacancy_support(law: &ShiftLaw, best: [i64;2], work: &mut dyn SolverWork) -> Result<[bool;2]> {
    let mut seen = [false;2];
    work.charge(law.marks.len())?;
    for &([bid,ask], mass) in &law.marks {
        if mass <= 0. { continue; }
        if bid < 0 && ask == 0 {
            if best[0].saturating_add(bid) <= 0 { return Ok([false;2]); }
            seen[0] = true;
        }
        if ask > 0 && bid == 0 {
            if best[1].checked_add(ask).is_none() { return Ok([false;2]); }
            seen[1] = true;
        }
    }
    Ok(seen)
}

/// All labels in a packet see ONE queue per side. The compound operator
/// has already aggregated service before clipping. Apply the FIFO bound
/// exactly once per side, and use the union bound across the two sides.
fn packet_retained(mark: &JointMark, exposure: &[Option<fifo_window::Exposure>;2]) -> Result<f64> {
    let mut floor = [1.;2];
    let mut seen = [false;2];
    for change in &mark.changes {
        if let Change::Serve { side, lots, .. } = *change {
            if seen[side] { return Err("unaggregated packet service".into()); }
            seen[side] = true;
            if !mark.swept[side] {
                floor[side] = exposure[side].ok_or("missing FIFO exposure")?.retained(lots)?;
            }
        }
    }
    if floor[0] == 1. { return Ok(floor[1]); }
    if floor[1] == 1. { return Ok(floor[0]); }
    Ok(Interval::point(floor[0]).sub(Interval::point(1.).sub(Interval::point(floor[1]))?)?.lower.max(0.))
}

/// Stop after the identified execution and before independent redraws.
/// Explicit rows still use complete() for known vacancies. Projected
/// rows require one supported outward move or retain the left limit.
fn mark_cash_exits(state: &ModelState, event: &mut PredictedEvent,
    projected: bool, away: [bool;2], tick: i64, exposure: &[Option<fifo_window::Exposure>;2], work: &mut dyn SolverWork,
) -> Result<f64> {
    if event.rate == 0. && event.marks.is_empty() { return Ok(0.); }
    normalize(&event.marks)?;
    let before = state.core.economic_bbo_atoms.ok_or("opening has no best")?;
    let mut lost = 0.;
    for mark in &mut event.marks {
        work.charge(mark.changes.len().saturating_add(1))?;
        if !(0.0..=1.0).contains(&mark.probability) {
            return Err("invalid public mark share".into());
        }
        let next = state_after_mark(state, mark)?;
        let after = next.economic_bbo_atoms.ok_or("public mark lost best")?;
        if projected {
            let floor = packet_retained(mark, exposure)?;
            if floor < 1. {
                let retained = Interval::point(mark.probability).scale(floor)?.lower.max(0.);
                lost += mark.probability - retained;
                mark.probability = retained;
            }
        }
        let vacated = (0..2).any(|i| before[i] == after[i] && next.orders[i].is_none()
            && (next.touch_lots[i] == Some(0) || (projected && state.core.orders[i].is_some())));
        let supported = projected && vacancy_side(&next,tick).is_some_and(|i|
            away[i] && before[i] == after[i] && state.core.orders[i].is_some()
            && !(before[1-i] == after[1-i] && next.orders[1-i].is_none()
                && (next.touch_lots[1-i] == Some(0) || state.core.orders[1-i].is_some())));
        if vacated && projected && !supported {
            lost += mark.probability;
            mark.probability = 0.;
        } else {
            mark.cash_exit = supported || (!vacated && (projected || before != after));
        }
    }
    if lost == 0. { return Ok(0.); }
    event.marks.retain(|m| m.probability > 0.);
    let kept = event.marks.iter().map(|m| m.probability).sum::<f64>();
    let stopped = event.rate * (lost / (kept + lost));
    let rate = event.rate * (kept / (kept + lost));
    if stopped == 0. || rate == 0. {
        // The complete original clock is representable. Retain it on
        // the unknown branch if either positive child would underflow.
        event.marks.clear();
        return Ok(std::mem::replace(&mut event.rate, 0.));
    }
    if !stopped.is_finite() || !rate.is_finite() {
        return Err("Unknown: projected intensity out of range".into());
    }
    event.rate = rate;
    for m in &mut event.marks { m.probability /= kept; }
    Ok(stopped)
}

fn stop_double_redraw(event: &mut PredictedEvent, best: [i64; 2]) -> Result<f64> {
    normalize(&event.marks)?;
    let mut lost = 0.;
    event.marks.retain(|mark| {
        let redraw = mark.changes.iter().any(|change| matches!(change,
            Change::EconomicBbo(Some(next)) if next[0] != best[0] && next[1] != best[1]));
        if redraw { lost += mark.probability; }
        !redraw
    });
    if lost == 0. { return Ok(0.); }
    let kept: f64 = event.marks.iter().map(|m| m.probability).sum();
    let stopped = event.rate * (lost / (lost + kept));
    let rate = event.rate * (kept / (lost + kept));
    if !(stopped > 0. && stopped.is_finite()) || (kept > 0. && rate == 0.) {
        return Err("Unknown: double redraw intensity out of range".into());
    }
    event.rate = rate;
    if kept == 0. { event.marks.clear(); }
    else { for m in &mut event.marks { m.probability /= kept; } }
    Ok(stopped)
}

#[cfg(test)]
#[test]
fn double_redraw_conserves_clock_and_preserves_one_sided_marks() {
    let mark = |next, probability| JointMark { cash_exit: false, swept: [false; 2], driver: 0, demand_delta: [0; 2], probability,
        changes: vec![Change::EconomicBbo(Some(next))], condition: 0, phase: None, observed: true };
    let mut event = PredictedEvent { rate: 8., marks: vec![mark([8,10],0.25), mark([9,11],0.75)] };
    assert_eq!(stop_double_redraw(&mut event,[9,10]).unwrap(), 0.);
    assert_eq!(stop_double_redraw(&mut event,[9,12]).unwrap(), 2.);
    assert_eq!(event.rate,6.);
    assert_eq!(event.marks[0].probability,1.);
    assert_eq!(stop_double_redraw(&mut event,[10,12]).unwrap(), 6.);
    assert_eq!(event.rate,0.);
    assert!(event.marks.is_empty());
}

fn normalize(marks: &[JointMark]) -> Result<()> {
    let total: f64 = marks.iter().map(|mark| mark.probability).sum();
    if !(total > 0.0) || (total - 1.0).abs() > 64.0 * f64::EPSILON * marks.len().max(1) as f64 {
        return Err("event marks are not one law".into());
    }
    Ok(())
}

impl ProductionLaw<'_> {
    /// First-exit cash growth under the finite reference (§4.4 ETFSP
    /// boundary). Inventory repricing telescopes. Bound the running
    /// range for matched cash legs and the absolute ceiling separately
    /// for friction. Fees rounded up per atom are subadditive, so each
    /// range extension can be charged independently.
    fn committed_boundary(
        &self, state: &ModelState, window: crate::control::publication::BoundaryWindow,
        release: &crate::control::publication::ReleaseInputs<'_>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<CashGrowth>> {
        let contract = release.contract;
        let core = &state.core;
        let Some(clearance) = contract.liquidation_fee_18 else { return Ok(None) };
        let Some(taker) = release.disposal_economics.pricing.taker_fee else { return Ok(None) };
        let Some([bid, ask]) = core.economic_bbo_atoms else { return Ok(None) };
        let Some(growth) = self.growth else { return Ok(None) };
        let local = std::sync::OnceLock::new();
        let closure = self.boundaries.map_or(&local, |memo| &memo.condition_closed);
        let closed = match closure.get() {
            Some(known) => known,
            None => {
                let computed = closed_conditions(self.condition, work)?;
                closure.get_or_init(|| computed)
            }
        };
        if closed.get(core.market) != Some(&true) { return Ok(None); }
        if bid <= 0 || ask <= bid
            || !contract.fee_schedule.as_ref().is_some_and(|s| s.usable_at(release.cutoff_ns / 1_000_000))
        { return Ok(None); }
        // Inherited limits may be outside the touch. All new inventory
        // absorption orders are posted at the contemporaneous touch.
        let mut top = ask;
        let mut bottom = bid;
        let commands = core.pending.iter().flatten()
            .chain(core.deferred.iter().flatten().map(|intent| &intent.command))
            .chain(core.reduce.iter().map(|reduce| &reduce.command));
        if self.phases[2].is_err() && commands.clone()
            .any(|command| matches!(command.kind, CommandKind::Amend { .. }))
        { return Ok(None); }
        for ticks in core.orders.iter().flatten().map(|order| order.price_ticks)
            .chain(commands.filter_map(|command| command.replacement.map(|order| order.price_ticks)))
            .chain(core.own_level.iter().flatten().map(|level| level.price_ticks))
        {
            let Some(price) = ticks.checked_mul(self.tick_atoms) else { return Ok(None) };
            top = top.max(price);
            bottom = bottom.min(price);
        }
        let scale = 10_i128.pow(crate::facts::MARK_EXACT_SCALE.into());
        let basis = growth.basis;
        let Some(current) = core.official_mark_exact_atoms else { return Ok(None) };
        let ceiling = (i128::from(top) * scale).checked_add(basis / 2 + basis % 2)
            .ok_or("Unknown: Mark ceiling overflow")?.max(current);
        let max_mark = i64::try_from(ceiling / scale + i128::from(ceiling % scale != 0))
            .map_err(|_| "Unknown: Mark outside price units")?;
        let low_mark = (i128::from(bottom) * scale).saturating_sub(basis / 2 + basis % 2).min(current);
        let floor = bottom.saturating_sub(growth.sweep_atoms).min((low_mark.max(0) / scale) as i64).max(0);
        let Some(cap) = top.checked_add(growth.sweep_atoms).map(|p| p.max(max_mark)) else { return Ok(None) };
        // Ordinary reference fills are bounded by the two-sided commitment
        // potential (final plan §3.2): P_b, P_a bound the cumulative Maker
        // buys and sells, the declared inventory absorption included.
        // Liquidation is accounted separately.
        // Disposal never sends a fresh Maker order. The synthetic
        // opposite leg of the ordinary absorption policy ends at T.
        let [buy, sell] = if window.disposal { core.committed_lots()? } else { core.commitment_potential()? };
        let atoms = |lots: u64| release.economics.pricing.quantity_atoms(lots);
        let purchases = atoms(buy)?;
        let sales = atoms(sell)?;
        let q = release.economics.pricing.quantity_atoms(core.inventory)?;
        let fifo = (|| -> Option<FifoGate> {
            let batch = growth.max_service?;
            if q != 0 || !growth.static_print
                || core.reduce.is_some() || core.deferred.iter().any(Option::is_some)
                || core.unreported.iter().any(Option::is_some) || core.own_level.iter().any(Option::is_some)
            { return None; }
            // While flat the reference can only retire inherited generations.
            // A pending Post joins behind the surviving external level. Until
            // a shift or a first execution, the opposite unowned touch cannot
            // serve this queue. Ignore it even if it has no lots ahead.
            let mut active = [false; 2];
            let mut blockers = u64::MAX;
            for side in 0..2 {
                let best = [bid, ask][side];
                if let Some(order) = core.orders[side] {
                    if order.price_ticks.checked_mul(self.tick_atoms)? != best
                        || order.ahead > core.touch_lots[side]? { return None; }
                    active[side] = true;
                    blockers = blockers.min(order.ahead);
                }
                if let Some(cmd) = core.pending[side] {
                    if cmd.kind != CommandKind::Post || cmd.replacement?.price_ticks.checked_mul(self.tick_atoms)? != best
                        || active[side] { return None; }
                    active[side] = true;
                    blockers = blockers.min(core.touch_lots[side]?);
                }
            }
            let service = match active {
                [true, false] => growth.side_rate[0],
                [false, true] => growth.side_rate[1],
                [true, true] => growth.rate,
                _ => return None,
            };
            // Reaching our first lot consumes strictly more than the
            // initial blockers. A one-lot cancellation also costs a point.
            let events = (blockers / batch).checked_add(1)?;
            if events == 1 { return None; }
            let mut removal = Interval::point(0.0);
            let mut addition = Interval::point(0.0);
            for (side, held) in active.into_iter().enumerate() {
                if !held { continue; }
                let level = core.touch_lots[side]?.checked_add(events - 1)?;
                let (join, leave) = self.level_rates(side).ok()?;
                removal = removal.add(Interval::point(leave * level as f64)).ok()?;
                addition = addition.add(Interval::point(join)).ok()?;
            }
            Some(FifoGate { events, service, removal: removal.upper, addition: addition.upper, shift: growth.shift_rate })
        })();
        let fifo_key = fifo.map(|g| [g.events, g.service.to_bits(), g.removal.to_bits(), g.addition.to_bits()]);
        let passive_only = self.report.is_some_and(|law| law.rate().is_none())
            && core.unreported.iter().all(Option::is_none) && core.reduce.is_none()
            && core.deferred.iter().all(Option::is_none)
            && core.pending.iter().flatten().all(|p| p.kind == CommandKind::Post);
        let basis_low = core.isolated_basis.map(|b| b[0]);
        let touch = (0..2).all(|side| {
            let at_best = |ticks: i64| ticks.checked_mul(self.tick_atoms) == Some([bid, ask][side]);
            core.orders[side].is_none_or(|o| at_best(o.price_ticks))
                && core.pending[side].is_none_or(|cmd| cmd.replacement.is_some_and(|o| at_best(o.price_ticks)))
                && core.own_level[side].is_none()
        });
        let key = GrowthKey { touch, mark: current, basis_low, passive_only, single_switch: window.single_switch, fifo: fifo_key, bid, ask, cap, floor, max_mark, purchases, sales, q, cursor: state.funding_cursor };
        if let Some(cached) = self.boundaries.and_then(|memo| memo.read(&key)) { return Ok(Some(cached)); }
        work.charge(contract.maintenance.len().saturating_add(1))?;
        // A forced close may retire all of q before any delayed fills.
        // Only same-direction inventory can enlarge the peak. Never net
        // opposite inventory against commitments across a liquidation.
        let long = q.max(0).checked_add(purchases).ok_or("Unknown: long commitment overflow")?;
        let short = sales.checked_sub(q.min(0)).ok_or("Unknown: short commitment overflow")?;
        let peak = long.max(short);
        // A reduction only retires inventory. Across reversals every
        // reduced atom was either present now or supplied by a committed fill.
        let opening = i128::from(purchases) + i128::from(sales);
        let reduced = i128::from(q).abs() + opening;
        let money = Interval::from_integer(10_i128.pow(contract.money_decimals.into()));
        let computed;
        let tail = match self.boundaries {
            Some(memo) => match memo.funding_tail.get() {
                Some(tail) => tail,
                None => { let tail = funding_rate_tail(release, work)?; memo.funding_tail.get_or_init(|| tail) }
            },
            None => { computed = funding_rate_tail(release, work)?; &computed }
        };
        let rate = *tail.get(state.funding_cursor).ok_or("Unknown: Funding cursor outside frozen calendar")?;
        // Pair each bought atom with a sale, including initial inventory
        // at X and final inventory at terminal X. Conservation makes the
        // two counts equal, at most |q| + purchases + sales even across
        // forced closes. Each pair costs at most the running range, while
        // fees and Funding still use absolute price and peak inventory.
        // Charge the full clearance only on paths that can reach it.
        // For expansion X (integer atoms), 1{X > R} <= X/(R+1).
        // Keep the price-dependent part of the fee on every jump. No
        // assumption of independence between fills, marks and liquidation.
        // With one indivisible lot, an immediate protective execution
        // closes the entire position. collateral_fill resets the basis at
        // zero. The fee is cash, never a debit to surviving collateral.
        let single = passive_only && peak == contract.units().lot;
        let maker = release.economics.pricing.maker_fee;
        let radius = if rate == 0.0 && clearance > 0 && basis_low.is_some() && floor > 0 {
            work.charge(floor.ilog2() as usize + 2)?;
            let debit = |price| {
                let unit = Interval::from_integer(contract.notional(price, 1).ok()?).div_positive(money).ok()?;
                let passive = maker.collateral_debit(price, unit, money, opening, false)?;
                if single { return Some(passive); }
                passive.checked_add(taker.collateral_debit(price, unit, money, reduced, true)?)
            };
            basis_low.and_then(|low| solvent_radius(contract, low, q, peak, floor, cap, debit))
        } else { None };
        // Without forced closure the first protective reduction reserves
        // every same-side remainder and refuses any opposite commitment.
        // Thereafter no new Maker can post and inventory cannot reverse.
        // Pair count is max(q+ + buys, q- + sells). Above the solvent
        // radius restore the full reversal bound, including base spread.
        let pairs = if passive_only && radius.is_some() { i128::from(peak) } else { reduced };
        let extra_spread = Interval::from_integer(contract.notional(cap - floor, 1)?).div_positive(money)?
            .mul(Interval::from_integer(reduced - pairs))?;
        let clearance_unit = |price| -> Result<Interval> {
            Interval::from_integer(contract.notional(price, 1)?).div_positive(money)?
                .mul(Interval::from_integer(clearance))?
                .div_positive(Interval::from_integer(10_i128.pow(18)))
        };
        let intercept = clearance_unit(cap)?.add(Interval::point(1.0).div_positive(money)?)?;
        let terms = |price: i64, mark: i64, range: i64, base: bool| -> Result<f64> {
            let unit = Interval::from_integer(contract.notional(price, 1)?).div_positive(money)?;
            let maker = release.economics.pricing.maker_fee.absolute_fee_per_atom(price, unit)?;
            let taker = taker.absolute_fee_per_atom(price, unit)?;
            // Round the total clearance charge once per retired atom,
            // not again for each intervening BBO move.
            let liquidation = match (base, radius) {
                (true, None) => intercept,
                (true, Some(_)) => Interval::point(0.0),
                (false, None) => clearance_unit(price)?,
                (false, Some(r)) => clearance_unit(price)?.add(intercept.mul(Interval::from_integer(price.into()))?
                    .div_positive(Interval::from_integer(i128::from(r) + 1))?)?,
            };
            let fees = maker.mul(Interval::from_integer(opening))?
                .add(taker.add(liquidation)?.mul(Interval::from_integer(reduced))?)?;
            let marked = Interval::from_integer(contract.notional(mark, peak)?).div_positive(money)?;
            let friction = fees.add(marked.scale(rate)?)?.upper;
            let spread = Interval::from_integer(contract.notional(range, 1)?).div_positive(money)?;
            let mut value = spread.mul(Interval::from_integer(if base { pairs } else { reduced }))?;
            if !base && pairs < reduced && let Some(r) = radius {
                value = value.add(extra_spread.mul(Interval::from_integer(price.into()))?
                    .div_positive(Interval::from_integer(i128::from(r) + 1))?)?;
            }
            Ok(value.add(Interval::point(friction))?.upper)
        };
        let symmetric = terms(cap, max_mark, cap - floor, true)?;
        // The |q| initial legs are paired at the known economic mid X,
        // never at an adversarial endpoint. Each long therefore earns
        // [floor-X, cap-X] before expansion; reverse this for a short.
        // All new pairs, forced closures, fees and jumps retain their
        // full bounds. Evaluate distances in doubled atoms (odd spreads).
        let (lower, upper) = if q == 0 {
            (-symmetric, symmetric)
        } else {
            let twice_mid = i128::from(bid) + i128::from(ask);
            let saved = |distance: i128| -> Result<f64> {
                let cash = Interval::from_integer(distance).scale(0.5)?
                    .mul(Interval::from_integer(contract.notional(1, q.checked_abs().ok_or("inventory overflow")?)?))?
                    .div_positive(money)?;
                Ok(Interval::point(symmetric).sub(cash)?.upper)
            };
            let up = saved(twice_mid - 2 * i128::from(floor))?;
            let down = saved(2 * i128::from(cap) - twice_mid)?;
            if q > 0 { (-down, up) } else { (-up, down) }
        };
        let jump = |step| if step == 0 || reduced == 0 { Ok(0.0) } else { terms(step, step, step, false) };
        let slope = jump(growth.step_atoms)?;
        // Every linear price term and the absolute rounded fee ceiling
        // are subadditive, so K * jump(single) covers jump(K * single).
        let packet = match growth.packet {
            Some((single, moments)) => Some((jump(single)?, moments)),
            None => None,
        };
        let answer_slope = jump(growth.answer_step)?;
        // Liquidation remains an exit with the full conditional cash range.
        // Isolated margin and disabled auto-add do not by themselves certify
        // that all deficits are absorbed by the venue; no floor is taken
        // from isolated collateral or presumed insurance compensation.
        if !(lower.is_finite() && upper.is_finite() && slope.is_finite() && slope >= 0.0) {
            return Ok(None);
        }
        let fills = i128::from(buy) + i128::from(sell);
        let reduction_limit = i128::from(core.inventory).abs() + fills;
        // Only a cancellation that retires a resting generation can
        // vacate a level. ReferencePolicy only posts. At the final switch
        // at most one generation per committed side survives. A distinct
        // calendar absorption phase may cancel at both switches and on
        // each intervening inventory change.
        let sides = i128::from(buy > 0) + i128::from(sell > 0);
        let answer_limit = passive_only.then_some(if window.single_switch {
            sides
        } else {
            2 * sides + fills + reduction_limit
        });
        // Separate an isolated one-pair path from the independent
        // exogenous shift clock. Until final retirement the only possible
        // price change on a side is removal of its last own lot. A real cancel
        // and a fill cannot consume the same lot. A protective execution
        // retires the remaining unit, so its subsequent vacate cannot
        // reprice any inventory. Retain the full bound after any shift.
        let no_shift = if window.single_switch && passive_only && touch && maker.exact_zero()
            && growth.static_print && peak == contract.units().lot
            && radius.is_some_and(|r| i128::from(r) >= (fills + reduction_limit) * i128::from(growth.answer_step))
        {
            let scale = Interval::from_integer(scale);
            let price = |x: i64| Interval::from_integer(x.into());
            let mid = price(bid).add(price(ask))?.scale(0.5)?;
            let away = price(growth.answer_step);
            let low = if buy > 0 { price(bid).sub(away)? } else { price(bid) };
            let high = if sell > 0 { price(ask).add(away)? } else { price(ask) };
            let min_mid = low.add(price(ask))?.scale(0.5)?;
            let max_mid = high.add(price(bid))?.scale(0.5)?;
            let offset = Interval::from_integer(basis).div_positive(scale)?.scale(0.5)?
                .max(price(growth.sweep_atoms));
            let mark = Interval::from_integer(current).div_positive(scale)?;
            let band = low.hull(high).hull(mark).hull(min_mid.sub(offset)?).hull(max_mid.add(offset)?);
            // From flat the first trade is at its own touch. A cancellation
            // on the other side can only move that other touch.
            let distance = if q > 0 { band.sub(mid)? }
                else if q < 0 { mid.sub(band)? }
                else { band.sub(price(bid))?.hull(price(ask).sub(band)?) };
            let unit = Interval::from_integer(contract.notional(1, peak)?).div_positive(money)?;
            let path = distance.mul(unit)?.hull(Interval::point(0.0));
            // At most one protective fill. Include the full rounded cost
            // at the highest possible execution price, even on quiet paths.
            let fee = if taker.exact_zero() { Interval::point(0.0) } else {
                let ceiling = i64::try_from(i128::from(cap)
                    + (fills + reduction_limit) * i128::from(growth.answer_step) + 1)
                    .map_err(|_| "Unknown: protective fee price overflow")?;
                taker.official_execution(ceiling, 1).ok_or("Unknown: protective fee unavailable")?
                    .mul(Interval::from_integer(i128::from(peak)))?
                    .hull(Interval::point(0.0))
            };
            Some(path.sub(fee)?)
        } else { None };
        let result = CashGrowth {
            lower, upper, fifo, no_shift, settled: None, flat: q == 0, slope, packet, rate: growth.rate,
            answer_slope, answer_rate: growth.answer_rate, reduction_rate: growth.reduction_rate,
            reduction_limit, answer_limit, static_print: growth.static_print.then_some((growth.shift_rate, fills, passive_only && window.single_switch)),
        };
        if let Some(memo) = self.boundaries { memo.keep(key, result, work)?; }
        Ok(Some(result))
    }
}

impl ProductionLaw<'_> {
    pub(crate) fn merged_root(
        &self, state: &ModelState, window: crate::control::publication::BoundaryWindow,
        release: &crate::control::publication::ReleaseInputs<'_>,
        counts: crate::control::condition::projection::Projection, work: &mut dyn SolverWork,
    ) -> Result<Option<crate::control::value::reward_moments::RewardMoments>> {
        use crate::control::value::reward_moments::RewardMoments;
        // A stopped packet is an internal boundary, never a fresh cut.
        if state.print_exit { return Ok(None); }
        if crate::control::terminal::settled_wealth_is_final(&state.core) {
            return RewardMoments::deterministic(Interval::point(0.)).map(Some);
        }
        let Some(price) = self.growth else { return Ok(None) };
        let Some(cash) = self.committed_boundary(state, window, release, work)? else { return Ok(None) };
        cash.continuous_moments(window.duration, price.shift_rate, counts).map(Some)
    }
}

impl ProductionLaw<'_> {
    pub(crate) fn censored_post(&self, state: &ModelState, work: &mut dyn SolverWork) -> Result<bool> {
        // Pending Posts cannot fill. Once accepted the public packet
        // partition is valid only without private reweighting, since a
        // missing label can participate in the same fill-tilt group.
        let c = &state.core;
        let resting = c.orders.iter().any(Option::is_some);
        if c.inventory != 0 || (resting && self.fill_tilt != [0.; 2])
            || c.reduce.is_some() || c.deferred.iter().any(Option::is_some)
            || c.unreported.iter().any(Option::is_some) || c.awaiting_receipt.iter().any(Option::is_some)
            || (!resting && c.pending.iter().all(Option::is_none))
            || c.pending.iter().flatten().any(|p| p.kind != CommandKind::Post || p.replacement.is_none())
            // PriceGrowth already certifies the shift, mark and required
            // command clocks. Level events check their own local inputs.
            || self.growth.is_none()
        { return Ok(false); }
        // Even a completely observed external print can cross a quote
        // held by our own remainder. The actual race determines whether
        // any mass stops. A zero exit rate creates no boundary.
        Ok(resting || c.touch_lots.iter().all(Option::is_some) || self.gap_support(state, work)?.missing(state))
    }

    // Before the first public packet, flat at-touch Post decisions
    // have no inventory reaction. Internal joins and cancellations
    // cannot vacate the best (the last unowned lot is protected).
    // They affect neither the Post clock nor whether a Post crosses.
    // The queue representative may therefore stand for ALL legal
    // depths until that packet, never for service or a fill prediction.
    pub(crate) fn silent_depth(&self, state: &ModelState) -> bool {
        let c = &state.core;
        if state.print_exit || self.fill_tilt != [0.; 2] || self.growth.is_none()
            || c.inventory != 0 || c.reduce.is_some() || c.official_mark_exact_atoms.is_none()
            || c.deferred.iter().any(Option::is_some) || c.unreported.iter().any(Option::is_some)
            || c.awaiting_receipt.iter().any(Option::is_some) || c.own_level.iter().any(Option::is_some)
        { return false; }
        let Ok(best) = bbo_ticks(state, self.tick_atoms, "opening") else { return false };
        let mut active = false;
        for (side, price) in best.into_iter().enumerate() {
            let Some(level) = c.touch_lots[side] else { return false };
            if let Some(order) = c.orders[side] {
                if order.price_ticks != price || order.ahead > level || c.pending[side].is_some() {
                    return false;
                }
                active = true;
            } else if level == 0 { return false; }
            if let Some(post) = c.pending[side] {
                if post.kind != CommandKind::Post || post.replacement.is_none_or(|o| o.price_ticks != price) {
                    return false;
                }
                active = true;
            }
        }
        active
    }

    pub(crate) fn opening_race(&self, state: &ModelState, work: &mut dyn SolverWork,
        projected_ns: Option<u64>, compress_redraw: bool,
    ) -> Result<(super::generator::Prediction, f64)> {
        let mut events = Vec::new();
        let (_, rate) = self.predict_clocks(state, &mut events, work, true, projected_ns, compress_redraw)?;
        Ok((super::generator::Prediction { hawkes: None,
            events: Arc::new(events), shift: None }, rate))
    }

    pub(crate) fn sparse_frontier(&self, state: &ModelState, work: &mut dyn SolverWork) -> Result<bool> {
        if state.print_exit { return Ok(true); }
        if state.core.orders.iter().all(Option::is_none) && state.core.inventory == 0 { return Ok(false); }
        Ok(self.gap_support(state, work)?.missing(state) && !self.censored_post(state, work)?)
    }

    pub(crate) fn beyond_depth_support(&self, state: &ModelState) -> bool {
        let Some(queue) = self.queue else { return false };
        let Ok(best) = bbo_ticks(state, self.tick_atoms, "depth support") else { return false };
        (0..2).any(|side| {
            let Some(level) = state.core.own_level[side] else { return false };
            let distance = if side == 0 { best[0].checked_sub(level.price_ticks) }
                else { level.price_ticks.checked_sub(best[1]) };
            distance.is_some_and(|d| d > 0 && queue.depth_rates(side, d as u64)
                .is_err_and(|reason| reason.starts_with("Unknown:")))
        })
    }


    pub(crate) fn boundary_certificate(
        &self, state: &ModelState, window: crate::control::publication::BoundaryWindow,
        release: &crate::control::publication::ReleaseInputs<'_>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<crate::control::value::reward_moments::BoundaryCertificate>> {
        use crate::control::value::reward_moments::{BoundaryCertificate, RewardMoments};
        work.charge(1)?;
        let horizon = window.duration;
        horizon.validate()?;
        if horizon.lower < 0.0 { return Err("negative first exit horizon".into()); }
        if crate::control::terminal::settled_wealth_is_final(&state.core) {
            return Ok(Some(BoundaryCertificate { moments: RewardMoments::deterministic(Interval::point(0.0))? }));
        }
        let Some(mut growth) = self.committed_boundary(state, window, release, work)? else { return Ok(None) };
        if state.resolved_exit && vacancy_side(&state.core,self.tick_atoms).is_some() {
            // Already paid execution cash at the pre-completion mid.
            // Include zero or one outward completion now, even at t=0.
            // The running range bound covers repricing AND fee expansion.
            growth.flat = false;
            growth.lower = Interval::point(growth.lower).sub(Interval::point(growth.answer_slope))?.lower;
            growth.upper = Interval::point(growth.upper).add(Interval::point(growth.answer_slope))?.upper;
        }
        if state.print_exit && !state.resolved_exit {
            if !self.censored_post(state, work)? { return Ok(None); }
            // The packet has already occurred. Charge one complete
            // K-bounded price increment before running the future clocks.
            // With a resting order the stopped packet itself may execute
            // any portion of the commitment. Never require another print.
            if state.core.orders.iter().any(Option::is_some) { growth.flat = false; }
            growth.lower = Interval::point(growth.lower).sub(Interval::point(growth.slope))?.lower;
            growth.upper = Interval::point(growth.upper).add(Interval::point(growth.slope))?.upper;
        }
        if state.print_exit || self.censored_post(state, work)? || self.sparse_frontier(state, work)? {
            // Full commitment only. Unknown support cannot justify a
            // queue, quiet-price or passive completion discount.
            growth.fifo = None;
            growth.no_shift = None;
            growth.static_print = None;
        } else if window.passive && growth.no_shift.is_some() {
            growth.settled = self.maker_completion(state, horizon, release, work)?;
        }
        let Some(build) = self.boundaries else { return growth.certificate(horizon).map(Some) };
        let (proof, reused) = build.proofs.0.lock().map_err(|_| "exit proof cache poisoned")?
            .evaluate(growth, horizon, work)?;
        if reused {
            build.reused_proofs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Some(proof))
    }

    pub(crate) fn predict(&self, state: &ModelState, contract: &crate::contracts::Contract, work: &mut dyn SolverWork) -> Result<super::generator::Prediction> {
        use super::generator::Prediction;
        let Some(memo) = self.predictions else {
            let mut events = Vec::new();
            self.predict_state(state, &mut events, work)?;
            return Ok(Prediction { hawkes: None, events: std::sync::Arc::new(events), shift: None });
        };
        // The canonical anchor of the state's relative price structure
        // (`Translation`): one template per relative structure.
        let (key, back) = self.translation.and_then(|t| t.anchor(state, self.tick_atoms, contract))
            .map_or((*state, None), |(key, back)| (key, Some(back)));
        let found = memo.states.lock().map_err(|_| "prediction memo poisoned")?.get_mut(&key).map(|entry| {
            entry.used = true;
            (entry.first, entry.result.clone())
        });
        if let Some((first, found)) = found {
            let events = found.map_err(|reason| reason.to_string())?;
            let rates = self.rates.get(key.core.market).ok_or("missing prediction leaf rates")?;
            if first > events.len() || rates.len() > events.len() - first {
                return Err("prediction support mismatch".into());
            }
            self.template_hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(Prediction { hawkes: Some((first, rates.clone())), events, shift: back });
        }
        let mut predicted_events = Vec::new();
        let refused = work.refusals();
        let predicted = self.predict_state(&key, &mut predicted_events, work);
        let predicted_events = std::sync::Arc::new(predicted_events);
        // A resource stop belongs to this pass, never to the state.
        let cacheable = predicted.as_ref().err().is_none_or(|reason| {
            reason.starts_with("Unknown") && !work.refused_since(refused)
        });
        if cacheable {
            let message = predicted.as_ref().err().map_or(0, |reason| reason.len() + 2 * size_of::<usize>());
            cache_entry(&memo.states, key, message, || {
                let result = match &predicted {
                    Ok(_) => Ok(std::sync::Arc::clone(&predicted_events)),
                    Err(reason) => Err(std::sync::Arc::from(reason.as_str())),
                };
                MemoEntry { used: true, first: predicted.as_ref().copied().unwrap_or(0), result }
            }, work)?;
            if let Some(atoms) = self.level_law_atoms {
                memo.level_law_atoms.fetch_max(atoms.load(std::sync::atomic::Ordering::Relaxed), std::sync::atomic::Ordering::Relaxed);
            }
        }
        predicted?;
        Ok(Prediction { hawkes: None, events: predicted_events, shift: back })
    }
}

impl ProductionLaw<'_> {
    fn gap_support(&self, state: &ModelState, work: &mut dyn SolverWork) -> Result<GapSupport> {
        let leaf = state.core.market;
        let Some(cache) = self.resolutions else { return self.detect_gap(leaf, work) };
        if let Some(&gap) = cache.gaps.lock().map_err(|_| "trade gap cache poisoned")?.get(&leaf) {
            return Ok(gap);
        }
        let gap = self.detect_gap(leaf, work)?;
        cache_entry(&cache.gaps, leaf, 0, || gap, work)?;
        Ok(gap)
    }

    fn detect_gap(&self, leaf: usize, work: &mut dyn SolverWork) -> Result<GapSupport> {
        let unavailable = GapSupport { fixed: false, saturated_through: [u64::MAX; 2] };
        let Some(ConditionRow::Built { trades, .. }) = self.condition.get(leaf) else { return Ok(unavailable) };
        let mut gap = unavailable;
        for (index, t) in trades.iter().enumerate().filter(|(_, t)| t.rate > 0.) {
            // Use exactly the partition that trades() will consume.
            // Empty and tilted classes have unresolved mass, not complete
            // coverage. Never erase a gap found in another channel.
            let resolved = self.resolve(leaf, index, t, work)?;
            gap.fixed |= resolved.missing > 0.;
            if !gap.fixed && resolved.unobserved.is_some() {
                let side = match self.aggressor.get(t.channel) {
                    Some(1) => 1,
                    Some(-1) => 0,
                    _ => return Err("trade channel has no aggressor side".into()),
                };
                let mut largest = None;
                for (_, shares, mass) in &resolved.entries {
                    work.charge(shares.marks.len())?;
                    for (mark, probability) in &shares.marks {
                        if *mass * probability.midpoint() > 0.0 {
                            largest = largest.max(mark.ordinary_lots.and_then(|q| u64::try_from(q).ok()));
                        }
                    }
                }
                if let Some(cap) = largest {
                    gap.saturated_through[side] = gap.saturated_through[side].min(cap);
                } else {
                    gap.fixed = true;
                }
            }
        }
        Ok(gap)
    }

    fn predict_state(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<usize> {
        self.predict_clocks(state, out, work, false, None, false).map(|v| v.0)
    }

    fn predict_clocks(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork, opening: bool, projected_ns: Option<u64>, compress_redraw: bool) -> Result<(usize, f64)> {
        if state.print_exit { return Err("Unknown: stopped packet has no point law".into()); }
        let row = self.condition.get(state.core.market).ok_or("unknown public condition leaf")?;
        let ConditionRow::Built { trades, .. } = row else {
            return Err("Unknown: no observed exposure in this public condition".into());
        };
        let first = out.len();
        let projected = projected_ns.is_some();
        if (projected || compress_redraw) && (!opening || !self.silent_depth(state)) {
            return Err("invalid opening projection".into());
        }
        if projected {
            for side in 0..2 { self.level_rates(side)?; }
        } else {
            self.queue_removals(state, out)?;
            self.levels(state, out)?;
            self.own_levels(state, out)?;
        }
        // The Mark is a coordinate of every state that carries one: it
        // evolves by its own law whether or not the state's capital reads
        // it now. A state whose capital reads the Mark needs one.
        if state.core.official_mark_exact_atoms.is_none() && (state.core.inventory != 0 || !state.core.settled()) {
            return Err("Unknown: no Official Mark for a state whose capital reads it".into());
        }
        let first_trade = out.len();
        let mut gaps = Vec::new();
        if opening {
            crate::control::inventory::reserve_solver_items::<f64>(work, trades.len())?;
            gaps.reserve_exact(trades.len());
        }
        self.trades(state, row, out, opening.then_some(&mut gaps), projected_ns, work)?;
        let labels = trades.iter().filter(|t| t.rate > 0.).enumerate()
            .map(|(i, t)| (t.channel, if opening { gaps[i] } else { 0. }));
        // The packet power tables are temporary. The resulting event
        // support alone escapes, and no cache is written by compose.
        let mut stopped = crate::control::inventory::with_workspace(work,
            |&(_, retained)| retained,
            |work| {
                let stopped = packet::compose(state, self.tick_atoms, self.market, labels, out, first_trade, opening, work)?;
                let retained = out[first_trade..].iter().fold(0u64, |sum, event| {
                    event.marks.iter().fold(sum.saturating_add(crate::control::inventory::vec_heap(&event.marks)),
                        |sum, mark| sum.saturating_add(crate::control::inventory::vec_heap(&mark.changes)))
                });
                Ok((stopped, retained))
            },
        )?.0;
        let gap_bytes = crate::control::inventory::vec_heap(&gaps);
        drop(gaps);
        work.release_scratch(gap_bytes);
        let trade_end = out.len();
        stopped += self.shifts(state, out, opening)?;
        if projected || compress_redraw {
            // A packet shares one latent queue. Do not multiply per-label
            // guarantees when several labels can serve it simultaneously.
            let mut exposure = [None; 2];
            if let Some(ns) = projected_ns {
                for (side, slot) in exposure.iter_mut().enumerate() {
                    if let Some(order) = state.core.orders[side] {
                        let (joins, deaths) = self.level_rates(side)?;
                        let odds = self.queue.ok_or("missing FIFO removal law")?.ahead_odds;
                        *slot = Some(fifo_window::Exposure::new(order.ahead,order.remaining,ns,joins,deaths,odds)?);
                    }
                }
            }
            let away = if projected && state.core.orders.iter().any(Option::is_some) {
                vacancy_support(self.shift.as_ref().map_err(|reason| unknown(reason))?,
                    bbo_ticks(state,self.tick_atoms,"opening vacancy")?,work)?
            } else { [false;2] };
            for event in &mut out[first_trade..] {
                stopped += mark_cash_exits(state, event, projected, away, self.tick_atoms, &exposure, work)?;
            }
        } else if opening && state.core.touch_lots.iter().all(Option::is_some) {
            // Both new best depths would be drawn independently. Stop
            // before their Cartesian product, on the entire joint mark.
            // Only the opening cash solver has a full jump certificate.
            // Count/forecast paths still require the complete law.
            let best = state.core.economic_bbo_atoms.ok_or("Unknown: no opening touch")?;
            for event in &mut out[first_trade..] {
                work.charge(event.marks.len())?;
                stopped += stop_double_redraw(event, best)?;
            }
        }
        if state.core.official_mark_exact_atoms.is_some() {
            let law = self.mark.as_ref().map_err(|reason| unknown(reason))?;
            let bbo = state.core.economic_bbo_atoms.ok_or("Unknown: no identified BBO for an Official Mark update")?;
            if projected {
                // Stop at the first mark update while still flat. The current
                // BBO plus the entire observed basis range covers every mark
                // at this jump. No subsequent fill sees a stale mark.
                work.charge(law.bases.len())?;
                law.visit(bbo, |_, _| {})?;
                out.push(PredictedEvent { rate: law.rate, marks: vec![JointMark {
                    cash_exit: true, swept: [false; 2], driver: 0, demand_delta: [0; 2], probability: 1.,
                    changes: vec![], condition: state.core.market, phase: None, observed: false,
                }] });
            } else {
                out.push(law.event(bbo, state.core.market)?);
            }
        }
        self.commands(state, out, work)?;
        self.reduction(state, out, work)?;
        self.reports(state, out)?;
        // Every mark's displayed levels and fill reports, completed in place.
        let mut marks = Vec::new();
        for event in &mut out[first..] {
            if opening && event.rate == 0. && event.marks.is_empty() { continue; }
            marks.clear();
            for mark in std::mem::take(&mut event.marks) {
                if mark.cash_exit {
                    crate::control::inventory::reserve_push(work, &mut marks, "marked exits")?;
                    marks.push(mark);
                    continue;
                }
                let original_len = mark.changes.len();
                self.complete(state, mark, &mut marks, 0, work, original_len)?;
            }
            event.marks = std::mem::take(&mut marks);
            crate::control::inventory::with_workspace(work, |_| 0,
                |work| merge_identical(&mut event.marks, work))?;
            normalize(&event.marks)?;
            crate::control::inventory::with_workspace(work, |_| 0, |work| {
                crate::control::forecast::tilt_fill_marks(state, &mut event.marks, self.fill_tilt, self.tick_atoms, work)
            })?;
        }
        // After FIFO, depth and report splitting a representable packet
        // may have children whose individual intensities round to zero.
        // Aggregate them into the certified unknown-packet clock with a
        // fused multiply-add. Other event types have no such certificate.
        if opening && stopped > 0.0 {
            for event in &mut out[first_trade..trade_end] {
                work.charge(event.marks.len())?;
                let rate = event.rate;
                if rate >= 1.0 { continue; }
                let mut lost = 0.0;
                event.marks.retain(|m| {
                    if m.probability > 0.0 && m.probability * rate == 0.0 {
                        lost += m.probability;
                        false
                    } else { true }
                });
                if lost == 0.0 { continue; }
                let kept: f64 = event.marks.iter().map(|m| m.probability).sum();
                if kept == 0. && event.marks.is_empty() {
                    stopped += rate;
                    event.rate = 0.;
                    continue;
                }
                if !(kept > 0.0) { return Err("Unknown: no representable print clock".into()); }
                stopped = rate.mul_add(lost / (kept + lost), stopped);
                event.rate = rate * (kept / (kept + lost));
                for m in &mut event.marks { m.probability /= kept; }
            }
        }
        if opening { out.retain(|event| event.rate > 0.); }
        Ok((first_trade, stopped))
    }
}

#[test]
fn projected_public_race_equals_explicit_silent_chain() {
    // Pending, installed, rejected and stopped. Two possible depths and
    // two Mark states per live phase. Compare every uniformized power,
    // including after installation. No sampling.
    let shift = ShiftLaw { rate: 6., marks: vec![([1, 1], 0.5), ([1, 0], 0.5)] };
    let stop = opening_clock([10, 11], &shift, [2., 3.].into_iter()).unwrap();
    let mut full = [0_f64; 10];
    let mut reduced = [1_f64, 0., 0., 0.];
    full[0] = 1.;
    let lambda = 128.;
    for _ in 0..250 {
        let mut next = full;
        for i in 0..8 {
            let mut send = |j: usize, rate: f64| {
                let p = full[i] * rate / lambda;
                next[j] += p;
                next[i] -= p;
            };
            send(i ^ 1, if i % 2 == 0 { 43. } else { 83. });
            send(i ^ 2, 9.);
            send(9, 8.);
            if i < 4 { send(i + 4, 13.); send(8, 2.); }
        }
        full = next;
        let [p, w, r, e] = reduced;
        reduced = [p * (1. - (stop + 15.) / lambda),
            w * (1. - stop / lambda) + p * 13. / lambda,
            r + p * 2. / lambda, e + (p + w) * stop / lambda];
        let exact = [full[..4].iter().sum(), full[4..8].iter().sum(), full[8], full[9]];
        for (a, b) in exact.into_iter().zip(reduced) { assert!((a-b).abs() < 2e-14); }
    }
}

#[test]
fn silent_mark_validation_matches_full_support() {
    let mut law = MarkUpdateLaw { rate: 2., bases: vec![(-2, 0.25), (2, 0.75)] };
    let mut points = Vec::new();
    law.visit([100, 101], |x, p| points.push((x,p))).unwrap();
    let event = law.event([100, 101], 0).unwrap();
    for ((exact_atoms, p), mark) in points.into_iter().zip(event.marks) {
        assert_eq!(mark.changes, vec![Change::OfficialMark { exact_atoms }]);
        assert_eq!(mark.probability, p);
    }
    law.bases[0].0 = 1;
    assert!(law.visit([100, 101], |_, _| {}).is_err());
    assert!(law.event([100, 101], 0).is_err());
}


#[cfg(test)]
mod marked_opening_tests {
    use super::*;
    use crate::control::kernel::joint_fill::{State, Order};
    use crate::joint::control::OrderKey;

    fn bid(ahead: u64) -> ModelState {
        let order = Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead, remaining: 2 };
        ModelState::normalized(State {
            market: 0, economic_bbo_atoms: Some([100, 101]), touch_lots: [Some(ahead + 3), Some(3)],
            own_level: [None; 2], official_mark_exact_atoms: None, rounded_mark: false,
            isolated_basis: None, time: 0, orders: [Some(order), None], pending: [None; 2],
            deferred: [None; 2], awaiting_receipt: [None; 2], sent_ns: [None; 2],
            unreported: [None; 2], ahead_bound: [None; 2], seen_remaining: [None; 2],
            reduce: None, fills: [0; 2], inventory: 0,
        }, [0; 2])
    }

    fn deterministic() -> [Option<fifo_window::Exposure>;2] {
        [Some(fifo_window::Exposure::new(3,2,0,1.,1.,1.).unwrap());2]
    }

    fn print(service: u64, price: [i64; 2], p: f64) -> JointMark {
        JointMark { cash_exit: false, swept: [false; 2], driver: 1, demand_delta: [0; 2], probability: p,
            changes: vec![Change::Serve { side: 0, price_ticks: 100, lots: service },
                Change::EconomicBbo(Some(price))], condition: 0, phase: None, observed: true }
    }

    #[test]
    fn fifo_right_limit_preserves_partial_fill_and_inventory() {
        for ahead in 0..8 {
            for service in 0..12 {
                let state = bid(ahead);
                let mut event = PredictedEvent { rate: 7., marks: vec![print(service, [100,102], 1.)] };
                assert_eq!(mark_cash_exits(&state, &mut event, false, [false;2], 1, &deterministic(), &mut 100usize).unwrap(), 0.);
                assert!(event.marks[0].cash_exit);
                let post = state_after_mark(&state, &event.marks[0]).unwrap();
                let fill = service.saturating_sub(ahead).min(2);
                assert_eq!(post.inventory, fill as i64);
                assert_eq!(post.unreported[0].map_or(0, |r| r.lots), fill);
                assert_eq!(post.orders[0].map_or(0, |o| o.remaining), 2-fill);
                assert_eq!(post.commitment_potential().unwrap(), [2-fill,2]);
            }
        }
    }

    #[test]
    fn projected_packet_intersects_sides_without_independence() {
        let queue = fifo_window::Exposure::new(3,2,100_000_000,1.,0.1,1.).unwrap();
        let exposure = [Some(queue);2];
        let p = queue.retained(4).unwrap();
        assert!(p > 0.5 && p < 1.);
        let mut m = print(4,[100,101],1.);
        assert_eq!(packet_retained(&m,&exposure).unwrap(),p);
        m.changes.push(Change::Serve {side:1,price_ticks:101,lots:4});
        let both = packet_retained(&m,&exposure).unwrap();
        assert!(both <= 2.*p-1. && both > 2.*p-1.-1e-12 && both < p*p);
        m.swept[1] = true;
        assert_eq!(packet_retained(&m,&exposure).unwrap(),p);
        m.changes.push(Change::Serve {side:0,price_ticks:100,lots:1});
        assert!(packet_retained(&m,&exposure).is_err());
    }

    #[test]
    fn projected_packet_preserves_total_intensity_and_conditional_fill() {
        let state = bid(3);
        let queue = fifo_window::Exposure::new(3,2,100_000_000,1.,0.1,1.).unwrap();
        let mut e = PredictedEvent { rate:8.,marks:vec![print(4,[100,101],0.75),print(5,[99,101],0.25)] };
        e.marks[1].swept[0] = true;
        let lost = mark_cash_exits(&state,&mut e,true,[false;2],1,&[Some(queue),None],&mut 100usize).unwrap();
        assert!((lost+e.rate-8.).abs()<1e-12);
        assert!((e.rate*e.marks[0].probability-6.*queue.retained(4).unwrap()).abs()<1e-12);
        assert!((e.rate*e.marks[1].probability-2.).abs()<1e-12);
        assert_eq!(state_after_mark(&state,&e.marks[0]).unwrap().inventory,1);
        assert_eq!(state_after_mark(&state,&e.marks[1]).unwrap().inventory,2);
    }

    #[test]
    fn vacancy_keeps_execution_and_does_not_reweight_the_sweep() {
        let state = bid(3);
        let mut e = PredictedEvent { rate: 8., marks: vec![
            print(5,[100,101],0.75), print(5,[99,101],0.25)] };
        let shift = ShiftLaw { rate: 1., marks: vec![([-1,0],1.)] };
        let away = vacancy_support(&shift,[100,101],&mut 100usize).unwrap();
        assert_eq!(away, [true,false]);
        assert_eq!(mark_cash_exits(&state,&mut e,true,away,1,&deterministic(),&mut 100usize).unwrap(),0.);
        assert_eq!(e.rate,8.);
        assert_eq!(e.marks.len(),2);
        for (i,m) in e.marks.iter().enumerate() {
            let core = state_after_mark(&state,m).unwrap();
            assert!(m.cash_exit);
            assert_eq!(core.inventory,2);
            assert_eq!(m.probability,[0.75,0.25][i]);
            assert_eq!(vacancy_side(&core,1),[Some(0),None][i]);
        }
    }

    #[test]
    fn projected_vacancy_never_transfers_mass_to_profitable_sweep() {
        let mut e = PredictedEvent { rate: 8., marks: vec![
            print(5,[100,101],0.75), print(5,[99,101],0.25)] };
        assert_eq!(mark_cash_exits(&bid(3), &mut e, true, [false;2], 1, &deterministic(), &mut 100usize).unwrap(), 6.);
        assert_eq!(e.rate,2.);
        assert_eq!(e.marks.len(),1);
        assert_eq!(e.marks[0].probability,1.);
        assert!(e.marks[0].cash_exit);
    }

    #[test]
    fn marked_clock_retains_opposite_cash_signs_at_equal_total_rate() {
        let state = bid(0);
        for good in [1.,9.] {
            let mut e = PredictedEvent { rate: 10., marks: vec![
                print(2,[100,102],good/10.),print(2,[98,100],(10.-good)/10.)] };
            assert_eq!(mark_cash_exits(&state, &mut e, false, [false;2], 1, &deterministic(), &mut 100usize).unwrap(),0.);
            let mut edge = crate::control::value::reward_moments::RewardEdge::new(0);
            for m in &e.marks {
                assert!(m.cash_exit);
                let s = state_after_mark(&state,m).unwrap();
                let [b,a] = s.economic_bbo_atoms.unwrap();
                let cash = s.inventory as f64 * ((b+a) as f64*0.5-100.);
                edge.absorb(e.rate*m.probability, Interval::point(cash)).unwrap();
            }
            assert_eq!(edge.rate,10.);
            assert!(edge.first.contains(2.*(2.*good-10.)));
            assert!(edge.second.contains(40.));
            assert_eq!(edge.first.lower>0.,good>5.);
        }
    }
}
