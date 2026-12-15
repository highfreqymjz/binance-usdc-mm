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

use std::sync::Arc;
use super::generator::{EventLaw, JointMark, ModelState, PredictedEvent};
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
/// 2M − (bid + ask) has its weighted share. While pairs without a closing
/// BBO weigh more than the rounding of the weighted sum, the law is Unknown,
/// never a basis imputed from another receipt.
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
        let based: f64 = statistics.bases.iter().map(|(_, weight)| weight).sum();
        let rate = statistics.weight / statistics.seconds;
        if !rate.is_finite() || rate <= 0.0 || !based.is_finite()
            || !statistics.without_basis.is_finite() || statistics.without_basis < 0.0
            || statistics.bases.iter().any(|&(_, w)| !w.is_finite() || w < 0.0)
        {
            return Err("Unknown: invalid Official Mark update law".into());
        }
        if statistics.without_basis > 64.0 * f64::EPSILON * statistics.weight * (statistics.bases.len() as f64 + 2.0) {
            return Err("Unknown: an Official Mark receipt without its BBO".into());
        }
        if !(statistics.seconds.is_finite() && statistics.seconds > 0.0 && based > 0.0) {
            return Err("Unknown: Official Mark receipts cover no time".into());
        }
        Ok(Self {
            rate,
            bases: statistics.bases.iter().map(|&(basis, weight)| (basis, weight / based)).collect(),
        })
    }

    /// The Mark update event at a state with BBO `bbo`.
    fn event(&self, bbo: [i64; 2], condition: usize) -> Result<PredictedEvent> {
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mid = (i128::from(bbo[0]) + i128::from(bbo[1])).checked_mul(scale).ok_or("Official Mark basis overflow")?;
        let mut marks = Vec::with_capacity(self.bases.len());
        for &(basis, share) in &self.bases {
            let doubled = mid.checked_add(basis).ok_or("Official Mark overflow")?;
            if doubled <= 0 || doubled % 2 != 0 {
                return Err("Official Mark basis does not give a native Mark at this BBO".into());
            }
            marks.push(JointMark {
                probability: share,
                changes: vec![Change::OfficialMark { exact_atoms: doubled / 2 }],
                condition,
                phase: None,
                observed: true,
            });
        }
        normalize(&mut marks)?;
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
    answer_step: i64,
    max_service: Option<u64>,
    side_rate: [f64; 2],
    static_print: bool,
    shift_rate: f64,
    answer_rate: f64,
    reduction_rate: f64,
    rate: f64,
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
                let law = &side.cost_support;
                work.charge(law.covered.len().saturating_add(law.partial.len()))?;
                for cost in law.covered.iter().chain(&law.partial).flatten() {
                    cost.validate()?;
                    worst = worst.max(cost.lower.abs()).max(cost.upper.abs());
                }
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
        Ok(Some(Self { basis, sweep_atoms, step_atoms, rate, answer_step, answer_rate, reduction_rate, max_service, side_rate, static_print, shift_rate }))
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

    /// Until the kth dominating point no order can have filled on a
    /// quiet path. For an ordinary wait <= t and a first cancellation
    /// answer with hazard >= a, P(S_k <= t+C) <= exp(at) E[exp(-a S_k)].
    /// S_k is Erlang(k,v) on a clock independent of the command phases.
    /// Use binary powering and the lower survival to avoid exp overflow.
    fn reached_before_answer(self, a: f64, survival: f64) -> Result<f64> {
        if a <= 0. || survival <= 0. || self.events == 0 { return Ok(1.); }
        let p = Interval::point;
        let v = p(self.service).add(p(self.removal))?.add(p(self.addition))?;
        if v.upper == 0. { return Ok(0.); }
        let mut factor = p(v.upper).div_positive(p(v.upper).add(p(a))?)?.upper.min(1.);
        let mut bound = 1.;
        let mut k = self.events;
        while k > 0 {
            if k & 1 == 1 { bound = p(bound).scale(factor)?.upper.min(1.); }
            k >>= 1;
            if k > 0 { factor = p(factor).square()?.upper.min(1.); }
        }
        if bound >= survival { return Ok(1.); }
        Ok(p(bound).div_positive(p(survival))?.upper.min(1.))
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
    rate: f64,
    answer_limit: Option<i128>,
    reduction_limit: i128,
    flat: bool,
    fifo: Option<FifoGate>,
    static_print: Option<(f64, i128, bool)>,
    no_shift: Option<Interval>,
    // A guaranteed mass settled before cutoff and its known cash. Set
    // only after the growth lookup, using this cut's actual physical row.
    settled: Option<(f64, Interval)>,
    // Separate, disjoint mass closed by an actual protective execution.
    protective: Option<(f64, Interval)>,
    answer_slope: f64,
    answer_rate: f64,
    reduction_rate: f64,
}

/// First resolution before a fixed cut, while a Cancel progresses
/// through its actual phases. The other clock either kills the path
/// (possible print against flat inventory) or includes a marked success
/// (Maker exit of a carried lot). Rejects never count as cancellations.
#[derive(Clone, Copy)]
enum SettlementRace {
    Cancel { print_cap: f64 },
    Maker { total: f64, fill: f64 },
}

impl SettlementRace {
    fn lower(self, cancel: &PhaseLaw, time: Interval) -> Result<f64> {
        if time.lower <= 0.0 || cancel.immediate != [0.0; 3] || cancel.phases.is_empty() {
            return Ok(0.0);
        }
        let other = match self {
            Self::Cancel { print_cap } => print_cap,
            Self::Maker { total, fill } if fill > 0.0 && fill <= total => total,
            Self::Maker { .. } => return Ok(0.0),
        };
        let p = Interval::point;
        let mut eventual = p(0.);
        let mut maximum = 0.0_f64;
        let mut slowest = f64::INFINITY;
        let mut direct = 0.0;
        for (i, phase) in cancel.phases.iter().enumerate().rev() {
            let applied = p(phase.answer[0]).add(p(phase.answer[1]))?;
            let success = match self {
                Self::Maker { fill, .. } => p(fill),
                Self::Cancel { .. } => applied,
            };
            let exit = applied.add(p(phase.answer[2]))?.add(p(other))?;
            let total = exit.add(p(phase.advance))?;
            if total.lower <= 0.0 { return Ok(0.0); }
            // D_i = (success_i + advance_i D_{i+1}) / total_i.
            // Remaining success after t is at most max D times survival.
            eventual = success.add(eventual.scale(phase.advance)?)?.div_positive(total)?.probability()?;
            maximum = maximum.max(eventual.upper);
            slowest = slowest.min(exit.lower);
            if i == 0 && success.lower > 0.0 {
                let survival = p(time.lower).scale(-total.upper)?.exp()?;
                direct = p(1.).sub(survival)?.mul(success)?.div_positive(total)?.probability()?.lower;
            }
        }
        if cancel.phases.len() == 1 || slowest <= 0.0 { return Ok(direct); }
        let residual = p(time.lower).scale(-slowest)?.exp()?.scale(maximum)?;
        Ok(direct.max(eventual.sub(residual)?.lower))
    }
}

/// Lower probabilities shared by all one-lot rows of a frozen law.
/// before is the maximum possible remaining ordinary duration, after
/// the minimum guaranteed disposal duration. Never use at a random
/// first exit *within* disposal.
#[derive(Clone, Copy, Debug)]
struct SwitchClock {
    before: f64,
    after: f64,
    cancelled: f64,
    reduced: f64,
    quiet_cancel: f64,
    quiet_reduce: f64,
    min_answer: f64,
    survival: f64,
}

impl SwitchClock {
    fn solve(before: f64, after: f64, print: f64, shift: f64,
        cancel: &PhaseLaw, reduce: Option<&PhaseLaw>,
    ) -> Result<Self> {
        let p = Interval::point;
        let survived = |rate: f64| p(before).scale(-rate)?.exp();
        let applied = |competing, law, time| SettlementRace::Cancel { print_cap: competing }.lower(law, time);
        // While flat, no potentially serving print before cancellation
        // suffices. The cap covers every reachable Hawkes leaf.
        let cancelled = survived(print)?.scale(applied(print, cancel, p(after))?)?.lower.max(0.);
        // A second proof allows intervening prints while the queue
        // ahead is not exhausted. First ignore all service, then debit
        // the *whole* probability of reaching this order before answer.
        let mut min_answer = f64::INFINITY;
        for phase in &cancel.phases {
            min_answer = min_answer.min(Interval::sum(phase.answer.map(p))?.lower);
        }
        if !min_answer.is_finite() || min_answer <= 0. { min_answer = 0.; }
        let survival = survived(min_answer)?.lower;
        let unchanged = survived(shift)?;
        let quiet_cancel = unchanged.scale(applied(shift, cancel, p(after))?)?.lower;
        let mut reduced = 0.;
        let mut quiet_reduce = 0.;
        if let Some(reduce) = reduce {
            // A sufficient event: the first applied Cancel precedes any
            // serving print or shift, then the first Reduce is accepted
            // before a shift. Two durations <= h/2 sum to <= h. The
            // clocks start in sequence, never concurrently. This partition
            // only bounds probability; it never schedules a real order.
            let half = p(after).scale(0.5)?;
            let cap = p(print).add(p(shift))?.upper;
            let c = applied(cap, cancel, half)?;
            let r = applied(shift, reduce, half)?;
            reduced = survived(cap)?.scale(c)?.scale(r)?.lower.max(0.);
            quiet_reduce = unchanged.scale(applied(shift, cancel, half)?)?.scale(r)?.lower;
        }
        Ok(Self { before, after, cancelled, reduced, quiet_cancel, quiet_reduce, min_answer, survival })
    }

    fn probability(self, fifo: Option<FifoGate>, reduce: bool, work: &mut dyn SolverWork) -> Result<f64> {
        let (direct, quiet) = if reduce { (self.reduced, self.quiet_reduce) }
            else { (self.cancelled, self.quiet_cancel) };
        let Some(gate) = fifo.filter(|_| quiet > direct && self.min_answer > 0.) else { return Ok(direct) };
        work.charge(gate.events.checked_ilog2().unwrap_or(0) as usize + 1)?;
        let lost = gate.reached_before_answer(self.min_answer, self.survival)?;
        Ok(direct.max(Interval::point(quiet).sub(Interval::point(lost))?.lower))
    }
}

impl CashGrowth {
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
        let market = jump.mul(first)?;
        // Keep the two endpoints distinct for inventory carried into
        // this state. The raw second moment still uses absolute growth.
        let directional = |variable: Interval| -> Result<Interval> {
            Interval::new(self.lower.min(0.0), self.upper.max(0.0))?.mul(active)?
                .add(Interval::new(-variable.upper, variable.upper)?)
        };
        let mut mean = directional(commands.mul(active)?.add(market)?)?;
        let mut second = fixed.square()?.add(answer.square()?.mul(variance)?)?.mul(active)?
            .add(fixed.mul(market)?.scale(2.0)?)?
            .add(jump.square()?.mul(second_factorial.add(first)?)?)?.upper;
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
                let (q, exit) = self.protective.unwrap_or((0.0, Interval::point(0.0)));
                let other = Interval::point(1.0).sub(Interval::point(p))?.sub(Interval::point(q))?.probability()?;
                let remainder = active.min(Interval::point(other.upper));
                let tighter = quiet.mul(remainder)?.add(cash.scale(p)?)?.add(exit.scale(q)?)?
                    .add(Interval::new(-extra, extra)?)?;
                mean = Interval::new(mean.lower.max(tighter.lower), mean.upper.min(tighter.upper))?;
                let rare_square = bound.square()?.mul(rare)?
                    .add(bound.mul(shift_cash)?.scale(2.0)?)?
                    .add(jump.square()?.mul(shifts.square()?.add(shifts)?)?)?;
                second = second.min(quiet.square()?.mul(remainder)?.add(cash.square()?.scale(p)?)?.add(exit.square()?.scale(q)?)?.add(rare_square)?.upper);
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

/// Inputs to the pathwise cash bounds. FIFO is rebound at lookup:
/// queue position changes probabilities, not the cash on a given path.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GrowthKey {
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
/// The caller excludes fee or funding debits to surviving collateral.
/// The bound is per LOT, in integer settlement atoms, as in collateral_fill.
/// A partial reduction preserves an integer per-lot lower bound even after
/// flooring. A reversal resets the basis before the new opening.
fn solvent_radius(
    contract: &crate::contracts::Contract, basis_low: i128, q: i64, peak: i64, floor: i64, cap: i64,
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
        let requirement = crate::risk::maintenance(high, &contract.maintenance).ok()?;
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
    // At most one pair of clock bounds per side, local to this release.
    switch: [std::sync::Mutex<Option<SwitchClock>>; 2],
}

/// Per Funding cursor c, an upper bound of Σ_{k ≥ c, t_k ≤ cutoff}
/// max(|r_k.lower|, |r_k.upper|), summed with outward rounding from the
/// last settlement back: the release's calendar read once, not per state.
fn funding_rate_tail(release: &crate::control::publication::ReleaseInputs<'_>) -> Result<Vec<f64>> {
    let mut tail = vec![0.0; release.funding.len() + 1];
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
/// once per frozen chain, including decay as well as marked trades.
fn closed_conditions(rows: &[ConditionRow], work: &mut dyn SolverWork) -> Result<Vec<bool>> {
    use crate::control::inventory::reserve_solver_items;
    reserve_solver_items::<(Vec<usize>, usize, bool)>(work, rows.len())?;
    let mut incoming = vec![Vec::new(); rows.len()];
    let mut closed = vec![true; rows.len()];
    let mut holes = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if let ConditionRow::Built { trades, decay, .. } = row {
            let count = trades.len().saturating_add(decay.len());
            work.charge(count.saturating_add(1))?;
            reserve_solver_items::<usize>(work, count)?;
            for (j, rate) in trades.iter().map(|t| (t.successor, t.rate)).chain(decay.iter().copied()) {
                if rate == 0.0 { continue; }
                if !rate.is_finite() || rate < 0.0 || j >= rows.len() {
                    closed[i] = false;
                    break;
                }
                incoming[j].push(i);
            }
        } else {
            closed[i] = false;
        }
        if !closed[i] { holes.push(i); }
    }
    while let Some(j) = holes.pop() {
        work.charge(incoming[j].len().saturating_add(1))?;
        for &i in &incoming[j] {
            if std::mem::replace(&mut closed[i], false) { holes.push(i); }
        }
    }
    Ok(closed)
}

impl BoundaryMemo {
    fn read(&self, key: &GrowthKey) -> Option<CashGrowth> {
        self.derived.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key).copied()
    }

    fn keep(&self, key: GrowthKey, growth: CashGrowth, work: &mut dyn SolverWork) -> Result<()> {
        // Optional memoization must not make a proved boundary Unknown.
        let refused = work.refusals();
        let bytes = 3 * std::mem::size_of::<(GrowthKey, CashGrowth)>();
        if let Err(reason) = work.reserve_memory(bytes) {
            if work.refused_since(refused) { work.recovered(); return Ok(()); }
            return Err(reason);
        }
        self.derived.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, growth);
        Ok(())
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
    states: std::sync::Mutex<std::collections::BTreeMap<ModelState, (usize, CachedResult<Vec<PredictedEvent>>)>>,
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

impl PredictionMemo {
    /// Predictions retained.
    pub(crate) fn len(&self) -> usize {
        self.states.lock().map_or(0, |states| states.len())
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
}

/// Resolved trade transitions of one law, by (condition leaf, transition).
#[derive(Debug, Default)]
pub(crate) struct TradeResolutions {
    resolved: std::sync::Mutex<std::collections::HashMap<(usize, usize), CachedResult<ResolvedTransition>>>,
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
        partition: &crate::control::condition::ConditionPartition,
        cache: Option<&ConditionCache>,
        work: &mut dyn SolverWork,
    ) -> Result<OwnedProductionLaw<'a>> {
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
            let translation = match (&shift, &mark) {
                (Ok(shifts), Ok(marks)) => Translation::of(shifts, marks, response),
                _ => None,
            };
            // Only release solves attach a memo. Keep full law identity
            // for the generator, coefficients, exit proofs and publication.
            let (template_identity, rates) = if cache.is_some() {
                let channels = model.market.parameters.channels.iter()
                    .map(|c| (c.kind, &c.marks)).collect::<Vec<_>>();
                let (support, rates) = template_support(&chain.1, work)?;
                let key = crate::joint::controller::fingerprint(&(
                    tick_atoms, channels, &response.joint_classes, &mark, &shift, &phases,
                    queue, &model.execution.service, &model.execution.disposal_depth,
                    &model.execution.touch_depth, &model.execution.report_delay,
                    &model.execution.price_residual, support,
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
        current.extend(decay.iter().map(|x| x.1));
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
        let mark = |changes: Vec<Change>, observed: bool| JointMark {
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
///   (`TouchDepthLaw::after`, worsened) and whose cost is an enclosure
///   between one tick past the best and the limit — one mark per filled
///   lot count (branches merged by filled lots, the cost an interval). The filled lots leave the tracked opposite best; a best it
///   empties moves away by the completion of the levels (deeper levels are
///   not state coordinates, as for a sweep). Depth basis: the model's displayed lots
///   are whole lots rounded up from the bookTicker quantity, Core's are the
///   covered depth book in atoms, so the model may overstate a touch fill
///   by less than one lot.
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
    let reducible = if side == 1 { state.core.inventory.max(0) } else { state.core.inventory.min(0).saturating_neg() };
    let lots = requested.lots.min(reducible.unsigned_abs());
    let mark = |probability: f64, changes: Vec<Change>| JointMark {
        probability, changes, condition: state.core.market, phase: None, observed: true,
    };
    // Core never sends a reduction with an own order working on the other
    // side (exit_reduce: own_order_on_opposite_side); one found there could
    // trade against it, and the venue's self-trade handling is not
    // modelled: Unknown, not a guess.
    if lots > 0 && state.core.orders[1 - side].is_some() {
        return Err("Unknown: a reduction with an own order resting on the side it trades into".into());
    }
    // The filled lots leave the tracked opposite best; a best they empty
    // drops to zero external lots and the completion of the event's levels
    // moves it away by the shift law and sets the new level
    // (`Levels::complete`), so no lots remain at a price that holds none.
    let take_touch = |filled: u64, changes: &mut Vec<Change>| {
        if let Some(available) = state.core.touch_lots[1 - side]
            && filled > 0
        {
            changes.push(Change::LevelRemove { side: 1 - side, lots: filled.min(available) });
        }
    };
    let executed: Vec<JointMark> = if requested.price_ticks != 0 {
        if lots > 0 {
            // The level behind the opposite best: the law of the level a
            // best of that side reveals when it moves back.
            let behind_best = || -> Result<Vec<(u64, f64)>> {
                touch.ok_or("Unknown: no touch depth law for the levels up to a reduction's limit")?
                    .after(1 - side, false, 0)
            };
            crate::control::terminal::touch_limit_fill(
                side, lots, requested.price_ticks, state.core.economic_bbo_atoms, state.core.touch_lots, tick_atoms,
                &behind_best, work,
            )?.into_iter().map(|(probability, fill)| {
                let mut changes = Vec::with_capacity(2);
                changes.push(Change::Reduction { side, command: command.id, filled_lots: fill.filled_lots, cost_ticks: fill.cost_ticks });
                take_touch(fill.filled_lots, &mut changes);
                mark(probability, changes)
            }).collect()
        } else {
            vec![mark(1.0, vec![Change::Reduction { side, command: command.id, filled_lots: 0, cost_ticks: Interval::point(0.0) }])]
        }
    } else {
        let law = disposal.ok_or("Unknown: no disposal depth law for a protective reduction")?;
        if law.tick_atoms != tick_atoms {
            return Err("disposal depth law is in another tick basis".into());
        }
        // Order side 0 buys from the asks (law side 1); 1 sells into the bids
        // (law side 0). A sweep through the tracked best empties it, and the
        // best moves away one observed step with the new level drawn from
        // the touch depth law: the lots a deeper sweep took beyond the best
        // are not removed from that drawn level (declared: the levels beyond
        // the best are not state coordinates; the sweep's price is in its
        // cost).
        law.sweep(1 - side, lots)?.into_iter().map(|outcome| {
            let mut changes = vec![Change::Reduction {
                side, command: command.id, filled_lots: outcome.filled_lots, cost_ticks: outcome.cost_ticks,
            }];
            take_touch(outcome.filled_lots, &mut changes);
            mark(outcome.probability, changes)
        }).collect()
    };
    let mut marks = Vec::with_capacity(executed.len() * 2);
    for executed in executed {
        let filled = executed.changes.iter().any(|change| matches!(change, Change::Reduction { filled_lots, .. } if *filled_lots > 0));
        if !filled {
            marks.push(executed);
            continue;
        }
        let law = report.ok_or("Unknown: no fill report clock for an executed reduction")?;
        let immediate = law.immediate_share();
        if immediate > 0.0 {
            let mut now = executed.clone();
            now.probability *= immediate;
            now.changes.push(Change::Receipt { side, command: command.id });
            marks.push(now);
        }
        if immediate < 1.0 {
            let mut later = executed;
            later.probability *= 1.0 - immediate;
            later.observed = later.changes.iter().any(|change| matches!(change,
                Change::LevelRemove { .. } | Change::EconomicBbo(_)));
            marks.push(later);
        }
    }
    Ok(marks)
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
    Ok(Some(PredictedEvent { rate, marks: vec![JointMark {
        probability: 1.0,
        changes: vec![Change::Receipt { side, command: command.id }],
        condition: state.core.market,
        phase: None,
        observed: true,
    }] }))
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
) -> Option<crate::joint::response::AlignedTradeShares> {
    let core = &state.core;
    // The external lots of the level a print can take (the own order's
    // level behind the best, or the best; the lots ahead are among them),
    // and the own order behind them.
    let level = core.own_level[resting].map_or(0, |level| level.lots)
        .max(core.touch_lots[resting].unwrap_or(0))
        .max(core.orders[resting].map_or(0, |order| order.ahead));
    let ordinary_cap = core.orders[resting].map_or(0, |order| order.remaining).saturating_add(level);
    let mut marks = Vec::new();
    let mut total = 0.0;
    for (_, shares, mass) in resolved {
        for (mark, probability) in &shares.marks {
            if mark.ordinary_lots.and_then(|lots| u64::try_from(lots).ok()).is_some_and(|lots| lots >= ordinary_cap) {
                let weight = mass * probability.midpoint();
                if weight > 0.0 {
                    total += weight;
                    marks.push((*mark, weight));
                }
            }
        }
    }
    if !(total > 0.0) || !total.is_finite() {
        return None;
    }
    Some(crate::joint::response::AlignedTradeShares {
        marks: marks.into_iter().map(|(mark, weight)| (mark, Interval::point(weight / total))).collect(),
        unresolved: Interval::point(0.0),
    })
}

/// The service law of a print of the unbounded tail (quantities from
/// `from`, fitted mass `tail_mass`) carried by the saturating observed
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
    service: &crate::control::model::ConditionalServiceLaw, marks_law: &crate::joint::hawkes::MarkLaw, offset: i64, from: i64, tail_mass: f64,
    mark: &crate::joint::response::AlignedTradeMark, condition: crate::control::model::ServiceCondition,
    work: &mut dyn SolverWork,
) -> Result<Vec<(u64, f64)>> {
    let ordinary = condition.ordinary_lots;
    let unordinary = u64::try_from(mark.total_lots).ok().and_then(|total| total.checked_sub(ordinary))
        .ok_or("a print's ordinary lots exceed its quantity")?;
    let mut served = std::collections::BTreeMap::<u64, f64>::new();
    let mut assigned = 0.0;
    for lots in service.allocated_quantities(condition.side, condition.distance_ticks, condition.order_lots) {
        let Some(quantity) = lots.checked_add(unordinary).and_then(|quantity| i64::try_from(quantity).ok()) else { continue };
        if quantity < from {
            continue;
        }
        let weight = marks_law.quantity_interval_mass(offset, quantity, Some(quantity))?;
        if !(weight > 0.0) {
            continue;
        }
        let p = service.allocation_probability(crate::control::model::ServiceCondition { ordinary_lots: lots, ..condition });
        let count = usize::try_from(lots).ok().and_then(|count| count.checked_add(1)).ok_or("service support size overflow")?;
        work.charge(count)?;
        crate::control::inventory::reserve_solver_items::<(u64, f64)>(work, count.checked_mul(2).ok_or("service distribution size overflow")?)?;
        for (lots, probability) in crate::control::model::service_distribution(lots, p, work)? {
            *served.entry(lots).or_default() += weight / tail_mass * probability;
        }
        assigned += weight;
    }
    let saturated = (tail_mass - assigned) / tail_mass;
    if saturated < -64.0 * f64::EPSILON {
        return Err("tail service mass exceeds the tail".into());
    }
    if saturated > 0.0 {
        *served.entry(ordinary).or_default() += saturated;
    }
    Ok(served.into_iter().collect())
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
        let Some(resolutions) = self.resolutions else {
            return self.resolve_transition(transition, work).map(std::sync::Arc::new);
        };
        let found = resolutions.resolved.lock().map_err(|_| "trade resolutions poisoned")?.get(&(leaf, index)).cloned();
        if let Some(found) = found {
            return found.map_err(|reason| reason.to_string());
        }
        let refused = work.refusals();
        let resolved = self.resolve_transition(transition, work).map(std::sync::Arc::new);
        // A refusal for want of solver resources is the pass's, not the
        // transition's: it is not kept.
        if resolved.is_ok() || !work.refused_since(refused) {
            let kept = resolved.as_ref().cloned().map_err(|reason| std::sync::Arc::from(reason.as_str()));
            let mut entries = resolutions.resolved.lock().map_err(|_| "trade resolutions poisoned")?;
            if let std::collections::hash_map::Entry::Vacant(slot) = entries.entry((leaf, index)) {
                slot.insert(kept);
            }
            drop(entries);
        }
        resolved
    }

    fn resolve_transition(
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
        for lots in quantities {
            let shares = self.response.aligned_trade_shares(transition.channel, lots, |_| true, work)?;
            if shares.marks.is_empty() {
                continue;
            }
            // Never scale the identified prints up to silently replace a
            // real observation without a contemporaneous book.
            let roundoff = 64.0 * f64::EPSILON * (shares.marks.len() as f64 + 2.0);
            if shares.unresolved.upper > roundoff {
                return Err("Unknown: unresolved same-event trade attribution".into());
            }
            let mass = marks_law.quantity_interval_mass(transition.offset, lots, Some(lots))?;
            if mass > 0.0 {
                resolved_mass += mass;
                resolved.push((lots, shares, mass));
            }
        }
        if resolved.is_empty() || !(resolved_mass > 0.0) {
            return Err("Unknown: no identified print of this trade range carries a mark".into());
        }
        let total_mass = marks_law.quantity_interval_mass(transition.offset, lower, upper)?;
        // An unbounded range beyond its largest observed print: the
        // fitted law's own mass of the quantities above it (never the
        // observed mass renormalized), carried by the FIFO-saturated
        // successor (`saturated_tail`).
        let unobserved = match (upper, resolved.last()) {
            (None, Some(&(largest, _, _))) => {
                let from = largest.checked_add(1).ok_or("trade range overflow")?;
                let mass = marks_law.quantity_interval_mass(transition.offset, from, None)?;
                (mass > 0.0).then_some((from, mass))
            }
            _ => None,
        };
        let covered = resolved_mass + unobserved.map_or(0.0, |(_, mass)| mass);
        // Permit only accumulated floating-point rounding, not missing
        // physical mass: a quantity within the observed range without an
        // identified print stays uncovered.
        let rounding = 64.0 * f64::EPSILON * total_mass.max(covered)
            * (resolved.len() as f64 + 2.0);
        if !total_mass.is_finite() || total_mass <= 0.0
            || (total_mass - covered).abs() > rounding
        {
            return Err("Unknown: trade quantity range has uncovered joint mark mass".into());
        }
        Ok(ResolvedTransition { entries: resolved, unobserved, covered })
    }

    fn trades(&self, state: &ModelState, row: &ConditionRow, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        let ConditionRow::Built { trades, .. } = row else { unreachable!() };
        let bbo = bbo_ticks(state, self.tick_atoms, "a trade's marks")?;
        for (index, transition) in trades.iter().enumerate().filter(|(_, transition)| transition.rate > 0.0) {
            let resting = match self.aggressor.get(transition.channel) {
                Some(1) => 1,
                Some(-1) => 0,
                _ => return Err("trade channel has no aggressor side".into()),
            };
            let marks_law = &self.market.channels.get(transition.channel).ok_or("unknown trade channel")?.marks;
            let cached = self.resolve(state.core.market, index, transition, work)?;
            let tail = match cached.unobserved {
                Some((from, mass)) => {
                    let tail = saturated_tail(state, resting, &cached.entries)
                        .ok_or("Unknown: no observed print of this range saturates the FIFO successor to carry its unbounded tail")?;
                    Some((from, tail, mass))
                }
                None => None,
            };
            let resolved_mass = cached.covered;
            let tail_entry = tail.as_ref().map(|(from, _, mass)| (cached.entries.len(), *from, *mass));
            let resolved = cached.entries.iter().map(|(lots, shares, mass)| (*lots, shares, *mass))
                .chain(tail.iter().map(|(from, shares, mass)| (*from, shares, *mass)));
            // One event per transition: the quantities are marks of it,
            // each weighted by its share of the transition's mass, so marks
            // of different quantities with the same physical successor (a
            // print through the whole own order and level, the tail of the
            // range) merge in `predict` instead of being enumerated apart.
            let mut event_marks: Vec<JointMark> = Vec::new();
            for (entry, (_lots, shares, mass)) in resolved.enumerate() {
                let share = mass / resolved_mass;
                let tail = tail_entry.filter(|(index, ..)| *index == entry).map(|(_, from, mass)| (from, mass));
                let mut marks = Vec::new();
                for (mark, probability) in &shares.marks {
                    if probability.width() > 64.0 * f64::EPSILON {
                        return Err("aligned trade share is not a point".into());
                    }
                    let print_ticks = bbo[resting].checked_add(mark.price_offset_ticks).ok_or("Unknown: print price overflow")?;
                    let next = shifted_ticks(bbo, [mark.bid_change_ticks, mark.ask_change_ticks])?;
                    let ordinary = u64::try_from(mark.ordinary_lots.ok_or("Unknown: no ordinary lots of a print")?)
                        .map_err(|_| "negative ordinary lots")?;
                    let service = if ordinary == 0 {
                        vec![(0, 1.0)]
                    } else { match state.core.orders[resting].filter(|order| order.price_ticks == print_ticks) {
                        Some(order) => {
                            let condition = crate::control::model::ServiceCondition {
                                side: resting,
                                distance_ticks: if resting == 0 { bbo[resting] - print_ticks } else { print_ticks - bbo[resting] },
                                order_lots: order.remaining,
                                ordinary_lots: ordinary,
                            };
                            if let Some((from, tail_mass)) = tail {
                                tail_service(self.service, marks_law, transition.offset, from, tail_mass, mark, condition, work)?
                            } else {
                            let p = self.service.allocation_probability(condition);
                            let count = if p == 0.0 || p == 1.0 {
                                1
                            } else {
                                usize::try_from(ordinary).ok().and_then(|count| count.checked_add(1))
                                    .ok_or("service support size overflow")?
                            };
                            work.charge(count)?;
                            crate::control::inventory::reserve_solver_items::<(u64, f64)>(work,
                                count.checked_mul(2).ok_or("service distribution size overflow")?)?;
                            crate::control::model::service_distribution(ordinary, p, work)?
                            }
                        }
                        None => vec![(ordinary, 1.0)],
                    }};
                    let required = marks.len().checked_add(service.len()).ok_or("service mark count overflow")?;
                    crate::control::inventory::reserve_solver_items::<JointMark>(work, required)?;
                    marks.try_reserve(service.len()).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: trade marks"))?;
                    for (served, service_probability) in service {
                    let mut changes = Vec::new();
                    // Price-time priority: a print at the own price serves its
                    // queue from the front; a print through it took every lot
                    // there, the own order's whole remainder included.
                    if let Some(order) = state.core.orders[resting] {
                        if order.price_ticks == print_ticks {
                            changes.push(Change::Serve { side: resting, price_ticks: print_ticks, lots: served });
                        } else if beyond(resting, print_ticks, order.price_ticks) {
                            changes.push(Change::Serve {
                                side: resting, price_ticks: order.price_ticks,
                                lots: order.ahead.saturating_add(order.remaining),
                            });
                        }
                    }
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
                                Some(order) => served.min(order.ahead) + served.saturating_sub(order.ahead + order.remaining),
                                None => served,
                            }.min(level.lots);
                            if external > 0 {
                                changes.push(Change::OwnLevelRemove { side: resting, lots: external });
                            }
                        } else if holding_own_level(&state.core, resting).is_some_and(|price| beyond(resting, next[resting], price)) {
                            // The best cannot pass displayed lots no print took:
                            // this mark is impossible in this state and the
                            // print's law is conditioned on the others.
                            continue;
                        }
                    }
                    if next[0] <= 0 || next[1] <= next[0] {
                        return Err("aligned trade mark crosses the book at this BBO".into());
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
                            Some(order) => (served.min(order.ahead) + served.saturating_sub(order.ahead + order.remaining)).min(level),
                            None => served.min(level.saturating_sub(1)),
                        };
                        if external > 0 {
                            changes.push(Change::LevelRemove { side: resting, lots: external });
                        }
                    }
                    changes.push(Change::EconomicBbo(Some(bbo_atoms(next, self.tick_atoms)?)));
                    marks.push(JointMark {
                        probability: probability.midpoint() * service_probability,
                        changes,
                        condition: transition.successor,
                        phase: None,
                        observed: true,
                    });
                    }
                }
                let identified: f64 = marks.iter().map(|mark| mark.probability).sum();
                if !(identified > 0.0) {
                    return Err("Unknown: no identified print of this trade quantity carries a mark".into());
                }
                for mark in &mut marks {
                    mark.probability *= share / identified;
                }
                crate::control::inventory::reserve_solver_items::<JointMark>(work, event_marks.len().saturating_add(marks.len()))?;
                event_marks.try_reserve(marks.len()).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: trade marks"))?;
                event_marks.append(&mut marks);
            }
            normalize(&mut event_marks)?;
            out.push(PredictedEvent { rate: transition.rate, marks: event_marks });
        }
        Ok(())
    }

    fn shifts(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        let law = self.shift.as_ref().map_err(|reason| unknown(reason))?;
        let bbo = bbo_ticks(state, self.tick_atoms, "a touch shift")?;
        let at_touch = [0, 1].map(|side| state.core.orders[side].is_some_and(|order| order.price_ticks == bbo[side]));
        // A held own level behind the best stops the best there: moves past
        // it are conditioned out like moves past an own order at the touch.
        let held = [0, 1].map(|side| holding_own_level(&state.core, side));
        let mut kept = 0.0;
        let mut marks = Vec::new();
        for &([bid, ask], share) in &law.marks {
            if (at_touch[0] && bid < 0) || (at_touch[1] && ask > 0) {
                continue;
            }
            let next = shifted_ticks(bbo, [bid, ask])?;
            if (0..2).any(|side| held[side].is_some_and(|price| beyond(side, next[side], price))) {
                continue;
            }
            if next[0] <= 0 || next[1] <= next[0] {
                // The book cannot cross (or leave the positive prices): at
                // this BBO the mark is impossible and the shift's law is
                // conditioned on the others, as moves past an own order are
                // above and impossible prints are in `trades`.
                continue;
            }
            kept += share;
            marks.push(JointMark {
                probability: share,
                changes: vec![Change::EconomicBbo(Some(bbo_atoms(next, self.tick_atoms)?))],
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
        Ok(())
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
                out.push(PredictedEvent { rate, marks: vec![JointMark {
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

    fn commands(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        for side in 0..2 {
            let Some(command) = state.core.pending[side] else { continue };
            // A reduction lives in its own slot (`reduction`).
            if command.kind == CommandKind::Reduce {
                return Err("Unknown: a reduction in flight outside the reduction slot".into());
            }
            let operation = match command.kind {
                CommandKind::Post | CommandKind::Reduce => 0,
                CommandKind::Cancel => 1,
                CommandKind::Amend { .. } => 2,
            };
            let law = self.phases[operation].as_ref().map_err(|reason| unknown(reason))?;
            let phase = usize::from(state.phase[side]);
            let current = law.phases.get(phase).ok_or("command phase outside its law")?;
            let mut events = Vec::new();
            // An effect already applied (seen before its receipt): the
            // outcome is known, so every answer of the current phase is
            // the receipt — the same time-to-answer law, conditioned on
            // the outcome (§3 receipt clock).
            if state.core.awaiting_receipt[side].is_some() {
                let rate: f64 = current.answer.iter().sum();
                if rate > 0.0 {
                    let mut phases = state.phase;
                    phases[side] = 0;
                    events.push(PredictedEvent { rate, marks: vec![JointMark {
                        probability: 1.0,
                        changes: vec![Change::Receipt { side, command: command.id }],
                        condition: state.core.market,
                        phase: Some(phases),
                        observed: true,
                    }] });
                }
                if current.advance > 0.0 {
                    let mut phases = state.phase;
                    phases[side] = u8::try_from(phase + 1).map_err(|_| "command phase overflow")?;
                    events.push(PredictedEvent { rate: current.advance, marks: vec![JointMark {
                        probability: 1.0, changes: Vec::new(), condition: state.core.market, phase: Some(phases), observed: false,
                    }] });
                }
                out.extend(events);
                continue;
            }
            for (outcome, &rate) in current.answer.iter().enumerate() {
                if rate == 0.0 {
                    continue;
                }
                let effect = match (outcome, command.kind) {
                    (2, _) => Effect::Reject,
                    (_, CommandKind::Cancel) | (1, _) => Effect::Cancel,
                    (0, CommandKind::Post | CommandKind::Amend { .. }) => {
                        let mut phases = state.phase;
                        phases[side] = 0;
                        // The level the generation joins behind the best is
                        // a law where the model state does not follow it.
                        let law = installation(&state.core, side, command, self.tick_atoms, self.queue, work)?;
                        if let Some(largest) = self.level_law_atoms {
                            largest.fetch_max(law.len(), std::sync::atomic::Ordering::Relaxed);
                        }
                        let marks = law.into_iter().map(|(changes, probability)| JointMark {
                            probability, changes, condition: state.core.market, phase: Some(phases), observed: true,
                        }).collect();
                        events.push(PredictedEvent { rate, marks });
                        continue;
                    }
                    _ => unreachable!(),
                };
                let mut phases = state.phase;
                phases[side] = 0;
                events.push(PredictedEvent { rate, marks: vec![JointMark {
                    probability: 1.0,
                    changes: vec![Change::Resolve { side, command: command.id, effect }],
                    condition: state.core.market,
                    phase: Some(phases),
                    observed: true,
                }] });
            }
            if current.advance > 0.0 {
                let mut phases = state.phase;
                phases[side] = u8::try_from(phase + 1).map_err(|_| "command phase overflow")?;
                events.push(PredictedEvent { rate: current.advance, marks: vec![JointMark {
                    probability: 1.0, changes: Vec::new(), condition: state.core.market, phase: Some(phases), observed: false,
                }] });
            }
            out.extend(events);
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
            out.push(PredictedEvent { rate, marks: vec![JointMark {
                probability: 1.0, changes: vec![Change::Report { side }], condition: state.core.market, phase: None, observed: true,
            }] });
        }
        Ok(())
    }

    /// A mark that fills an own order: its report comes with the print with
    /// the law's immediate share (the report carries the cumulative executed
    /// quantity, so it reports every unreported fill of the side), and is
    /// delayed otherwise.
    fn report_split(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>) -> Result<()> {
        // A reduction's execution is split by its own report (`reduction_marks`).
        if mark.changes.iter().any(|change| matches!(change, Change::Reduction { .. })) {
            out.push(mark);
            return Ok(());
        }
        let mut next = state.core;
        for &change in &mark.changes {
            if let Change::EconomicBbo(bbo) = change {
                next.economic_bbo_atoms = bbo;
            } else if !matches!(change, Change::OfficialMark { .. }) {
                next.apply_change([0; 2], change)?;
            }
        }
        let filled: Vec<usize> = (0..2).filter(|&side| {
            next.unreported[side].map(|unreported| unreported.lots) > state.core.unreported[side].map(|unreported| unreported.lots)
        }).collect();
        if filled.is_empty() {
            out.push(mark);
            return Ok(());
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
        out.extend(variants);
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
            let mark = |changes: Vec<Change>| JointMark {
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
            let mark = |changes: Vec<Change>| JointMark {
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
    fn complete(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>, depth: u8) -> Result<()> {
        Levels { touch: self.touch, shift: self.shift, tick_atoms: self.tick_atoms }.complete(state, mark, out, depth)
    }
}

/// The public laws that complete a mark's displayed levels.
pub(crate) struct Levels<'a> {
    pub touch: Option<&'a crate::control::model::TouchDepthLaw>,
    pub shift: &'a std::result::Result<ShiftLaw, String>,
    pub tick_atoms: i64,
}

impl Levels<'_> {
    pub(crate) fn complete(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>, depth: u8) -> Result<()> {
        if state.core.touch_lots == [None; 2] && state.core.own_level == [None; 2] {
            out.push(mark);
            return Ok(());
        }
        let mut next = state.core;
        for &change in &mark.changes {
            if let Change::EconomicBbo(bbo) = change {
                next.economic_bbo_atoms = bbo;
            } else if !matches!(change, Change::OfficialMark { .. }) {
                next.apply_change([0; 2], change)?;
            }
        }
        let before = bbo_ticks(state, self.tick_atoms, "a displayed level")?;
        let after = bbo_ticks(&ModelState::normalized(next, state.phase, None), self.tick_atoms, "a displayed level")?;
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
                    return self.complete(state, handed, out, depth);
                }
                if let (Some(price), Some(lots)) = (next.own_level_price(side), next.touch_lots[side])
                    && price == before[side] && beyond(side, price, after[side])
                {
                    let mut handed = mark.clone();
                    handed.changes.push(Change::OwnLevelSet {
                        side, level: Some(super::joint_fill::OwnLevel { price_ticks: price, lots }),
                    });
                    return self.complete(state, handed, out, depth);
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
                // lot (whole lots rounded up): only an own order there holds
                // a level of no external lots.
                let minimum = next.orders[side].filter(|order| order.price_ticks == after[side]).map_or(1, |order| order.ahead);
                for (lots, probability) in law.after(side, improved, minimum)? {
                    let mut expanded = mark.clone();
                    expanded.probability *= probability;
                    expanded.changes.push(Change::LevelSet { side, lots });
                    self.complete(state, expanded, out, depth)?;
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
                    self.complete(state, expanded, out, depth + 1)?;
                }
                return Ok(());
            }
        }
        out.push(mark);
        Ok(())
    }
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
        (mark.condition, mark.phase, mark.observed, &mark.changes)
    };
    order.sort_unstable_by(|&a, &b| key(a).partial_cmp(&key(b)).expect("finite event marks").then(a.cmp(&b)));
    let mut kept = 0;
    for i in 0..n {
        let next = order[i];
        if kept > 0 {
            let first = order[kept - 1];
            let (a, b) = (&marks[first], &marks[next]);
            if a.condition == b.condition && a.phase == b.phase && a.observed == b.observed && a.changes == b.changes {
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

fn normalize(marks: &mut [JointMark]) -> Result<()> {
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
            // For carried inventory this gate is used only for a
            // single resting reducing order, never to discount inventory.
            if (q != 0 && (core.inventory.unsigned_abs() != 1
                || core.orders[usize::from(core.inventory > 0)].is_none()
                || core.orders[usize::from(core.inventory < 0)].is_some()
                || core.pending.iter().any(Option::is_some))) || !growth.static_print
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
        let passive_only = self.report.is_some_and(|law| law.reports == law.immediate && law.reports > 0)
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
        let key = GrowthKey { touch, mark: current, basis_low, passive_only, single_switch: window.single_switch, bid, ask, cap, floor, max_mark, purchases, sales, q, cursor: state.funding_cursor };
        if let Some(cached) = self.boundaries.and_then(|memo| memo.read(&key)) {
            return Ok(Some(CashGrowth { fifo, ..cached }));
        }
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
                None => { let tail = funding_rate_tail(release)?; memo.funding_tail.get_or_init(|| tail) }
            },
            None => { computed = funding_rate_tail(release)?; &computed }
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
        let radius = if rate == 0.0 && release.economics.pricing.maker_fee.exact_zero()
            && (taker.exact_zero() || single) && clearance > 0
        {
            basis_low.and_then(|low| solvent_radius(contract, low, q, peak, floor, cap))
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
        // price change on a side is removal of its last own lot. A T cancel
        // and a fill cannot consume the same lot. A protective execution
        // retires the remaining unit, so its subsequent vacate cannot
        // reprice any inventory. Retain the full bound after any shift.
        let no_shift = if window.single_switch && passive_only && touch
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
                taker.execution(ceiling, peak).ok_or("Unknown: protective fee unavailable")?
                    .hull(Interval::point(0.0))
            };
            Some(path.sub(fee)?)
        } else { None };
        let result = CashGrowth {
            lower, upper, fifo: None, no_shift, settled: None, protective: None, flat: q == 0, slope, rate: growth.rate,
            answer_slope, answer_rate: growth.answer_rate, reduction_rate: growth.reduction_rate,
            reduction_limit, answer_limit, static_print: growth.static_print.then_some((growth.shift_rate, fills, passive_only && window.single_switch)),
        };
        if let Some(memo) = self.boundaries { memo.keep(key, result, work)?; }
        Ok(Some(CashGrowth { fifo, ..result }))
    }
}

impl ProductionLaw<'_> {
    fn switch_clock(&self, side: usize, before: f64, after: f64, growth: PriceGrowth,
        cancel: &PhaseLaw, work: &mut dyn SolverWork,
    ) -> Result<SwitchClock> {
        let cache = self.boundaries.map(|memo| &memo.switch[side]);
        if let Some(lock) = cache && let Ok(entry) = lock.lock()
            && let Some(c) = *entry && c.before == before && c.after == after { return Ok(c); }
        let reduce = self.phases[0].as_ref().ok();
        work.charge(cancel.phases.len().saturating_mul(5)
            .saturating_add(reduce.map_or(0, |law| law.phases.len())))?;
        let clock = SwitchClock::solve(before, after, growth.side_rate[side], growth.shift_rate, cancel, reduce)?;
        if let Some(lock) = cache && let Ok(mut entry) = lock.lock() { *entry = Some(clock); }
        Ok(clock)
    }

    /// Called only on the solvent, one-pair, static-print certificate.
    /// A resting reducing order is kept by ReferencePolicy up to T.
    /// Neither policy sends another Maker while this order survives.
    fn switch_settlement(
        &self, state: &ModelState, window: crate::control::publication::BoundaryWindow,
        row: Option<&crate::control::value::reward_moments::RewardRow>,
        release: &crate::control::publication::ReleaseInputs<'_>,
        proof: &mut CashGrowth, work: &mut dyn SolverWork,
    ) -> Result<()> {
        let core = &state.core;
        if core.pending.iter().any(Option::is_some) || core.awaiting_receipt.iter().any(Option::is_some)
            || core.orders.iter().all(Option::is_none) || row.is_some_and(|r| r.flow != Interval::point(0.0))
            || !release.funding.is_empty()
        { return Ok(()); }
        let (before, time) = match (window.ordinary_exit, row) {
            (Some((prior, disposal)), None) => (prior.upper, disposal),
            (None, Some(_)) if window.disposal => (0.0, window.duration),
            _ => return Ok(()),
        };
        let Some(growth) = self.growth else { return Ok(()) };
        let Ok(law) = &self.phases[1] else { return Ok(()) };
        let zero = Interval::point(0.0);
        if core.inventory == 0 {
            let mut failed = zero;
            for (side, order) in core.orders.iter().enumerate() {
                if order.is_none() { continue; }
                let p = self.switch_clock(side, before, time.lower, growth, law, work)?
                    .probability(proof.fifo, false, work)?;
                failed = failed.add(Interval::point(1.).sub(Interval::point(p))?)?;
            }
            let p = Interval::point(1.).sub(failed)?.lower;
            proof.settled = (p > 0.).then_some((p, zero));
            return Ok(());
        }
        let side = usize::from(core.inventory > 0);
        let Some(order) = core.orders[side] else { return Ok(()) };
        if core.inventory.unsigned_abs() != 1 || order.remaining != 1 || core.orders[1-side].is_some() {
            return Ok(());
        }
        let Some([bid, ask]) = core.economic_bbo_atoms else { return Ok(()) };
        let contract = release.contract;
        let lot = contract.units().lot;
        let money = Interval::from_integer(10_i128.pow(contract.money_decimals.into()));
        let half = Interval::from_integer(contract.notional(ask - bid, lot)?).div_positive(money)?.scale(0.5)?;
        // At T only, the first physical event can retire the whole lot
        // passively. Compete with all physical clocks including self events.
        if let Some(row) = row {
            let amount = Interval::from_integer(contract.notional([bid, ask][side], lot)?).div_positive(money)?;
            work.charge(row.marks.len())?;
            let mut total = zero;
            let mut served = zero;
            for edge in &row.marks {
                total = total.add(Interval::point(edge.rate))?;
                served = served.add(edge.maker)?;
            }
            if served.lower > 0.0 && amount.lower > 0.0 {
                work.charge(law.phases.len())?;
                let p = SettlementRace::Maker {
                    fill: served.div_positive(amount)?.lower, total: total.upper,
                }.lower(law, time)?;
                proof.settled = (p > 0.).then_some((p, half));
            }
        }
        // On the other branch the reducing Maker is cancelled first.
        // It can vacate its own side only. With no exogenous shift the
        // opposite, unowned level retains its last lot (levels/trades).
        // Thus an accepted touch-limit IOC executes at the original touch.
        // A market sweep or an unavailable depth receives no credit.
        let touch = [bid, ask][1-side];
        // Limit the exact-touch shortcut to prices whose doubled
        // execution levels are exact in taker_reduction_with_fee.
        if ask > (1_i64 << (f64::MANTISSA_DIGITS - 1))
            || core.touch_lots[1-side].is_none_or(|n| n == 0) { return Ok(()); }
        let Ok(crate::control::terminal::DisposalAction::TouchLimit { side: exit, lots: 1, price_ticks })
            = crate::control::terminal::disposal_action(contract, core.inventory, Some([bid, ask]))
        else { return Ok(()) };
        if exit != side || price_ticks.checked_mul(self.tick_atoms) != Some(touch) { return Ok(()); }
        let Some(fee) = release.disposal_economics.pricing.taker_fee.and_then(|f| f.execution(touch, lot))
            else { return Ok(()) };
        let p = self.switch_clock(side, before, time.lower, growth, law, work)?
            .probability(proof.fifo, true, work)?;
        proof.protective = (p > 0.).then_some((p, zero.sub(half)?.sub(fee)?));
        Ok(())
    }
}

impl EventLaw for ProductionLaw<'_> {
    fn censored_post(&self, state: &ModelState, work: &mut dyn SolverWork) -> Result<bool> {
        // This is a bound on the entire open-and-close path, not an
        // imputation of a missing print, its service, or a report delay.
        // Only a flat, as yet unaccepted opening can use it. The frozen
        // joint price support must actually exist on every active channel.
        let c = &state.core;
        if c.inventory != 0 || c.orders.iter().any(Option::is_some)
            || c.reduce.is_some() || c.deferred.iter().any(Option::is_some)
            || c.unreported.iter().any(Option::is_some) || c.awaiting_receipt.iter().any(Option::is_some)
            || c.pending.iter().all(Option::is_none)
            || c.pending.iter().flatten().any(|p| p.kind != CommandKind::Post || p.replacement.is_none())
            || self.growth.is_none() || self.queue.is_none() || self.touch.is_none()
            || self.mark.is_err() || self.shift.is_err() || self.phases[0].is_err() || self.phases[1].is_err()
        { return Ok(false); }
        let Some(ConditionRow::Built { trades, .. }) = self.condition.get(c.market) else { return Ok(false) };
        let mut gap = false;
        for (channel, law) in self.market.channels.iter().enumerate() {
            if !trades.iter().any(|t| t.channel == channel && t.rate > 0.0) { continue; }
            let Some(classes) = self.response.joint_classes.get(channel) else { return Ok(false) };
            let mut observed = 0usize;
            for class in classes {
                work.charge(class.aligned_marks.len().saturating_add(1))?;
                if !class.tilt.is_empty() { return Ok(false); }
                observed = observed.saturating_add(class.aligned_marks.len());
            }
            if observed == 0 { return Ok(false); }
            // Pigeonhole proof, counting duplicate observations only makes
            // this sufficient test weaker. No iteration over unobserved lots.
            let width = law.marks.bins.iter().filter(|b| b.probability > 0.0)
                .map(|b| (b.upper - b.lower + 1) as u128).sum::<u128>();
            gap |= width > observed as u128;
        }
        Ok(gap)
    }

    fn beyond_depth_support(&self, state: &ModelState) -> bool {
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


    fn boundary_certificate(
        &self, state: &ModelState, window: crate::control::publication::BoundaryWindow,
        release: &crate::control::publication::ReleaseInputs<'_>,
        at_switch: Option<&crate::control::value::reward_moments::RewardRow>, work: &mut dyn SolverWork,
    ) -> Result<Option<crate::control::value::reward_moments::BoundaryCertificate>> {
        use crate::control::value::reward_moments::{BoundaryCertificate, RewardMoments};
        work.charge(1)?;
        let horizon = window.duration;
        horizon.validate()?;
        if horizon.lower < 0.0 { return Err("negative first exit horizon".into()); }
        if crate::control::terminal::wealth_is_final(&state.core) && state.core.unreported.iter().all(Option::is_none) {
            return Ok(Some(BoundaryCertificate { moments: RewardMoments::deterministic(Interval::point(0.0))? }));
        }
        let Some(mut growth) = self.committed_boundary(state, window, release, work)? else { return Ok(None) };
        if at_switch.is_none() && self.censored_post(state, work)? {
            // No execution model is inferred from the absence of private
            // reports. No queue tail, quiet market or early settlement
            // discount applies to this full-mass envelope.
            growth.fifo = None;
            growth.no_shift = None;
            growth.static_print = None;
        }
        if growth.no_shift.is_some() {
            self.switch_settlement(state, window, at_switch, release, &mut growth, work)?;
        }
        // Non-flat cash is never multiplied by the opening gate. The
        // effect of queue position is now in the protective submass.
        if !growth.flat { growth.fifo = None; }
        let Some(build) = self.boundaries else { return growth.certificate(horizon).map(Some) };
        let (proof, reused) = build.proofs.0.lock().map_err(|_| "exit proof cache poisoned")?
            .evaluate(growth, horizon, work)?;
        if reused {
            build.reused_proofs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Some(proof))
    }

    fn disposal_depth(&self) -> Option<&crate::control::model::DisposalDepthLaw> {
        self.disposal
    }

    fn fill_tilt(&self) -> Option<crate::control::kernel::generator::FillTilt> {
        Some(crate::control::kernel::generator::FillTilt { theta: self.fill_tilt, tick_atoms: self.tick_atoms })
    }

    fn predict(&self, state: &ModelState, contract: &crate::contracts::Contract, work: &mut dyn SolverWork) -> Result<super::generator::Prediction> {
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
        let found = memo.states.lock().map_err(|_| "prediction memo poisoned")?.get(&key).cloned();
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
        let kept = match &predicted {
            Ok(_) => Some(Ok(std::sync::Arc::clone(&predicted_events))),
            // A state's own Unknown is the law's answer; a stop for want of
            // solver resources is the pass's and is not kept.
            Err(reason) if reason.starts_with("Unknown") && !work.refused_since(refused) => Some(Err(std::sync::Arc::from(reason.as_str()))),
            Err(_) => None,
        };
        if let Some(kept) = kept {
            let mut states = memo.states.lock().map_err(|_| "prediction memo poisoned")?;
            if let std::collections::btree_map::Entry::Vacant(slot) = states.entry(key) {
                slot.insert((predicted.as_ref().copied().unwrap_or(0), kept));
            }
            drop(states);
            if let Some(atoms) = self.level_law_atoms {
                memo.level_law_atoms.fetch_max(atoms.load(std::sync::atomic::Ordering::Relaxed), std::sync::atomic::Ordering::Relaxed);
            }
        }
        predicted?;
        Ok(Prediction { hawkes: None, events: predicted_events, shift: back })
    }
}

impl ProductionLaw<'_> {
    fn predict_state(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<usize> {
        let row = self.condition.get(state.core.market).ok_or("unknown public condition leaf")?;
        let ConditionRow::Built { decay, .. } = row else {
            return Err("Unknown: no observed exposure in this public condition".into());
        };
        let first = out.len();
        self.queue_removals(state, out)?;
        self.levels(state, out)?;
        self.own_levels(state, out)?;
        // The Mark is a coordinate of every state that carries one: it
        // evolves by its own law whether or not the state's capital reads
        // it now. A state whose capital reads the Mark needs one.
        if state.core.official_mark_exact_atoms.is_none() && (state.core.inventory != 0 || !state.core.settled()) {
            return Err("Unknown: no Official Mark for a state whose capital reads it".into());
        }
        let first_trade = out.len();
        self.trades(state, row, out, work)?;
        for &(successor, rate) in decay {
            out.push(PredictedEvent { rate, marks: vec![JointMark {
                probability: 1.0, changes: Vec::new(), condition: successor, phase: None, observed: false,
            }] });
        }
        self.shifts(state, out)?;
        if state.core.official_mark_exact_atoms.is_some() {
            let law = self.mark.as_ref().map_err(|reason| unknown(reason))?;
            let bbo = state.core.economic_bbo_atoms.ok_or("Unknown: no identified BBO for an Official Mark update")?;
            out.push(law.event(bbo, state.core.market)?);
        }
        self.commands(state, out, work)?;
        self.reduction(state, out, work)?;
        self.reports(state, out)?;
        // Every mark's displayed levels and fill reports, completed in place.
        let mut marks = Vec::new();
        let mut completed = Vec::new();
        for event in &mut out[first..] {
            marks.clear();
            for mark in std::mem::take(&mut event.marks) {
                completed.clear();
                self.complete(state, mark, &mut completed, 0)?;
                for mark in completed.drain(..) {
                    self.report_split(state, mark, &mut marks)?;
                }
            }
            event.marks = std::mem::take(&mut marks);
            merge_identical(&mut event.marks, work)?;
            normalize(&mut event.marks)?;
            crate::control::forecast::tilt_fill_marks(state, &mut event.marks, self.fill_tilt, self.tick_atoms)?;
        }
        Ok(first_trade)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn template_rates_follow_trade_then_decay_and_changes_of_support_invalidate() {
        use crate::control::condition::TradeTransition;
        let support = |trade, decay, successor, offset| {
            let row = ConditionRow::Built {
                channel_rates: vec![trade],
                trades: vec![TradeTransition {
                    channel: 0, offset, quantity: (1, None), rate: trade, successor,
                }],
                decay: vec![(0, decay)],
            };
            template_support(&[row, ConditionRow::NoExposure], &mut usize::MAX.clone()).unwrap()
        };
        let (original, before) = support(2., 3., 1, 0);
        let (same, after) = support(7., 5., 1, 0);
        assert_eq!(original, same);
        assert_eq!(&*before[0], &[2., 3.]);
        assert_eq!(&*after[0], &[7., 5.]);
        assert!(after[1].is_empty());
        assert_ne!(original, support(0., 3., 1, 0).0);
        assert_ne!(original, support(2., 3., 0, 0).0);
        assert_ne!(original, support(2., 3., 1, -1).0);
    }

    #[test]
    fn cancellation_race_counts_applied_answers_only_and_keeps_the_deadline() {
        use super::super::phases::Phase;
        let p = Interval::point;
        let mut law = PhaseLaw { phases: vec![Phase { answer: [3., 1., 2.], advance: 0. }],
            breakpoints: vec![], immediate: [0.; 3] };
        let close = SettlementRace::Maker { total: 4., fill: 1. };
        let cancel = SettlementRace::Cancel { print_cap: 4. };
        for t in [0., 0.001, 0.2, 1.] {
            let finish = -(-10.0_f64 * t).exp_m1();
            for (race, truth) in [(close, 0.1 * finish), (cancel, 0.4 * finish)] {
                let actual = race.lower(&law, p(t)).unwrap();
                assert!(actual <= truth && truth - actual < 1e-12, "{actual} > {truth}");
            }
        }
        // Phase advance precedes an applied answer. Against an
        // independent competing clock, success by t is the integrated
        // Erlang(2) density discounted by exp(-4t).
        law.phases = vec![Phase { answer: [0.; 3], advance: 3. }, Phase { answer: [3., 0., 0.], advance: 0. }];
        for t in [0.001, 0.2, 1., 10.] {
            let exact = 9. / 49. * (1. - (1. + 7. * t) * (-7.0_f64 * t).exp());
            let bound = cancel.lower(&law, p(t)).unwrap();
            assert!(bound >= 0. && bound <= exact + f64::EPSILON);
            if t >= 1. { assert!(bound > 0.); }
        }
        assert_eq!(close.lower(&law, Interval::new(0., 1.).unwrap()).unwrap(), 0.);
        law.immediate[2] = 1.;
        assert_eq!(close.lower(&law, p(1.)).unwrap(), 0.);
    }

    #[test]
    fn queue_competes_with_the_answer_not_the_entire_disposal_horizon() {
        // With no ordinary wait, an exponential cancellation time and
        // batch size one, the exact tail is the geometric race.
        let mut gate = FifoGate { events: 5, service: 3., removal: 0., addition: 0., shift: 0. };
        let exact = (3.0_f64 / 5.).powi(5);
        let got = gate.reached_before_answer(2., 1.).unwrap();
        assert!(got >= exact && got - exact < 1e-12);
        // Integrate over the prior count Pois(3t) independently.
        let t = 0.1_f64;
        let mut mass = (-3.*t).exp();
        let mut truth = 1.;
        for i in 0..5 {
            truth -= mass * (1. - (3.0_f64/5.).powi(5-i));
            mass *= 3.*t / f64::from(i + 1);
        }
        let surv = Interval::point(-2.*t).exp().unwrap().lower;
        assert!(gate.reached_before_answer(2., surv).unwrap() >= truth);
        assert_eq!(gate.reached_before_answer(0., 1.).unwrap(), 1.);
        assert_eq!(gate.reached_before_answer(2., 0.).unwrap(), 1.);
        gate.events = u64::MAX;
        let far = gate.reached_before_answer(2., 1.).unwrap();
        assert!(far >= 0. && far < exact);
    }

    #[test]
    fn protective_execution_requires_two_answers_and_uses_the_worst_ordinary_wait() {
        use super::super::phases::Phase;
        let phase = |answer| PhaseLaw { phases: vec![Phase { answer, advance: 0. }],
            breakpoints: vec![], immediate: [0.; 3] };
        let cancel = phase([3., 0., 1.]);
        let reduce = phase([5., 0., 1.]);
        // Cancel competes with prints at 2 and shifts at 1, Reduce
        // only with shifts at 1. Both total clocks therefore have rate 7.
        for before in [0., 0.5, 2.] {
            for t in [0., 0.01, 0.1, 1., 10.] {
                let c = SwitchClock::solve(before, t, 2., 1., &cancel, Some(&reduce)).unwrap();
                let exact = (-3. * before).exp() * 15. / 49. * (1. - (1. + 7. * t) * (-7. * t).exp());
                let flat = (-2. * before).exp() * 0.5 * (1. - (-6. * t).exp());
                assert!(c.reduced >= 0. && c.reduced <= exact + f64::EPSILON);
                assert!(c.cancelled <= flat && flat - c.cancelled < 1e-12);
                if t > 0. { assert!(c.reduced > 0.); }
            }
        }
        let rejected = phase([0., 0., 1.]);
        for (first, second) in [(&rejected, Some(&reduce)), (&cancel, Some(&rejected)), (&cancel, None)] {
            assert_eq!(SwitchClock::solve(0., 1., 2., 1., first, second).unwrap().reduced, 0.);
        }
    }

    #[test]
    fn known_settlement_is_not_charged_an_exit_fee_or_reused_as_an_earlier_exit() {
        let mut g = CashGrowth { lower: -12., upper: 4., flat: false, fifo: None,
            no_shift: Some(Interval::new(-10., 2.).unwrap()), settled: None, protective: None, static_print: Some((0., 1, true)),
            rate: 2., slope: 2., answer_limit: Some(1), reduction_limit: 1,
            reduction_rate: 1., answer_rate: 5., answer_slope: 1. };
        let t = Interval::point(1.);
        let mut cache = CertificateCache::default();
        let mut work = usize::MAX;
        let before = cache.evaluate(g, t, &mut work).unwrap().0.moments;
        g.settled = Some((0.25, Interval::point(2.)));
        let (after, reused) = cache.evaluate(g, t, &mut work).unwrap();
        assert!(!reused);
        // 1/4 settles passively at +2. The rest can still lose 10 each.
        assert!(before.mean.contains(-10.) && after.moments.mean.contains(-7.));
        assert!(after.moments.mean.lower > -7.000001 && after.moments.mean.contains(2.));
        assert!(after.moments.second.contains(76.) && after.moments.second.upper < 76.000001);
        // Disjoint from the Maker: half the paths pay 8 for an
        // executed exit. The remaining quarter still spans [-10, 2].
        g.protective = Some((0.5, Interval::point(-8.)));
        let (both, reused) = cache.evaluate(g, t, &mut work).unwrap();
        assert!(!reused);
        assert!(both.moments.mean.contains(-6.) && both.moments.mean.contains(-3.));
        assert!(both.moments.mean.lower > -6.000001 && both.moments.mean.upper < -2.999999);
        assert!(both.moments.second.contains(58.) && both.moments.second.upper < 58.000001);
        g.settled = None;
        g.protective = None;
        assert_eq!(cache.evaluate(g, t, &mut work).unwrap().0.moments, before);
    }

    #[test]
    fn fifo_gate_encloses_poisson_tail_and_size_biased_moments() {
        let gate = FifoGate { events: 5, service: 0.3, removal: 0.0, addition: 0.0, shift: 0.0 };
        let nu = 0.3_f64;
        let bounds = gate.restricted(Interval::point(1.0), Interval::point(nu)).unwrap();
        let mut p = (-nu).exp();
        let mut actual = [0.0; 3];
        for n in 1..50 {
            let k = n as f64;
            p *= nu / k;
            if n >= 5 {
                actual[0] += p;
                actual[1] += k * p;
                actual[2] += k * (k - 1.0) * p;
            }
        }
        for (bound, exact) in bounds.iter().zip(actual) {
            assert!(bound.upper >= exact && bound.upper < 0.001);
        }
    }

    #[test]
    fn fifo_tail_encloses_exact_mass_near_mode_and_far_from_it() {
        for mu in [0.0_f64, 0.3, 1.0, 7.5, 30.0] {
            let mut p = (-mu).exp();
            let mut masses = Vec::new();
            for k in 0..180 {
                masses.push(p);
                p *= mu / (k + 1) as f64;
            }
            for k in [0, 1, 2, 5, 10, 29, 30, 31, 40, 75] {
                let bound = FifoGate::tail(Interval::point(mu), k).unwrap().upper;
                let exact = masses[k as usize..].iter().sum::<f64>();
                assert!(bound <= 1.0 && bound >= exact.min(1.0), "{mu}, {k}, {bound}, {exact}");
            }
        }
    }

    #[test]
    fn a_single_vacate_is_paid_once_even_when_cancel_and_fill_race() {
        let growth = CashGrowth { lower: -2.0, upper: 1.0, flat: false, fifo: None,
            no_shift: None, settled: None, protective: None, static_print: Some((0.0, 1, true)), rate: 5.0, slope: 2.0, answer_limit: Some(1),
            reduction_limit: 0, reduction_rate: 0.0, answer_rate: 5.0, answer_slope: 1.0 };
        let m = growth.certificate(Interval::point(1.0)).unwrap().moments;
        assert!(m.mean.contains(-3.0) && m.mean.contains(2.0) && m.mean.width() < 5.000001);
        assert!(m.second.contains(9.0) && m.second.upper < 9.000001);
    }

    #[test]
    fn quiet_touch_tightens_inventory_without_losing_rare_shift_costs() {
        let mut growth = CashGrowth { lower: -4.0, upper: 4.0, flat: false, fifo: None,
            no_shift: Some(Interval::new(-1.0, 2.0).unwrap()), settled: None, protective: None, static_print: Some((0.0, 1, true)),
            rate: 5.0, slope: 2.0, answer_limit: Some(1), reduction_limit: 1,
            reduction_rate: 1.0, answer_rate: 5.0, answer_slope: 1.0 };
        let t = Interval::point(1.0);
        let quiet = growth.certificate(t).unwrap().moments;
        assert!(quiet.mean.contains(-1.0) && quiet.mean.contains(2.0) && quiet.mean.width() < 3.000001);
        assert!(quiet.second.contains(4.0) && quiet.second.upper < 4.000001);
        growth.static_print = Some((0.125, 1, true));
        let mixed = growth.certificate(t).unwrap().moments;
        // C = 2 on J=0, C = 6+2J otherwise, J ~ Poisson(1/8).
        let p = (-0.125_f64).exp();
        assert!(mixed.mean.contains(6.0 - 4.0 * p + 0.25));
        assert!(mixed.second.contains(36.0 - 32.0 * p + 3.0 + 4.0 * (0.125 + 0.125_f64.powi(2))));
    }

    #[test]
    fn absence_of_prints_only_annuls_flat_responsibility() {
        let growth = CashGrowth { lower: -2.0, upper: 2.0, flat: true, fifo: None, no_shift: None, settled: None, protective: None, static_print: None,
            rate: 0.0, slope: 3.0, answer_limit: None, reduction_limit: 0, reduction_rate: 0.0, answer_rate: 2.0, answer_slope: 1.0 };
        let t = Interval::point(1.0);
        let mut cache = CertificateCache::default();
        let mut work = usize::MAX;
        for (input, time, reused) in [
            (growth, t, false), (growth, t, true),
            (growth, Interval::point(1.0_f64.next_up()), false),
            (CashGrowth { flat: false, ..growth }, t, false),
            (CashGrowth { upper: 2.0_f64.next_up(), ..growth }, t, false),
        ] {
            let result = cache.evaluate(input, time, &mut work).unwrap();
            assert_eq!(result, (input.certificate(time).unwrap(), reused));
        }
        let flat = growth.certificate(t).unwrap().moments;
        assert_eq!(flat.second.upper, 0.0);
        let held = CashGrowth { flat: false, ..growth }.certificate(t).unwrap().moments;
        assert!(held.mean.lower <= -4.0 && held.mean.upper >= 4.0 && held.second.upper >= 18.0);
    }

    fn mark(probability: f64, lots: u64, observed: bool) -> JointMark {
        JointMark { probability, changes: vec![Change::LevelRemove { side: 0, lots }], condition: 0, phase: None, observed }
    }

    /// The Mark update law reads the published statistics: the rate is
    /// the weight over the weighted seconds and each basis its share; pairs
    /// without a BBO beyond rounding leave it Unknown.
    #[test]
    fn only_positive_paths_to_an_empty_leaf_lose_support() {
        let row = |decay| ConditionRow::Built { channel_rates: vec![1.0], trades: Vec::new(), decay };
        let rows = [row(vec![(1, 0.0)]), ConditionRow::NoExposure,
            row(vec![(1, 1.0)]), row(vec![(2, 1.0)])];
        assert_eq!(closed_conditions(&rows, &mut usize::MAX.clone()).unwrap(), [true, false, false, false]);
    }

    #[test]
    fn the_mark_update_law_reads_its_statistics() {
        use crate::control::mark_risk::MarkUpdateStatistics;
        let statistics = MarkUpdateStatistics {
            weight: 1.5, seconds: 3.0, bases: vec![(0, 0.5), (2, 1.0)], without_basis: 0.0,
            forgetting_per_second: 0.1, through_sequence: 4,
        };
        let law = MarkUpdateLaw::of(Some(&statistics)).unwrap();
        assert!((law.rate - 0.5).abs() < 1e-12);
        assert_eq!(law.bases.len(), 2);
        assert!((law.bases[1].1 - 2.0 / 3.0).abs() < 1e-12);
        let unbased = MarkUpdateStatistics { without_basis: 0.25, weight: 1.75, ..statistics };
        assert!(MarkUpdateLaw::of(Some(&unbased)).unwrap_err().starts_with("Unknown"));
        assert!(MarkUpdateLaw::of(None).is_err());
    }

    /// The unbounded tail is carried by the observed prints whose ordinary
    /// lots saturate the resting side (own 2 + the best's 4 external lots,
    /// the 3 ahead among them = 6), weighted by their quantity's mass and
    /// share; with none, no evidence.
    #[test]
    fn the_unbounded_tail_takes_the_saturating_prints() {
        use crate::joint::response::{AlignedTradeMark, AlignedTradeShares};
        let mut state = super::super::generator::tests::base();
        state.core.orders[0] = Some(super::super::joint_fill::Order { ahead: 3, ..super::super::generator::tests::order(1, 100, 2) });
        state.core.touch_lots = [Some(4), None];
        let print = |total, ordinary, bid| AlignedTradeMark {
            total_lots: total, ordinary_lots: Some(ordinary),
            price_offset_ticks: 0, bid_change_ticks: bid, ask_change_ticks: 0, touch_quantities: None,
        };
        let shares = |marks: Vec<(AlignedTradeMark, f64)>| AlignedTradeShares {
            marks: marks.into_iter().map(|(mark, p)| (mark, Interval::point(p))).collect(),
            unresolved: Interval::point(0.0),
        };
        let resolved = vec![
            (5, shares(vec![(print(5, 5, 0), 1.0)]), 0.6),
            (12, shares(vec![(print(12, 10, -1), 0.5), (print(12, 8, 0), 0.5)]), 0.1),
            (20, shares(vec![(print(20, 9, -2), 1.0)]), 0.1),
        ];
        let tail = saturated_tail(&state, 0, &resolved).unwrap();
        let weights: Vec<(i64, f64)> = tail.marks.iter().map(|(mark, p)| (mark.bid_change_ticks, p.midpoint())).collect();
        assert_eq!(weights.len(), 3);
        for ((bid, weight), (expected_bid, expected)) in weights.into_iter().zip([(-1, 0.25), (0, 0.25), (-2, 0.5)]) {
            assert!(bid == expected_bid && (weight - expected).abs() < 1e-12);
        }
        assert!(saturated_tail(&state, 0, &resolved[..1]).is_none());
    }

    /// A tail print serves Binomial(V, p(V)) at the quantities the
    /// allocation law gives a share of their own (here V = 12 at p = ½,
    /// quantity 13 with the mark's one unordinary lot), with the fitted point
    /// mass of that quantity; the rest of the tail is the saturating mark's
    /// own service. The law keeps the whole tail mass.
    #[test]
    fn the_tail_service_follows_the_allocation_law() {
        use crate::control::model::{ConditionalServiceLaw, ServiceCondition, ServiceRow};
        use crate::joint::hawkes::MarkLaw;
        let marks = MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.25, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0 };
        let condition = ServiceCondition { side: 0, distance_ticks: 0, order_lots: 2, ordinary_lots: 10 };
        let service = ConditionalServiceLaw {
            rows: vec![ServiceRow {
                condition: ServiceCondition { ordinary_lots: 12, ..condition },
                allocation_probability: 0.5, observations: 4, censored: 0,
            }],
            ..ConditionalServiceLaw::default()
        };
        let mark = crate::joint::response::AlignedTradeMark {
            total_lots: 11, ordinary_lots: Some(10),
            price_offset_ticks: 0, bid_change_ticks: 0, ask_change_ticks: 0, touch_quantities: None,
        };
        let tail = marks.quantity_interval_mass(0, 12, None).unwrap();
        let law = tail_service(&service, &marks, 0, 12, tail, &mark, condition, &mut usize::MAX.clone()).unwrap();
        let total: f64 = law.iter().map(|(_, p)| p).sum();
        assert!((total - 1.0).abs() < 1e-12);
        let point = marks.quantity_interval_mass(0, 13, Some(13)).unwrap() / tail;
        let at = |lots: u64| law.iter().find(|(served, _)| *served == lots).map_or(0.0, |(_, p)| *p);
        // Binomial(12, ½) at 3 lots: C(12, 3)/2¹².
        assert!((at(3) - point * 220.0 / 4096.0).abs() < 1e-12);
        assert!((at(10) - (1.0 - point) - point * 66.0 / 4096.0).abs() < 1e-12);
    }

    /// Marks with the same physical successor merge with their summed
    /// probability; a different change or observation stays apart and the
    /// law keeps its mass.
    #[test]
    fn marks_with_the_same_successor_merge() {
        let mut marks = vec![mark(0.25, 1, true), mark(0.25, 2, true), mark(0.125, 1, true), mark(0.375, 1, false)];
        merge_identical(&mut marks, &mut usize::MAX.clone()).unwrap();
        assert_eq!(marks.len(), 3);
        assert_eq!(marks[0].probability, 0.375);
        normalize(&mut marks).unwrap();
    }

    use super::super::generator::tests::{Wait, base, economics};
    use super::super::joint_fill::{self as joint_fill, PendingCommand, RequestedOrder, tests::test_contract};

    /// A held long position of `inventory` lots, BBO 100/101 (tick 1 atom),
    /// `bid_lots` external at the best bid, a touch-limit sell (side 1) of
    /// `lots` at `limit` in flight.
    fn selling(inventory: i64, bid_lots: u64, lots: u64, limit: i64) -> (ModelState, PendingCommand) {
        let command = PendingCommand {
            id: 7, kind: CommandKind::Reduce, key: crate::joint::control::OrderKey { id: 7, generation: 1 },
            replacement: Some(RequestedOrder { price_ticks: limit, lots }),
        };
        let mut state = base();
        state.core.inventory = inventory;
        state.core.touch_lots = [Some(bid_lots), Some(4)];
        state.core.reduce = Some(super::super::joint_fill::InFlightReduce { side: 1, command, phase: 0, executed: None });
        (state, command)
    }

    /// A quarter of the reports come with the execution, the other three
    /// after a mean of 2/3 s (2 s over 3 delayed reports): rate 1.5/s.
    fn report() -> crate::control::model::ReportDelayLaw {
        crate::control::model::ReportDelayLaw { reports: 4, immediate: 1, delayed_seconds: 2.0 }
    }

    fn reduction_interval(mark: &JointMark) -> (u64, Interval) {
        mark.changes.iter().find_map(|change| match change {
            Change::Reduction { filled_lots, cost_ticks, .. } => Some((*filled_lots, *cost_ticks)),
            _ => None,
        }).unwrap()
    }

    /// A reduction whose cost is a point.
    fn reduction_of(mark: &JointMark) -> (u64, f64) {
        let (filled, cost) = reduction_interval(mark);
        assert_eq!(cost.lower, cost.upper, "a point cost");
        (filled, cost.lower)
    }

    /// The bid improved from the limit 99 to 100 (ask 101) with one
    /// external lot there; the reduction sells 3. The level at 99 is drawn
    /// from the touch depth law of a bid that moves back (1 or 3 lots, equal
    /// mass): 2 filled (½ + 1½ = 2 ticks) or 3 filled (½ + 2·1½ = 3½
    /// ticks), each split by the report law; without that law, Unknown.
    #[test]
    fn an_improved_bid_reduction_reads_the_level_behind_it_from_the_touch_law() {
        let (state, _) = selling(3, 1, 3, 99);
        let law = crate::control::model::TouchDepthLaw {
            lot_atoms: 1,
            after_shift: [[vec![(1, 1.0)], vec![(1, 0.5), (3, 0.5)]], [vec![(1, 1.0)], vec![(1, 1.0)]]],
            observations: [[1, 2], [1, 1]],
        };
        let marks = reduction_marks(&state, None, Some(&law), 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        let mass = |filled: u64, cost: f64| marks.iter()
            .filter(|mark| reduction_of(mark) == (filled, cost)).map(|mark| mark.probability).sum::<f64>();
        assert!((mass(2, 2.0) - 0.5).abs() < 1e-12 && (mass(3, 3.5) - 0.5).abs() < 1e-12, "{marks:?}");
        assert!((marks.iter().map(|mark| mark.probability).sum::<f64>() - 1.0).abs() < 1e-12);
        let error = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
    }

    /// At the limit with enough opposite lots, the whole capped size fills
    /// at the best bid (half a spread from X per lot) and the bid level
    /// keeps the rest; the report splits ¼ now (Receipt) and ¾ later.
    #[test]
    fn a_touch_limit_reduction_at_the_limit_fills_from_the_touch() {
        let (state, _) = selling(3, 5, 3, 100);
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert_eq!(marks.len(), 2);
        assert!((marks.iter().map(|mark| mark.probability).sum::<f64>() - 1.0).abs() < 1e-15);
        for mark in &marks {
            assert_eq!(reduction_of(mark), (3, 1.5));
            assert!(mark.changes.contains(&Change::LevelRemove { side: 0, lots: 3 }));
        }
        let now = marks.iter().find(|mark| mark.changes.iter().any(|change| matches!(change, Change::Receipt { .. }))).unwrap();
        assert_eq!(now.probability, 0.25);
    }

    /// Too few lots at the touch: the IOC fills what is displayed (2 of 3)
    /// and expires the rest. The emptied bid drops to zero external lots
    /// and the completion of the levels moves it away (here one tick down,
    /// the only observed move away) and sets the new level (3 lots): no lots
    /// remain at a price that holds none, and the completed law keeps its
    /// mass. The displayed lots are whole lots rounded up, so the fill may
    /// overstate Core's by less than one lot.
    #[test]
    fn a_short_touch_fills_partly_and_the_emptied_best_moves_away() {
        let (state, _) = selling(3, 2, 3, 100);
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        for mark in &marks {
            assert_eq!(reduction_of(mark).0, 2);
            assert!(mark.changes.contains(&Change::LevelRemove { side: 0, lots: 2 }));
            assert!(mark.observed);
        }
        let touch = crate::control::model::TouchDepthLaw {
            lot_atoms: 1, after_shift: [[Vec::new(), vec![(3, 1.0)]], [Vec::new(), Vec::new()]], observations: [[0, 1], [0, 0]],
        };
        let shift = Ok(ShiftLaw { rate: 1.0, marks: vec![([-1, 0], 1.0)] });
        let levels = Levels { touch: Some(&touch), shift: &shift, tick_atoms: 1 };
        let mut completed = Vec::new();
        for mark in marks {
            levels.complete(&state, mark, &mut completed, 0).unwrap();
        }
        assert_eq!(completed.len(), 2);
        assert!((completed.iter().map(|mark| mark.probability).sum::<f64>() - 1.0).abs() < 1e-15);
        for mark in &completed {
            assert!(mark.changes.contains(&Change::EconomicBbo(Some([99, 101]))));
            assert!(mark.changes.contains(&Change::LevelSet { side: 0, lots: 3 }));
        }
        let (fill, _) = reduction_of(&completed[0]);
        assert!(fill <= state.core.touch_lots[0].unwrap() && state.core.touch_lots[0].unwrap() - fill < 1);
    }

    /// A market reduction sweeps the disposal depth law; with the bids not
    /// tracked its unreported executions change no public level, so the
    /// Trader does not observe them (no reaction) until the report; the
    /// reported ones are observed.
    #[test]
    fn an_unreported_market_execution_is_not_observed() {
        let law = crate::control::model::DisposalDepthLaw {
            tick_atoms: 1, lot_atoms: 1, forgetting_per_second: 0.0,
            sides: [Some(crate::control::model::DisposalDepthSide {
                probability: vec![0.2, 0.3, 0.5],
                cost_support: crate::control::model::SweepCostSupport {
                    covered: vec![None, Some(Interval::point(1.0)), Some(Interval::point(3.0))],
                    partial: vec![None, Some(Interval::point(1.0)), None],
                    maximum_request_lots: 2,
                },
            }), None],
        };
        let (mut state, _) = selling(2, 9, 2, 0);
        state.core.touch_lots[0] = None;
        let marks = reduction_marks(&state, Some(&law), None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert!((marks.iter().map(|mark| mark.probability).sum::<f64>() - 1.0).abs() < 1e-15);
        for mark in &marks {
            let reported = mark.changes.iter().any(|change| matches!(change, Change::Receipt { .. }));
            let filled = reduction_of(mark).0 > 0;
            assert_eq!(mark.observed, reported || !filled, "{mark:?}");
        }
    }

    /// A bid already below the sell limit: nothing fills, the IOC expires at
    /// its answer (one mark, no report to wait for).
    #[test]
    fn a_touch_past_the_limit_fills_nothing() {
        let (state, _) = selling(3, 5, 3, 101);
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].probability, 1.0);
        assert_eq!(reduction_of(&marks[0]), (0, 0.0));
        let mut after = state.core;
        for &change in &marks[0].changes {
            after.apply_change([0; 2], change).unwrap();
        }
        assert!(after.reduce.is_none());
    }

    /// Reduce-only: a request of 5 against a long of 2 is capped at 2
    /// before the touch rule (which takes no inventory) sees it.
    #[test]
    fn the_reduction_is_capped_at_the_actual_position() {
        let (state, _) = selling(2, 9, 5, 100);
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert!(marks.iter().all(|mark| reduction_of(mark).0 == 2));
    }

    /// The taker fee is charged once: the row reward of the mark equals one
    /// taker reduction priced at X, and the execution stays in flight —
    /// position moved, the Trader still seeing the Reduce and the position
    /// before it — until the report settles it at the delayed clock.
    #[test]
    fn an_executed_reduction_pays_one_taker_fee_and_waits_for_its_report() {
        let contract = test_contract();
        // The disposal's economics: the official taker schedule of the
        // terminal segment (ordinary segments price no reduction).
        let mut economics = economics(&contract);
        economics.pricing.taker_fee = Some(crate::control::reward::MakerFee::taker(economics.pricing.contract, economics.segment_ns).unwrap());
        let (state, command) = selling(3, 5, 3, 100);
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        let later = marks.iter().find(|mark| !mark.changes.iter().any(|change| matches!(change, Change::Receipt { .. }))).unwrap();
        let (successor, reward) = super::super::generator::mark_successor(&state, later, &Wait, &economics).unwrap();
        let x = crate::control::reward::EconomicPrice::from_bbo_atoms(100, 101).ok();
        let (profit, _) = economics.pricing.taker_reduction(x, 1, 3, Interval::point(1.5)).unwrap();
        assert!((reward.profit.midpoint() - profit.midpoint()).abs() <= 1e-12 * profit.midpoint().abs().max(1.0));
        assert_eq!(successor.core.inventory, 0);
        assert_eq!(successor.core.reduce.map(|reduce| (reduce.command.id, reduce.executed)), Some((command.id, Some(3))));
        assert!(!successor.core.settled());
        let event = reduction_settlement(&successor, Some(&report())).unwrap().unwrap();
        assert_eq!(event.rate, 1.5);
        let mut settled = successor.core;
        for &change in &event.marks[0].changes {
            settled.apply_change([0; 2], change).unwrap();
        }
        assert!(settled.reduce.is_none() && settled.unreported[1].is_none());
    }

    /// Core sends the reduction while a same-side Cancel is in flight
    /// (exit_reduce: the available size is the position less the same-side
    /// quantity that can still execute): long 15 with an ask of 5 whose
    /// Cancel is in flight, Core reduces 15 − 5 = 10 at once. The model
    /// takes the Reduce into its own slot beside the Cancel; the old ask
    /// can still fill before the cancel's effect; the Reduce then executes
    /// up to the position it finds; both commands settle apart.
    #[test]
    fn a_reduction_runs_beside_a_same_side_cancel_in_flight() {
        let ask = joint_fill::Order { key: crate::joint::control::OrderKey { id: 4, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 5 };
        let cancel = PendingCommand { id: 5, kind: CommandKind::Cancel, key: ask.key, replacement: None };
        let reduce = PendingCommand {
            id: 6, kind: CommandKind::Reduce, key: crate::joint::control::OrderKey { id: 6, generation: 0 },
            replacement: Some(RequestedOrder { price_ticks: 100, lots: 15 - 5 }),
        };
        let mut state = base();
        state.core.inventory = 15;
        state.core.touch_lots = [Some(20), Some(4)];
        state.core.orders[1] = Some(ask);
        state.core.pending[1] = Some(cancel);
        // The Reduce is sent with the Cancel still in flight.
        state.core.apply_change([0; 2], Change::Send { side: 1, command: reduce }).unwrap();
        assert_eq!(state.core.pending[1], Some(cancel));
        assert_eq!(state.core.reduce.map(|slot| slot.command), Some(reduce));
        // A second reduction cannot be in flight at once (Core: reduce_in_flight).
        assert!(state.core.clone().apply_change([0; 2], Change::Send { side: 1, command: PendingCommand { id: 7, ..reduce } }).is_err());
        // The old ask fills 5 before the cancel takes effect: the position is 10.
        let fill = state.core.apply_change([0; 2], Change::Serve { side: 1, price_ticks: 101, lots: 5 }).unwrap().unwrap();
        assert_eq!((fill.lots, state.core.inventory), (5, 10));
        // The Reduce of 10 executes up to the 10 left, at the bid.
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert!(marks.iter().all(|mark| reduction_of(mark) == (10, 5.0)));
        let later = marks.iter().find(|mark| !mark.changes.iter().any(|change| matches!(change, Change::Receipt { .. }))).unwrap();
        let mut after = state.core;
        for &change in &later.changes {
            after.apply_change([0; 2], change).unwrap();
        }
        assert_eq!(after.inventory, 0);
        assert_eq!(after.pending[1], Some(cancel));
        // The cancel and the reduction settle apart.
        after.apply_change([0; 2], Change::Receipt { side: 1, command: reduce.id }).unwrap();
        assert!(after.reduce.is_none() && after.pending[1] == Some(cancel));
    }

    /// Had the old ask not filled, the same Reduce of 10 against the long
    /// 15 leaves 5 for the ask, whose fill (before its cancel's effect)
    /// still reduces the position: the outcome Core reaches either way.
    #[test]
    fn the_reduction_size_leaves_the_same_side_order_its_quantity() {
        let reduce = PendingCommand {
            id: 6, kind: CommandKind::Reduce, key: crate::joint::control::OrderKey { id: 6, generation: 0 },
            replacement: Some(RequestedOrder { price_ticks: 100, lots: 10 }),
        };
        let mut state = base();
        state.core.inventory = 15;
        state.core.touch_lots = [Some(20), Some(4)];
        state.core.reduce = Some(super::super::joint_fill::InFlightReduce { side: 1, command: reduce, phase: 0, executed: None });
        let marks = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        assert!(marks.iter().all(|mark| reduction_of(mark).0 == 10));
        // A rejection frees the slot, a phase only ages it.
        let mut aged = state.core;
        aged.apply_change([0; 2], Change::ReducePhase { phase: 1 }).unwrap();
        assert_eq!(aged.reduce.map(|slot| slot.phase), Some(1));
        aged.apply_change([0; 2], Change::Resolve { side: 1, command: 6, effect: Effect::Reject }).unwrap();
        assert!(aged.reduce.is_none() && aged.inventory == 15);
    }

    fn depth_law() -> crate::control::model::DisposalDepthLaw {
        crate::control::model::DisposalDepthLaw {
            tick_atoms: 1, lot_atoms: 1, forgetting_per_second: 0.0,
            sides: [Some(crate::control::model::DisposalDepthSide {
                probability: vec![0.2, 0.3, 0.5],
                cost_support: crate::control::model::SweepCostSupport {
                    covered: vec![None, Some(Interval::point(1.0)), Some(Interval::point(3.0))],
                    partial: vec![None, Some(Interval::point(1.0)), None],
                    maximum_request_lots: 2,
                },
            }), None],
        }
    }

    /// A market sweep through a tracked best of 1 lot: filling 1 or 2 lots
    /// empties it (the excess came from deeper levels), the completion moves
    /// the bid away one observed step and sets the new level; filling 0
    /// leaves the book. Mass is kept.
    #[test]
    fn a_market_sweep_through_the_best_moves_it_away() {
        let law = depth_law();
        let (state, _) = selling(2, 1, 2, 0);
        let marks = reduction_marks(&state, Some(&law), None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap();
        let touch = crate::control::model::TouchDepthLaw {
            lot_atoms: 1, after_shift: [[Vec::new(), vec![(3, 1.0)]], [Vec::new(), Vec::new()]], observations: [[0, 1], [0, 0]],
        };
        let shift = Ok(ShiftLaw { rate: 1.0, marks: vec![([-1, 0], 1.0)] });
        let levels = Levels { touch: Some(&touch), shift: &shift, tick_atoms: 1 };
        let mut completed = Vec::new();
        for mark in marks {
            levels.complete(&state, mark, &mut completed, 0).unwrap();
        }
        assert!((completed.iter().map(|mark| mark.probability).sum::<f64>() - 1.0).abs() < 1e-15);
        for mark in &completed {
            let filled = reduction_of(mark).0;
            let moved = mark.changes.contains(&Change::EconomicBbo(Some([99, 101])));
            assert_eq!(moved, filled > 0, "{mark:?}");
            if filled > 0 {
                assert!(mark.changes.contains(&Change::LevelRemove { side: 0, lots: 1 }));
                assert!(mark.changes.contains(&Change::LevelSet { side: 0, lots: 3 }));
            }
        }
    }

    /// An own bid working while a long position's reduction sells into the
    /// bids could trade against it; Core never sends that reduction and the
    /// venue's self-trade handling is not modelled: Unknown.
    #[test]
    fn a_reduction_into_an_own_resting_order_is_unknown() {
        let (mut state, _) = selling(2, 5, 2, 100);
        state.core.orders[0] = Some(joint_fill::Order {
            key: crate::joint::control::OrderKey { id: 9, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1,
        });
        let error = reduction_marks(&state, None, None, 1, Some(&report()), &mut usize::MAX.clone()).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
        let error = reduction_marks(&state, Some(&depth_law()), None, 1, Some(&report()), &mut usize::MAX.clone()).err();
        assert!(error.is_none_or(|error| error.starts_with("Unknown")));
    }

    /// A queue law whose depth evidence is `depth` (entry d − 1: d ticks
    /// behind the best, both sides alike).
    pub(crate) fn queue_with_depth(depth: Vec<crate::control::model::DepthLevelEvidence>) -> crate::control::model::QueueRemovalLaw {
        use crate::control::model::{CalibrationInformation, QueueRemovalEvidence, QueueRemovalLaw};
        QueueRemovalLaw {
            per_lot_second: [0.01; 2],
            ahead_odds: 1.0,
            evidence: QueueRemovalEvidence {
                entry_cohorts: std::sync::Arc::from(Vec::new()),
                removed_lots: [10.0; 2], lot_seconds: [1000.0; 2], added_lots: [10.0; 2], level_seconds: [1000.0; 2],
                depth,
                reached_generations: 0, unreached_generations: 0, informative_generations: 0,
                odds_score: 0.0, odds_information: 0.0,
                information: CalibrationInformation {
                    prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0, forgetting_per_second: 0.0, labels: 0,
                },
            },
        }
    }

    /// 1 tick behind the best: lots join at 4/s and each leaves at 2/s, the
    /// invariant law Poisson(2); 2 ticks behind: never followed.
    pub(crate) fn poisson_two_at_one_tick() -> crate::control::model::QueueRemovalLaw {
        use crate::control::model::DepthLevelEvidence;
        queue_with_depth(vec![
            DepthLevelEvidence { removed_lots: [200.0; 2], lot_seconds: [100.0; 2], added_lots: [400.0; 2], level_seconds: [100.0; 2] },
            DepthLevelEvidence::default(),
        ])
    }

    #[test]
    fn crossing_gtx_resolves_without_installing_a_resting_generation() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let mut command = PendingCommand {
            id: 7,
            kind: CommandKind::Post,
            key: crate::joint::control::OrderKey { id: 9, generation: 2 },
            replacement: Some(RequestedOrder { price_ticks: 104, lots: 3 }),
        };
        let work = &mut usize::MAX.clone();
        let post = installation(&state.core, 0, command, 1, None, work).unwrap();
        assert_eq!(post, vec![(vec![Change::Resolve { side: 0, command: 7, effect: Effect::Reject }], 1.0)]);
        state.core.orders[0] = Some(joint_fill::Order {
            key: crate::joint::control::OrderKey { id: 9, generation: 1 },
            price_ticks: 100, ahead: 1, remaining: 3,
        });
        command.kind = CommandKind::Amend { previous_generation: 1 };
        let amend = installation(&state.core, 0, command, 1, None, work).unwrap();
        assert_eq!(amend, vec![(vec![Change::Resolve { side: 0, command: 7, effect: Effect::Cancel }], 1.0)]);
    }

    /// the publication reference reactions at depth: an order a model reaction sent
    /// behind the best, to a level the model state does not follow, joins
    /// that distance's invariant level law at its effect — every atom
    /// installs the generation behind the level's lots and follows the
    /// level — so the reaction's successor rows are built and valued. A
    /// distance without depth exposure, or the live stage (no depth law:
    /// the cut's covered book is read instead), stays Unknown: no depth is
    /// made up.
    #[test]
    fn an_unfollowed_deep_installation_joins_the_invariant_level_law() {
        let queue = poisson_two_at_one_tick();
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let post = |price_ticks| PendingCommand {
            id: 7, kind: CommandKind::Post, key: crate::joint::control::OrderKey { id: 9, generation: 0 },
            replacement: Some(RequestedOrder { price_ticks, lots: 3 }),
        };
        let work = &mut usize::MAX.clone();
        let law = installation(&state.core, 0, post(99), 1, Some(&queue), work).unwrap();
        let total: f64 = law.iter().map(|(_, probability)| probability).sum();
        assert!((total - 1.0).abs() < 1e-15);
        let mean: f64 = law.iter().map(|(changes, probability)| match changes[..] {
            [Change::Resolve { effect: Effect::Replace(order), .. }, Change::OwnLevelSet { level: Some(level), .. }] => {
                assert_eq!((order.ahead, level.price_ticks), (level.lots, 99));
                order.ahead as f64 * probability
            }
            _ => panic!("not an installation behind a followed level: {changes:?}"),
        }).sum();
        assert!((mean - 2.0).abs() < 1e-12, "{mean}");
        // Poisson(2): P(0) = e^−2.
        assert!(law.iter().any(|(changes, probability)| {
            matches!(changes[0], Change::Resolve { effect: Effect::Replace(order), .. } if order.ahead == 0)
                && (probability - (-2.0_f64).exp()).abs() < 1e-15
        }));
        // The atoms apply in order: the generation rests behind the lots,
        // which the state now follows at its price.
        for (changes, _) in &law {
            let mut core = state.core;
            core.apply_change([0; 2], Change::Send { side: 0, command: post(99) }).unwrap();
            for &change in changes {
                core.apply_change([0; 2], change).unwrap();
            }
            let order = core.orders[0].unwrap();
            assert_eq!(core.own_level[0].map(|level| (level.price_ticks, level.lots)), Some((99, order.ahead)));
        }
        // Two ticks behind: no depth exposure there.
        let error = installation(&state.core, 0, post(98), 1, Some(&queue), work).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
        // The live stage passes no depth law.
        let error = installation(&state.core, 0, post(99), 1, None, work).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
        // A followed level is read as it is: one certain atom.
        state.core.own_level[0] = Some(joint_fill::OwnLevel { price_ticks: 99, lots: 6 });
        let law = installation(&state.core, 0, post(99), 1, Some(&queue), work).unwrap();
        assert_eq!(law.len(), 1);
        assert!(matches!(law[0].0[..], [Change::Resolve { effect: Effect::Replace(order), .. }] if order.ahead == 6));
        // Lots that join and never leave have no invariant law.
        let stuck = queue_with_depth(vec![crate::control::model::DepthLevelEvidence {
            removed_lots: [0.0; 2], lot_seconds: [100.0; 2], added_lots: [400.0; 2], level_seconds: [100.0; 2],
        }]);
        state.core.own_level[0] = None;
        let error = installation(&state.core, 0, post(99), 1, Some(&stuck), work).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
    }
}

#[test]
fn clearance_requires_a_strict_solvency_proof_over_the_whole_price_band() {
    let mut c = super::joint_fill::tests::test_contract();
    let radius = solvent_radius(&c, 0, 0, 1, 100, 101).unwrap();
    // With leverage one and zero maintenance, one new short must
    // satisfy 2*low > high even after rounding both Mark endpoints.
    assert!(2 * (99 - radius) > 102 + radius);
    assert!(2 * (98 - radius) <= 103 + radius);
    assert_eq!(solvent_radius(&c, -9900, 1, 1, 100, 101), None);
    assert_eq!(solvent_radius(&c, 10200, -1, 1, 100, 101), None);
    c.account_policy.leverage = 2;
    assert!(solvent_radius(&c, 0, 0, 1, 100, 101).unwrap() < radius);
    c.maintenance[0].cap = 20400;
    assert_eq!(solvent_radius(&c, 0, 0, 2, 100, 101), None);
}
