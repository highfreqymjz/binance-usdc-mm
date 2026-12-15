//! Finite-phase Markov form of a command's answer law (final design §3
//! "命令"; #407 the generator / #409 the learner): the non-exponential resolution clock R of
//! one operation, published as retained points with the mean of the mass
//! each adds, becomes an age-phase chain the joint generator can carry in
//! `ModelState::phase`.
//!
//! Phase k covers the age interval (t_{k−1}, t_k] of the chosen breakpoints
//! (a subset of the law's retained times; coarser breakpoints merge the
//! masses and their means exactly). From entry into phase k the command is
//! answered within it with q_k = ΔR_k / S(t_{k−1}) and otherwise ages on;
//! its mean stay is the restricted mean
//!   m_k = [ΔR_k (c̄_k − t_{k−1}) + S(t_k) Δt_k] / S(t_{k−1}),
//! c̄_k the published mean time of the mass added in the phase. The phase's
//! competing exponentials (answer rate q_k/m_k split by the outcome
//! shares, ageing rate (1 − q_k)/m_k) reproduce q_k and m_k exactly; the
//! shape of the stay within a phase is the declared approximation. An atom
//! at age 0 is answered on sending (`immediate`). The mass past the last
//! retained point stays in a final phase whose mean stay is the published
//! upper bound `answered_tail_seconds` less the last point: a bound used as
//! the mean, reported as such. Each answer's outcome follows the shares the
//! law publishes (F_c = p_c R); without known shares the law is Unknown.

use crate::Result;
use crate::control::model::{CommandOperation, ConfirmationLatencyLaw};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Phase {
    /// Answer rates by outcome: applied, terminated (Amend only), rejected.
    pub answer: [f64; 3],
    /// Rate of ageing into the next phase (0 in the final phase).
    pub advance: f64,
}

/// The hidden phase posterior of an unanswered command.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Posterior {
    pub phases: Vec<f64>,
    /// P(unanswered by the age), the age-0 atom included.
    pub survival: f64,
    /// L1 bound of the normalized posterior's truncation and
    /// rounding.
    pub error: f64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PhaseLaw {
    /// Answer probability by outcome on sending (an atom at age 0).
    pub immediate: [f64; 3],
    pub phases: Vec<Phase>,
    /// The age breakpoints t_1 < … < t_K the phases end at (the final
    /// phase has none).
    pub breakpoints: Vec<f64>,
}

fn index(operation: CommandOperation) -> usize {
    match operation {
        CommandOperation::Post => 0,
        CommandOperation::Cancel => 1,
        CommandOperation::Amend => 2,
    }
}

impl PhaseLaw {
    /// The phase law of `operation` at the retained times `breakpoints`
    /// (None: every retained point).
    pub(crate) fn of(law: &ConfirmationLatencyLaw, operation: CommandOperation, breakpoints: Option<&[f64]>) -> Result<Self> {
        law.validate()?;
        let operation_index = index(operation);
        let basis = law.basis(operation);
        if !basis.outcome_share_known {
            return Err("Unknown: the command's outcome shares are not known".into());
        }
        let rejected = basis.rejection_share.ok_or("Unknown: no rejection share for the command")?;
        let terminated = if operation == CommandOperation::Amend {
            basis.termination_share.ok_or("Unknown: no termination share for the amendment")?
        } else {
            0.0
        };
        let shares = [1.0 - rejected - terminated, terminated, rejected];
        if shares.iter().any(|share| !(0.0..=1.0).contains(share)) {
            return Err("command outcome shares outside the unit interval".into());
        }
        let points = &law.answered[operation_index];
        if points.is_empty() {
            return Err("Unknown: the command has no resolution clock".into());
        }
        let tail = law.answered_tail_seconds[operation_index];
        let all_times: Vec<f64>;
        let chosen = match breakpoints {
            Some(times) => {
                let mut retained = points.iter();
                if times.windows(2).any(|pair| pair[0] >= pair[1])
                    || times.iter().any(|time| !retained.any(|point| point.seconds == *time))
                    || times.last() != points.last().map(|point| &point.seconds)
                {
                    return Err("phase breakpoints must be increasing retained times ending at the last".into());
                }
                times
            }
            None => {
                all_times = points.iter().map(|point| point.seconds).collect();
                &all_times[..]
            }
        };
        let mut immediate = [0.0; 3];
        if points[0].seconds == 0.0 && points[0].point > 0.0 && chosen.first() != Some(&0.0) {
            return Err("Unknown: a delayed command interval cannot absorb an immediate answer".into());
        }
        let mut phases = Vec::with_capacity(chosen.len() + 1);
        let mut kept_breakpoints = Vec::with_capacity(chosen.len());
        let mut start: f64 = 0.0;
        let mut resolved = 0.0;
        let mut cursor = 0;
        for &end in chosen {
            // Merge every retained point in (start, end] (or the atom at 0).
            let mut offset_mass = 0.0;
            while cursor < points.len() && points[cursor].seconds <= end {
                let point = &points[cursor];
                let previous = if cursor == 0 { 0.0 } else { points[cursor - 1].point };
                let added = point.point - previous;
                // Centre before summing. Dividing an absolute first moment
                // and subtracting start can manufacture a one-ulp residence.
                offset_mass = added.mul_add(point.mean_seconds - start, offset_mass);
                cursor += 1;
            }
            // Use the CDF directly, avoiding a spurious surviving tail
            // when summing successive differences across merged groups.
            let through = points[cursor - 1].point;
            let mass = through - resolved;
            let survival = 1.0 - resolved;
            if end == 0.0 {
                for (target, share) in immediate.iter_mut().zip(shares) {
                    *target = mass * share;
                }
                resolved = through;
                continue;
            }
            if survival <= 0.0 {
                break;
            }
            let after = 1.0 - through;
            let width = end - start;
            // A conditional mean indistinguishable from the left endpoint
            // cannot identify the rate of a positive final phase. Do not
            // convert roundoff to an enormous uniformization intensity.
            if after == 0.0 && offset_mass <= mass * (start.next_up() - start) {
                return Err("Unknown: command phase residence unresolved at clock precision".into());
            }
            if offset_mass < 0.0 {
                return Err("Unknown: command answer mean precedes the start of its phase".into());
            }
            let stay = after.mul_add(width, offset_mass) / survival;
            if !(stay.is_finite() && stay > 0.0) {
                return Err("command phase has no positive mean stay".into());
            }
            let answered = mass / survival;
            phases.push(Phase {
                answer: shares.map(|share| answered * share / stay),
                advance: (after / survival) / stay,
            });
            kept_breakpoints.push(end);
            resolved = through;
            start = end;
        }
        let remaining = 1.0 - resolved;
        if remaining > 0.0 {
            let bound = tail.ok_or("Unknown: no bound on the command's settlement tail")?;
            let stay = bound - start;
            if !(stay.is_finite() && stay > 0.0) {
                return Err("Unknown: the command's settlement tail bound is not after its last point".into());
            }
            phases.push(Phase { answer: shares.map(|share| share / stay), advance: 0.0 });
        } else if let Some(last) = phases.last_mut() {
            last.advance = 0.0;
        }
        if phases.iter().any(|phase| !phase.advance.is_finite()
            || !phase.answer.iter().fold(phase.advance, |sum, rate| sum + rate).is_finite())
        {
            return Err("Unknown: command phase rate exceeds clock precision".into());
        }
        Ok(Self { immediate, phases, breakpoints: kept_breakpoints })
    }

    /// §3 filtering of a command still unanswered at `age` seconds after
    /// its send: p ← p exp(aD₀)/(p exp(aD₀)1) from entry into the first
    /// phase (the age-0 atom is excluded by the conditioning). `survival`
    /// includes the atom.
    pub(crate) fn unanswered_posterior(&self, age: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Posterior> {
        if self.phases.is_empty() || !age.is_finite() || age < 0.0 {
            return Err("Unknown: invalid command age or empty delayed law".into());
        }
        crate::control::inventory::with_workspace(work,
            |posterior: &Posterior| crate::control::inventory::vec_heap(&posterior.phases), |work| {
                let mut posterior = self.sweep(age, work)?;
                posterior.survival *= 1.0 - self.immediate.iter().sum::<f64>();
                if !(posterior.survival > 0.0) {
                    return Err("Unknown: no surviving command at this age".into());
                }
                Ok(posterior)
            })
    }

    /// Conditional on no answer, the phase chain starts in phase zero.
    /// P = I + D₀/Λ is substochastic. Keep directed bounds for the
    /// transition probabilities, Poisson weights and accumulated mass.
    fn sweep(&self, age: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Posterior> {
        use crate::control::interval::Interval;
        use crate::control::inventory::reserve_solver_items;
        let k = self.phases.len();
        reserve_solver_items::<f64>(work, k)?;
        let mut phases = vec![0.0; k];
        if age == 0.0 {
            phases[0] = 1.0;
            return Ok(Posterior { phases, survival: 1.0, error: 0.0 });
        }
        let zero = Interval::point(0.);
        let one = Interval::point(1.);
        work.charge(k)?;
        if k == 1 {
            // No possible phase advance. The sole state remains certain
            // given survival, including at ages far beyond the mean.
            let hazard = Interval::sum(self.phases[0].answer.map(Interval::point))?;
            let survival = hazard.scale(-age)?.exp()?.probability()?.midpoint();
            phases[0] = 1.0;
            return Ok(Posterior { phases, survival, error: 0.0 });
        }
        reserve_solver_items::<[Interval; 4]>(work, k)?;
        let mut transitions = Vec::with_capacity(k);
        let mut rate = 0.0_f64;
        for phase in &self.phases {
            let advance = Interval::point(phase.advance);
            let total = Interval::sum(phase.answer.map(Interval::point))?.add(advance)?;
            rate = rate.max(total.upper);
            transitions.push([total, advance]);
        }
        if rate == 0.0 {
            phases[0] = 1.0;
            return Ok(Posterior { phases, survival: 1.0, error: 0.0 });
        }
        let lambda = Interval::point(rate);
        for [stay, advance] in &mut transitions {
            *stay = one.sub(stay.div_positive(lambda)?)?.probability()?;
            *advance = advance.div_positive(lambda)?.probability()?;
        }
        let mean = rate * age;
        // Coupling clocks with means μ and μ+δ changes the L1 law by
        // at most 2(1-exp(-|δ|)) ≤ 2|δ|. Killing at an answer contracts it.
        let clock_error = lambda.scale(age)?.sub(Interval::point(mean))?;
        let clock_error = Interval::point((-clock_error.lower).max(clock_error.upper)).scale(2.)?;
        let mut tails = crate::control::value::PoissonTails::admitted(mean, work)?;
        let mut current = vec![zero; k];
        current[0] = one;
        let mut accumulated = vec![zero; k];
        let mut n = 0u64;
        loop {
            work.charge(k)?;
            let weight = crate::control::value::reward_moments::poisson_weight(&tails, n)?;
            let tail = tails.advance()?;
            for (target, value) in accumulated.iter_mut().zip(&current) {
                *target = target.weighted(weight, *value)?.probability()?;
            }
            let omitted = Interval::point(tail.survival).add(Interval::point(tail.survival_error))?.upper;
            if n as f64 >= mean {
                let kept = Interval::sum(accumulated.iter().copied())?;
                if omitted <= f64::EPSILON * kept.lower || omitted < f64::MIN_POSITIVE {
                    let mut distance = clock_error.add(Interval::point(omitted))?;
                    for (target, bound) in phases.iter_mut().zip(&accumulated) {
                        *target = bound.midpoint();
                        let delta = bound.sub(Interval::point(*target))?;
                        distance = distance.add(Interval::point((-delta.lower).max(delta.upper)))?;
                    }
                    let sum = Interval::sum(phases.iter().copied().map(Interval::point))?;
                    if sum.lower <= 0.0 || kept.lower <= 0.0 {
                        return Err("Unknown: unresolved command survival at this age".into());
                    }
                    // If ||x-y||₁ ≤ d then the normalized vectors differ
                    // by at most 2d/||y||₁. Add the rounding error of
                    // normalizing the midpoint vector itself. StageCut
                    // converts the combined L1 bound to TV exactly once.
                    let mut error = distance.scale(2.)?.div_positive(sum)?;
                    let mass = sum.midpoint();
                    if !(mass > 0.0) {
                        return Err("Unknown: command posterior normalization underflows".into());
                    }
                    for value in &mut phases {
                        let normalized = Interval::point(*value).div_positive(sum)?.probability()?;
                        *value /= mass;
                        let delta = normalized.sub(Interval::point(*value))?;
                        error = error.add(Interval::point((-delta.lower).max(delta.upper)))?;
                    }
                    return Ok(Posterior { phases, survival: mass.min(1.0), error: error.upper.min(2.0) });
                }
            }
            // Reverse iteration keeps both predecessor values intact.
            for i in (0..k).rev() {
                let mut next = current[i].mul(transitions[i][0])?;
                if i > 0 { next = next.weighted(transitions[i - 1][1], current[i - 1])?; }
                current[i] = next.probability()?;
            }
            n = n.checked_add(1).ok_or("uniformization step overflow")?;
        }
    }

    /// The marked intensity of answer `outcome` (0 applied, 1 terminated,
    /// 2 rejected) in each phase, 1/s: the diagonal of D_y. D₀ + Σ_y D_y has
    /// rows summing to 0 by construction (ageing + answers = total rate).
    pub(crate) fn answer_rates(&self, outcome: usize) -> Result<Vec<f64>> {
        if outcome > 2 {
            return Err("unknown command outcome".into());
        }
        Ok(self.phases.iter().map(|phase| phase.answer[outcome]).collect())
    }

    /// The log score of each of `samples` (`log_score`).
    fn sample_scores(&self, samples: &[(f64, Option<usize>)], work: &mut dyn crate::control::inventory::SolverWork) -> Result<Vec<f64>> {
        crate::control::inventory::reserve_solver_items::<f64>(work, samples.len())?;
        let mut scores = Vec::with_capacity(samples.len());
        for &(age, outcome) in samples {
            let value = if age == 0.0 {
                match outcome {
                    Some(y) => *self.immediate.get(y).ok_or("unknown command outcome")?,
                    // Censored at age 0: not answered on sending.
                    None => 1.0 - self.immediate.iter().sum::<f64>(),
                }
            } else {
                crate::control::inventory::with_workspace(work, |_| 0, |work| {
                    let mut posterior = self.unanswered_posterior(age, work)?;
                    Ok(match outcome {
                        Some(y) => {
                            crate::control::inventory::reserve_solver_items::<f64>(work, self.phases.len())?;
                            posterior.survival * posterior.condition(&self.answer_rates(y)?)?
                        }
                        None => posterior.survival,
                    })
                })?
            };
            if !(value > 0.0) {
                return Err("Unknown: a matured command sample has zero probability under the phase law".into());
            }
            scores.push(value.ln());
        }
        Ok(scores)
    }

    /// The weighted log score of the law's own formation data under this
    /// phase law: each retained point's added answered mass m at the mean
    /// time c̄ of that mass, scored as an answer (any outcome) at c̄,
    /// Σ m ln[(1 − Σ immediate) e₁exp(c̄D₀)(Σ_y D_y)1] (an atom at 0: m ln Σ
    /// immediate).
    fn formation_score(&self, atoms: &[(f64, f64)], work: &mut dyn crate::control::inventory::SolverWork) -> Result<f64> {
        use crate::control::interval::Interval;
        use crate::control::inventory::{reserve_solver_items, with_workspace};
        use crate::control::value::{PoissonTails, reward_moments::poisson_weight};
        // Only the unmarked density is consumed. Share P^n r among all
        // ages, r = answer rates, P = I + D0/lambda. No vector posterior
        // per atom and no stored history of powers.
        with_workspace(work, |_| 0, |work| {
            let k = self.phases.len();
            work.charge(k.saturating_add(atoms.len()))?;
            reserve_solver_items::<[Interval; 3]>(work, k)?;
            let mut rows = Vec::with_capacity(k);
            let mut rate = 0.0_f64;
            for phase in &self.phases {
                let answer = Interval::sum(phase.answer.map(Interval::point))?;
                let advance = Interval::point(phase.advance);
                let total = answer.add(advance)?;
                rate = rate.max(total.upper);
                rows.push([total, advance, answer]);
            }
            let immediate = self.immediate.iter().sum::<f64>();
            let one = Interval::point(1.);
            if rate > 0. {
                let lambda = Interval::point(rate);
                for [stay, advance, _] in &mut rows {
                    *stay = one.sub(stay.div_positive(lambda)?)?.probability()?;
                    *advance = advance.div_positive(lambda)?.probability()?;
                }
            }
            reserve_solver_items::<(Option<PoissonTails>, f64, Interval)>(work, atoms.len())?;
            let mut clocks = Vec::with_capacity(atoms.len());
            let mut remaining = 0;
            for &(time, _) in atoms {
                if time == 0. {
                    clocks.push((None, 0., Interval::point(immediate)));
                } else if k == 1 && time > 0. {
                    let hazard = rows[0][2];
                    let density = hazard.scale(-time)?.exp()?.mul(hazard)?.scale(1. - immediate)?;
                    clocks.push((None, 0., density));
                } else {
                    if !(rate > 0. && time > 0. && immediate < 1.) {
                        return Err("no delayed command density".into());
                    }
                    let mean = rate * time;
                    clocks.push((Some(PoissonTails::admitted(mean, work)?), mean, Interval::point(0.)));
                    remaining += 1;
                }
            }
            let mut n = 0u64;
            while remaining > 0 {
                work.charge(k.saturating_add(clocks.len()))?;
                // Substochastic P contracts the infinity norm. This
                // bounds every later coefficient, even before the mode.
                let cap = rows.iter().map(|row| row[2].upper).fold(0., f64::max);
                for (clock, mean, density) in &mut clocks {
                    let Some(tails) = clock.as_ref() else { continue };
                    *density = density.weighted(poisson_weight(tails, n)?, rows[0][2])?;
                    if n as f64 >= *mean {
                        let tail = tails.at(n);
                        let omitted = Interval::point(tail.survival)
                            .add(Interval::point(tail.survival_error))?.scale(cap)?.upper;
                        if omitted <= f64::EPSILON * density.lower || omitted < f64::MIN_POSITIVE {
                            *density = density.scale(1. - immediate)?;
                            *clock = None;
                            remaining -= 1;
                        }
                    }
                }
                if remaining == 0 { break; }
                for i in 0..k {
                    let [stay, advance, value] = rows[i];
                    let mut next = stay.mul(value)?;
                    if i + 1 < k { next = next.weighted(advance, rows[i + 1][2])?; }
                    rows[i][2] = next;
                }
                n = n.checked_add(1).ok_or("phase score step overflow")?;
            }
            let mut score = 0.;
            for ((_, mass), (_, _, density)) in atoms.iter().zip(clocks) {
                if density.lower <= 0. {
                    return Err("command phase law gives no density to its own formation mass".into());
                }
                score += mass * density.midpoint().ln();
            }
            Ok(score)
        })
    }

    /// Keep each coarser set only when comparing the whole family.
    pub(crate) fn nested_breakpoints(
        law: &ConfirmationLatencyLaw, operation: CommandOperation, work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Vec<Vec<f64>>> {
        let n = law.answered[index(operation)].len();
        crate::control::inventory::reserve_solver_items::<Vec<f64>>(work, n)?;
        let mut family = Vec::with_capacity(n);
        let last = Self::merge_until(law, operation, 1, work, |points, work| {
            crate::control::inventory::reserve_solver_items::<f64>(work, points.len())?;
            family.push(points.to_vec());
            Ok(())
        })?;
        family.push(last);
        family.reverse();
        Ok(family)
    }

    /// Merge adjacent intervals by the best formation score. Stop once
    /// the requested count is reached. A single-count reader need not
    /// store the finer sets or evaluate any coarser set.
    pub(crate) fn merge_until(
        law: &ConfirmationLatencyLaw, operation: CommandOperation, target: usize,
        work: &mut dyn crate::control::inventory::SolverWork, mut finer: impl FnMut(&[f64], &mut dyn crate::control::inventory::SolverWork) -> Result<()>,
    ) -> Result<Vec<f64>> {
        let points = &law.answered[index(operation)];
        // Atoms, current and trial breakpoints, one candidate law and
        // its answer rates. The last phase can be an unresolved tail.
        crate::control::inventory::reserve_solver_items::<(Phase, [f64; 6])>(work, points.len().saturating_add(1))?;
        let mut held = 0.0;
        let mut atoms = Vec::with_capacity(points.len());
        atoms.extend(points.iter().filter_map(|point| {
            let mass = (point.point - held).max(0.0);
            held = held.max(point.point);
            (mass > 0.0).then_some((point.mean_seconds, mass))
        }));
        let mut current: Vec<f64> = points.iter().map(|point| point.seconds).collect();
        if current.is_empty() {
            return Err("Unknown: the command has no resolution clock".into());
        }
        let mut candidate = Vec::with_capacity(current.len() - 1);
        while current.len() > target.max(1) {
            let mut best: Option<(f64, usize)> = None;
            for removed in 0..current.len() - 1 {
                candidate.clear();
                candidate.extend_from_slice(&current[..removed]);
                candidate.extend_from_slice(&current[removed + 1..]);
                let Ok(phases) = Self::of(law, operation, Some(&candidate)) else { continue };
                // A merge that leaves an atom of its own data without
                // density is no candidate, as one `of` refuses is not.
                let refused = work.refusals();
                let score = match phases.formation_score(&atoms, work) {
                    Ok(score) => score,
                    Err(reason) if work.refused_since(refused) => return Err(reason),
                    Err(_) => continue,
                };
                if best.as_ref().is_none_or(|(top, _)| score > *top) {
                    best = Some((score, removed));
                }
            }
            let Some((_, removed)) = best else { break };
            finer(&current, work)?;
            current.remove(removed);
        }
        Ok(current)
    }

    /// The log score differences, sample by sample, of each candidate
    /// in the nested family (coarsest first) against the
    /// `incumbent` candidate on `samples` — commands matured after the law
    /// was formed, each scored once under it. Candidates are scored from
    /// the fewest phases up; one the work budget cannot score ends the
    /// scoring with those done. Returns (candidate index, differences).
    pub(crate) fn score_differences(
        law: &ConfirmationLatencyLaw, operation: CommandOperation, candidates: &[Vec<f64>],
        incumbent: usize, samples: &[(f64, Option<usize>)], work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Vec<(usize, Vec<f64>)>> {
        let installed = candidates.get(incumbent).ok_or("no incumbent phase candidate")?;
        let score = |points: &[f64], work: &mut dyn crate::control::inventory::SolverWork| {
            use crate::control::inventory::{with_workspace, vec_heap, reserve_solver_items};
            with_workspace(work, vec_heap, |work| {
                reserve_solver_items::<Phase>(work, points.len().saturating_add(1))?;
                reserve_solver_items::<f64>(work, points.len())?;
                Self::of(law, operation, Some(points))?.sample_scores(samples, work)
            })
        };
        let base = score(installed, work)?;
        crate::control::inventory::reserve_solver_items::<(usize, Vec<f64>)>(work, candidates.len())?;
        let mut differences = Vec::with_capacity(candidates.len());
        // Refinement splits a residence interval or isolates the atom at zero.
        // Keep only the current law and stop constructing laws on refusal.
        for (index, candidate) in candidates.iter().enumerate() {
            if index == incumbent { continue; }
            let refused = work.refusals();
            let mut scores = match score(candidate, work) {
                Ok(scores) => scores,
                Err(_) if !differences.is_empty() && work.refused_since(refused) => { work.recovered(); break },
                Err(reason) => return Err(reason),
            };
            for (score, old) in scores.iter_mut().zip(&base) { *score -= *old; }
            differences.push((index, scores));
        }
        Ok(differences)
    }
}

impl Posterior {
    /// An observation y of the command at the current belief:
    /// p ← p D_y / (p D_y 1) with the per-phase likelihood `likelihood`
    /// (the diagonal of D_y: `PhaseLaw::answer_rates` for the exchange's
    /// answer, or the phase likelihood a public or private fact has under
    /// the event law). Returns the normalizer, the observation's
    /// likelihood; zero means the model does not support the fact and is
    /// an error for the caller to check against its facts, never patched.
    pub(crate) fn condition(&mut self, likelihood: &[f64]) -> Result<f64> {
        if likelihood.len() != self.phases.len() || likelihood.iter().any(|l| !(l.is_finite() && *l >= 0.0)) {
            return Err("invalid command observation likelihood".into());
        }
        let total: f64 = self.phases.iter().zip(likelihood).map(|(p, l)| p * l).sum();
        if !(total > 0.0 && total.is_finite()) {
            return Err("Unknown: the command phase law does not support the observed fact".into());
        }
        for (p, l) in self.phases.iter_mut().zip(likelihood) {
            *p = (*p * l) / total;
        }
        Ok(total)
    }
}

#[cfg(test)]
mod formation_tests {
    use super::*;
    #[test]
    fn shared_density_matches_erlang_and_filtered_likelihood() {
        let law = PhaseLaw {
            immediate: [0.25, 0., 0.],
            phases: vec![
                Phase { answer: [0.; 3], advance: 4. },
                Phase { answer: [3., 0., 1.], advance: 0. },
            ],
            breakpoints: vec![0.25],
        };
        let atoms = [(0., 0.25), (0.01, 0.1), (0.4, 0.5), (4., 0.15)];
        let mut work = 1_000_000usize;
        let score = law.formation_score(&atoms, &mut work).unwrap();
        let mut expected = 0.25 * 0.25_f64.ln();
        for &(t, m) in &atoms[1..] {
            let mut posterior = law.unanswered_posterior(t, &mut work).unwrap();
            let density = posterior.survival * posterior.condition(&[0., 4.]).unwrap();
            let analytic = 0.75 * 16. * t * (-4. * t).exp();
            assert!((density / analytic - 1.).abs() < 1e-11);
            expected += m * analytic.ln();
        }
        assert!((score - expected).abs() < 1e-11);
        let mut exhausted = 0usize;
        assert!(law.formation_score(&atoms, &mut exhausted).is_err());
    }
}
