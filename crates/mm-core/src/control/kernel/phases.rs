//! Finite-phase Markov form of a command's answer law (final design §3
//! "命令"; #407 A1 / #409 A6): the non-exponential resolution clock R of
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
        let chosen: Vec<f64> = match breakpoints {
            Some(times) => {
                if times.windows(2).any(|pair| pair[0] >= pair[1])
                    || times.iter().any(|time| !points.iter().any(|point| point.seconds == *time))
                    || times.last() != points.last().map(|point| &point.seconds)
                {
                    return Err("phase breakpoints must be increasing retained times ending at the last".into());
                }
                times.to_vec()
            }
            None => points.iter().map(|point| point.seconds).collect(),
        };
        let mut immediate = [0.0; 3];
        let mut phases = Vec::new();
        let mut kept_breakpoints = Vec::new();
        let mut start = 0.0;
        let mut resolved = 0.0;
        let mut cursor = 0;
        for &end in &chosen {
            // Merge every retained point in (start, end] (or the atom at 0).
            let (mut mass, mut mean_mass) = (0.0, 0.0);
            while cursor < points.len() && points[cursor].seconds <= end {
                let point = &points[cursor];
                let previous = if cursor == 0 { 0.0 } else { points[cursor - 1].point };
                let added = point.point - previous;
                mass += added;
                mean_mass += added * point.mean_seconds;
                cursor += 1;
            }
            let survival = 1.0 - resolved;
            if end == 0.0 {
                for (target, share) in immediate.iter_mut().zip(shares) {
                    *target = mass * share;
                }
                resolved += mass;
                continue;
            }
            if survival <= 0.0 {
                break;
            }
            let after = (survival - mass).max(0.0);
            let width = end - start;
            let mean_added = if mass > 0.0 { mean_mass / mass } else { end };
            let stay = (mass * (mean_added - start).max(0.0) + after * width) / survival;
            if !(stay.is_finite() && stay > 0.0) {
                return Err("command phase has no positive mean stay".into());
            }
            let answered = mass / survival;
            phases.push(Phase {
                answer: shares.map(|share| answered * share / stay),
                advance: (1.0 - answered) / stay,
            });
            kept_breakpoints.push(end);
            resolved += mass;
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
    /// phase (the age-0 atom is excluded by the conditioning), D₀ the
    /// sub-generator of no answer (−total rate on the diagonal, ageing on
    /// the superdiagonal). Computed by uniformization, P = I + D₀/Λ with Λ
    /// the largest total rate, v = Σ_n Pois(n; Λa) e₁Pⁿ; the Poisson mass
    /// past the last term bounds the omitted part (every e₁Pⁿ has mass at
    /// most one). A zero unanswered probability is a law that does not
    /// support the fact.
    pub(crate) fn unanswered_posterior(&self, age: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Posterior> {
        if !(age.is_finite() && age >= 0.0) || self.phases.is_empty() {
            return Err("invalid command age or empty phase law".into());
        }
        let totals: Vec<f64> = self.phases.iter().map(|phase| phase.answer.iter().sum::<f64>() + phase.advance).collect();
        let rate = totals.iter().fold(0.0_f64, |most, total| most.max(*total));
        let k = self.phases.len();
        let not_immediate = 1.0 - self.immediate.iter().sum::<f64>();
        let mut current = vec![0.0; k];
        current[0] = 1.0;
        if age == 0.0 || rate == 0.0 {
            return Ok(Posterior { phases: current, survival: not_immediate, error: 0.0 });
        }
        let mean = rate * age;
        let mut tails = crate::control::value::PoissonTails::new(mean)?;
        let mut accumulated = vec![0.0; k];
        let mut n: u64 = 0;
        loop {
            work.charge(k)?;
            let (weight, _) = crate::control::value::poisson_pmf(n, mean);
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
                let posterior: Vec<f64> = accumulated.iter().map(|value| value / mass).collect();
                return Ok(Posterior {
                    phases: posterior,
                    survival: mass * not_immediate,
                    error: (2.0 * omitted / mass + rounding).min(2.0),
                });
            }
            // current ← current P.
            let mut next = vec![0.0; k];
            for phase in 0..k {
                next[phase] += current[phase] * (1.0 - totals[phase] / rate);
                if phase + 1 < k {
                    next[phase + 1] += current[phase] * self.phases[phase].advance / rate;
                }
            }
            current = next;
            n = n.checked_add(1).ok_or("uniformization step overflow")?;
        }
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

    #[test]
    fn unknown_shares_or_tail_are_unknown() {
        let mut unknown = law(vec![point(0.01, 0.5, 0.005)], Some(0.1), 0.0);
        unknown.basis[0].outcome_share_known = false;
        assert!(PhaseLaw::of(&unknown, CommandOperation::Post, None).unwrap_err().starts_with("Unknown"));
        let no_tail = law(vec![point(0.01, 0.5, 0.005)], None, 0.0);
        assert!(PhaseLaw::of(&no_tail, CommandOperation::Post, None).unwrap_err().starts_with("Unknown"));
    }
}
