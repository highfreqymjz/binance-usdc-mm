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
    /// Total-variation bound of the normalized posterior's truncation and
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
            let stay = after.mul_add(width, offset_mass.max(0.0)) / survival;
            if !(stay.is_finite() && stay > 0.0) {
                return Err("command phase has no positive mean stay".into());
            }
            let answered = mass / survival;
            phases.push(Phase {
                answer: shares.map(|share| answered * share / stay),
                advance: (1.0 - answered) / stay,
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
        Ok(Self { immediate, phases, breakpoints: kept_breakpoints })
    }

    /// §3 filtering of a command still unanswered at `age` seconds after
    /// its send: p ← p exp(aD₀)/(p exp(aD₀)1) from entry into the first
    /// phase (the age-0 atom is excluded by the conditioning). `survival`
    /// includes the atom.
    pub(crate) fn unanswered_posterior(&self, age: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Posterior> {
        if self.phases.is_empty() {
            return Err("invalid command age or empty phase law".into());
        }
        crate::control::inventory::with_workspace(work,
            |posterior: &Posterior| crate::control::inventory::vec_heap(&posterior.phases), |work| {
                crate::control::inventory::reserve_solver_items::<f64>(work, self.phases.len())?;
                let mut entry = vec![0.0; self.phases.len()];
                entry[0] = 1.0;
                let mut posterior = self.propagate(&entry, age, work)?;
                posterior.survival *= 1.0 - self.immediate.iter().sum::<f64>();
                Ok(posterior)
            })
    }

    /// No observable answer for `seconds` from the hidden phase belief
    /// `from`: p ← p exp(ΔD₀)/(p exp(ΔD₀)1), D₀ the sub-generator of no
    /// answer (−total rate on the diagonal, ageing on the superdiagonal);
    /// `survival` is the normalizer p exp(ΔD₀)1, the likelihood of the
    /// silence. Computed by uniformization, P = I + D₀/Λ with Λ the largest
    /// total rate, v = Σ_n Pois(n; ΛΔ) pPⁿ; the Poisson mass past the last
    /// term bounds the omitted part (every pPⁿ has mass at most one). A zero
    /// normalizer is a law that does not support the fact.
    pub(crate) fn propagate(&self, from: &[f64], seconds: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Posterior> {
        let k = self.phases.len();
        if !(seconds.is_finite() && seconds >= 0.0) || k == 0 || from.len() != k
            || from.iter().any(|p| !(p.is_finite() && *p >= 0.0))
        {
            return Err("invalid command age or phase belief".into());
        }
        let start: f64 = from.iter().sum();
        if !(start > 0.0) {
            return Err("command phase belief has no mass".into());
        }
        crate::control::inventory::with_workspace(work,
            |posterior: &Posterior| crate::control::inventory::vec_heap(&posterior.phases), |work| {
            crate::control::inventory::reserve_solver_items::<[f64; 2]>(work, k)?;
            let current: Vec<f64> = from.iter().map(|p| p / start).collect();
            let totals: Vec<f64> = self.phases.iter().map(|phase| phase.answer.iter().sum::<f64>() + phase.advance).collect();
            let rate = totals.iter().fold(0.0_f64, |most, total| most.max(*total));
            if seconds == 0.0 || rate == 0.0 {
                return Ok(Posterior { phases: current, survival: 1.0, error: 0.0 });
            }
            let mean = rate * seconds;
            self.sweep(current, &totals, rate, mean, work)
        })
    }

    fn sweep(
        &self, mut current: Vec<f64>, totals: &[f64], rate: f64, mean: f64,
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Posterior> {
        let k = current.len();
        let mut tails = crate::control::value::PoissonTails::admitted(mean, work)?;
        crate::control::inventory::reserve_solver_items::<[f64; 2]>(work, k)?;
        let mut accumulated = vec![0.0; k];
        let mut next = vec![0.0; k];
        let mut n: u64 = 0;
        loop {
            work.charge(k)?;
            let (weight, _) = tails.pmf(n);
            let tail = tails.advance()?;
            for (target, value) in accumulated.iter_mut().zip(&current) {
                *target += weight * value;
            }
            let mass: f64 = accumulated.iter().sum();
            let omitted = tail.survival + tail.survival_error;
            if (n as f64) >= mean && (omitted <= f64::EPSILON * mass || omitted < f64::MIN_POSITIVE) {
                if !(mass > 0.0) {
                    return Err("command answer law does not support an unanswered command at this age".into());
                }
                let rounding = 8.0 * f64::EPSILON * (n as f64 + 1.0);
                for value in &mut accumulated { *value /= mass; }
                return Ok(Posterior {
                    phases: accumulated,
                    survival: mass,
                    // Total variation. With q the kept terms (mass m) and u
                    // the omitted ones (u ≥ 0, mass U ≤ `omitted`), the true
                    // posterior is (q + u)/(m + U) and
                    //   ‖q/m − (q + u)/(m + U)‖₁ ≤ 2U/(m + U),
                    // so TV = ½‖·‖₁ ≤ U/(m + U) ≤ omitted/m; the rounding of
                    // the sums adds half its L1 bound.
                    error: (omitted / mass + rounding / 2.0).min(1.0),
                });
            }
            // current ← current P.
            next.fill(0.0);
            for phase in 0..k {
                next[phase] += current[phase] * (1.0 - totals[phase] / rate);
                if phase + 1 < k {
                    next[phase + 1] += current[phase] * self.phases[phase].advance / rate;
                }
            }
            std::mem::swap(&mut current, &mut next);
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
        let mut score = 0.0;
        let rates: Vec<f64> = self.phases.iter().map(|phase| phase.answer.iter().sum()).collect();
        for &(time, mass) in atoms {
            let value = if time == 0.0 {
                self.immediate.iter().sum::<f64>()
            } else {
                crate::control::inventory::with_workspace(work, |_| 0, |work| {
                    let mut posterior = self.unanswered_posterior(time, work)?;
                    Ok(posterior.survival * posterior.condition(&rates)?)
                })?
            };
            if !(value > 0.0) {
                return Err("command phase law gives no density to its own formation mass".into());
            }
            score += mass * value.ln();
        }
        Ok(score)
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
        let base = Self::of(law, operation, Some(installed))?.sample_scores(samples, work)?;
        crate::control::inventory::reserve_solver_items::<(usize, Vec<f64>)>(work, candidates.len())?;
        let mut differences = Vec::with_capacity(candidates.len());
        // Refinement splits a residence interval or isolates the atom at zero.
        // Keep only the current law and stop constructing laws on refusal.
        for (index, candidate) in candidates.iter().enumerate() {
            if index == incumbent { continue; }
            let phases = Self::of(law, operation, Some(candidate))?;
            let refused = work.refusals();
            let mut scores = match phases.sample_scores(samples, work) {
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
        if !(total > 0.0) {
            return Err("Unknown: the command phase law does not support the observed fact".into());
        }
        for (p, l) in self.phases.iter_mut().zip(likelihood) {
            *p *= l / total;
        }
        Ok(total)
    }
}

#[cfg(test)]
impl PhaseLaw {
    /// P(answered within phase k | entered) and the mean stay, from the
    /// rates: the two quantities the construction preserves.
    pub(crate) fn phase_moments(&self, phase: usize) -> Option<(f64, f64)> {
        let phase = self.phases.get(phase)?;
        let answer: f64 = phase.answer.iter().sum();
        let total = answer + phase.advance;
        (total > 0.0).then(|| (answer / total, 1.0 / total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::model::{CommandLawBasis, CommandLawSource, ConfirmationLatencyPoint, ShareSource};

    fn law(points: Vec<ConfirmationLatencyPoint>, tail: Option<f64>, rejection: f64) -> ConfirmationLatencyLaw {
        let mut law = ConfirmationLatencyLaw::default();
        let basis = CommandLawBasis {
            source: CommandLawSource::CalibratedChannelResponseClock,
            channel_samples: 10,
            own_samples: 10,
            hazard_ratio: 1.0,
            local_samples: 0,
            outcome_share_known: true,
            rejection_share: Some(rejection),
            termination_share: Some(0.0),
            rejection_source: ShareSource::OwnAnswers,
        };
        law.basis = [basis; 3];
        law.answered[0] = points;
        law.answered_tail_seconds[0] = tail;
        law
    }

    fn point(seconds: f64, point: f64, mean_seconds: f64) -> ConfirmationLatencyPoint {
        ConfirmationLatencyPoint { seconds, point, mean_seconds, variance: 0.0 }
    }

    /// Each phase reproduces its answer probability and restricted mean
    /// stay exactly, an age-0 atom is immediate, and the tail phase uses
    /// the published bound.
    #[test]
    fn phases_preserve_answer_mass_and_restricted_mean() {
        let points = vec![point(0.0, 0.1, 0.0), point(0.01, 0.5, 0.006), point(0.05, 0.9, 0.02)];
        let law = law(points, Some(0.2), 0.25);
        let phases = PhaseLaw::of(&law, CommandOperation::Post, None).unwrap();
        assert!((phases.immediate[0] - 0.075).abs() < 1e-15 && (phases.immediate[2] - 0.025).abs() < 1e-15);
        assert_eq!(phases.phases.len(), 3);
        // Phase 1: entered with S = .9, answered .4 → q = 4/9, stay
        // (.4·.006 + .5·.01)/.9.
        let (q, stay) = phases.phase_moments(0).unwrap();
        assert!((q - 0.4 / 0.9).abs() < 1e-14);
        assert!((stay - (0.4 * 0.006 + 0.5 * 0.01) / 0.9).abs() < 1e-15);
        // Phase 2: S = .5, answered .4 → q = .8, stay (.4·(.02 − .01) + .1·.04)/.5.
        let (q, stay) = phases.phase_moments(1).unwrap();
        assert!((q - 0.8).abs() < 1e-14);
        assert!((stay - (0.4 * 0.01 + 0.1 * 0.04) / 0.5).abs() < 1e-15);
        // Tail: everything answered, mean stay .2 − .05.
        let (q, stay) = phases.phase_moments(2).unwrap();
        assert_eq!(q, 1.0);
        assert!((stay - 0.15).abs() < 1e-15);
        // Outcome split by the shares.
        let phase = phases.phases[0];
        assert!((phase.answer[2] / (phase.answer[0] + phase.answer[2]) - 0.25).abs() < 1e-15);
    }

    /// The family holds every breakpoint count from one to all retained
    /// points, each a subset of the next (merges are nested), each ending
    /// at the last retained time and a valid argument of `PhaseLaw::of`;
    /// a count is laid back onto the law it came from.
    #[test]
    fn the_phase_family_is_nested_down_to_one_breakpoint() {
        let times = [0.01, 0.02, 0.03, 0.04, 0.05];
        let points = times.iter().enumerate().map(|(i, &t)| point(t, 0.2 * (i + 1) as f64, t - 0.005)).collect();
        let law = law(points, Some(0.06), 0.0);
        let family = law.phase_family(CommandOperation::Post, &mut usize::MAX.clone()).unwrap();
        assert_eq!(family.len(), times.len());
        for (k, breakpoints) in family.iter().enumerate() {
            assert_eq!(breakpoints.len(), k + 1);
            assert_eq!(breakpoints.last(), Some(&0.05));
            assert!(PhaseLaw::of(&law, CommandOperation::Post, Some(breakpoints)).is_ok());
            if let Some(finer) = family.get(k + 1) {
                assert!(breakpoints.iter().all(|time| finer.contains(time)));
            }
        }
        assert_eq!(law.breakpoints_at(CommandOperation::Post, 2, &mut usize::MAX.clone()).unwrap(), Some(family[1].clone()));
        assert_eq!(law.breakpoints_at(CommandOperation::Post, 5, &mut usize::MAX.clone()).unwrap(), None);
    }

    /// Coarser breakpoints merge masses and means exactly; the answered
    /// probability over the merged span equals the product form of the fine
    /// phases.
    #[test]
    fn coarser_breakpoints_merge_exactly() {
        let points = vec![point(0.01, 0.4, 0.006), point(0.02, 0.6, 0.015), point(0.05, 1.0, 0.03)];
        let law = law(points, None, 0.0);
        let fine = PhaseLaw::of(&law, CommandOperation::Post, None).unwrap();
        let coarse = PhaseLaw::of(&law, CommandOperation::Post, Some(&[0.02, 0.05])).unwrap();
        assert_eq!(coarse.phases.len(), 2);
        let (q_coarse, stay_coarse) = coarse.phase_moments(0).unwrap();
        let (q0, s0) = fine.phase_moments(0).unwrap();
        let (q1, s1) = fine.phase_moments(1).unwrap();
        assert!((q_coarse - (q0 + (1.0 - q0) * q1)).abs() < 1e-14);
        assert!((stay_coarse - (s0 + (1.0 - q0) * s1)).abs() < 1e-15);
        // Fully resolved at the last point: no tail bound needed, no ageing out.
        assert_eq!(coarse.phases.last().unwrap().advance, 0.0);
    }

    /// Two phases with total rates 2 and 1 and ageing 1 out of the first:
    /// e₁exp(aD₀) = (e^{−2a}, e^{−a} − e^{−2a}) exactly.
    #[test]
    fn unanswered_posterior_matches_the_matrix_exponential() {
        let phases = PhaseLaw {
            immediate: [0.1, 0.0, 0.0],
            phases: vec![Phase { answer: [1.0, 0.0, 0.0], advance: 1.0 }, Phase { answer: [0.75, 0.0, 0.25], advance: 0.0 }],
            breakpoints: vec![0.5],
        };
        for age in [0.0, 0.3, 1.7, 40.0] {
            let posterior = phases.unanswered_posterior(age, &mut usize::MAX.clone()).unwrap();
            let exact = [(-2.0 * age).exp(), (-age).exp() - (-2.0 * age).exp()];
            let mass = exact[0] + exact[1];
            assert!((posterior.survival - 0.9 * mass).abs() <= 1e-12 * mass.max(1e-300), "{age}");
            for phase in 0..2 {
                assert!((posterior.phases[phase] - exact[phase] / mass).abs() < 1e-12, "{age} {phase}");
            }
            assert!(posterior.error < 1e-12);
        }
    }

    /// §8: the filter of an observation history does not read the hidden
    /// phase. One second of silence gives the same belief and likelihood
    /// whether it is filtered whole or in two pieces (a latent ageing early
    /// or late is not an input), and conditioning on an observed answer
    /// weighs the phases by its rates.
    #[test]
    fn the_filter_does_not_read_the_hidden_phase() {
        let phases = PhaseLaw {
            immediate: [0.0; 3],
            phases: vec![Phase { answer: [1.0, 0.0, 0.0], advance: 1.0 }, Phase { answer: [0.75, 0.0, 0.25], advance: 0.0 }],
            breakpoints: vec![0.5],
        };
        let whole = phases.propagate(&[1.0, 0.0], 1.0, &mut usize::MAX.clone()).unwrap();
        let first = phases.propagate(&[1.0, 0.0], 0.3, &mut usize::MAX.clone()).unwrap();
        let second = phases.propagate(&first.phases, 0.7, &mut usize::MAX.clone()).unwrap();
        for phase in 0..2 {
            assert!((whole.phases[phase] - second.phases[phase]).abs() < 1e-12);
        }
        assert!((whole.survival - first.survival * second.survival).abs() < 1e-12);
        // A rejection can only come from the second phase.
        let mut posterior = whole.clone();
        let likelihood = posterior.condition(&phases.answer_rates(2).unwrap()).unwrap();
        assert!((likelihood - 0.25 * whole.phases[1]).abs() < 1e-15);
        assert_eq!(posterior.phases[0], 0.0);
        // A fact the law cannot produce is not patched.
        let mut first_only = Posterior { phases: vec![1.0, 0.0], survival: 1.0, error: 0.0 };
        assert!(first_only.condition(&phases.answer_rates(2).unwrap()).is_err());
    }

    /// The count follows the prospective score, whichever way it points.
    /// Answers at 8–10 ms, just before the first retained time: the fine
    /// law's first phase is an exponential stay (its answer density is
    /// largest at age 0), so the single coarse phase over [0, 50 ms]
    /// scores them higher. Against the fine incumbent, the coarse
    /// candidate's per-sample differences sum to the score gap, and
    /// accumulated they establish its gain beyond its standard error.
    #[test]
    fn the_phase_count_follows_the_prospective_score() {
        let points = vec![point(0.01, 0.5, 0.009), point(0.02, 0.6, 0.015), point(0.05, 1.0, 0.03)];
        let law = law(points, None, 0.0);
        let samples: Vec<(f64, Option<usize>)> = (0..20).map(|i| (0.008 + 0.0001 * i as f64, Some(0))).collect();
        let candidates = [vec![0.05], vec![0.01, 0.02, 0.05]];
        let differences = PhaseLaw::score_differences(&law, CommandOperation::Post, &candidates, 1, &samples, &mut usize::MAX.clone()).unwrap();
        assert_eq!(differences.len(), 1);
        assert_eq!(differences[0].0, 0);
        let fine = PhaseLaw::of(&law, CommandOperation::Post, None).unwrap().log_score(&samples, &mut usize::MAX.clone()).unwrap();
        let coarse = PhaseLaw::of(&law, CommandOperation::Post, Some(&[0.05])).unwrap()
            .log_score(&samples, &mut usize::MAX.clone()).unwrap();
        assert!(coarse > fine);
        assert!((coarse - fine - differences[0].1.iter().sum::<f64>()).abs() < 1e-9);
        // Two formations' samples accumulate; one sample establishes nothing.
        let mut gain = crate::control::model::ScoreGain::default();
        gain.add(1, differences[0].1[0], 0.0);
        assert!(!gain.established());
        for (index, &difference) in differences[0].1[1..].iter().enumerate() {
            gain.add(2 + index as u64, difference, 0.0);
        }
        assert!(gain.established());
        assert!((gain.sum - differences[0].1.iter().sum::<f64>()).abs() < 1e-9);
        // A learned forgetting rate weighs the old samples down: the
        // effective sample count falls below the samples taken.
        let mut forgetting = crate::control::model::ScoreGain::default();
        for (index, &difference) in differences[0].1.iter().enumerate() {
            forgetting.add(index as u64 * 1_000_000_000, difference, 0.5);
        }
        assert!(forgetting.effective_samples() < differences[0].1.len() as f64);
    }

    #[test]
    fn unknown_shares_or_tail_are_unknown() {
        let mut unknown = law(vec![point(0.01, 0.5, 0.005)], Some(0.1), 0.0);
        unknown.basis[0].outcome_share_known = false;
        assert!(PhaseLaw::of(&unknown, CommandOperation::Post, None).unwrap_err().starts_with("Unknown"));
        let no_tail = law(vec![point(0.01, 0.5, 0.005)], None, 0.0);
        assert!(PhaseLaw::of(&no_tail, CommandOperation::Post, None).unwrap_err().starts_with("Unknown"));
    }
}
