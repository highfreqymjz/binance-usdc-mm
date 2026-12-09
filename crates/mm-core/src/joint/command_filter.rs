//! Competing-risk filter of a command's hidden phase (final design §3
//! commands, §4.1 commands).
//!
//! A command's send, exchange effect, acknowledgement, rejection and
//! censoring follow one competing-risk law. Its non-exponential clocks are
//! represented by a finite phase (Markovian arrival) law: D0 is the
//! sub-generator of the hidden phase without an observable event, D_y ≥ 0
//! the marked intensity matrix of observation y, and D0 + Σ_y D_y is a
//! generator (nonnegative off the diagonal, rows summing to 0). The Trader's
//! belief of the hidden phase is the row vector p:
//!
//! ```text
//!   no observation for Δ seconds:  p ← p exp(Δ D0) / (p exp(Δ D0) 1)
//!   observation y:                  p ← p D_y / (p D_y 1)
//!   deterministic clock or atom:    p ← p K / (p K 1)   (K ≥ 0 substochastic)
//! ```
//!
//! Each normalizer is the likelihood of what was observed and is recorded;
//! a zero normalizer means the model does not support the observed fact and
//! is returned as an error for the caller to check against its facts — the
//! belief is never patched. The hidden phase is a modelling latent: a hidden
//! transition (a phase change, a physical effect not yet reported) changes
//! only this belief through exp(ΔD0) and never reaches the policy as an
//! event. Only observations and legal clocks are inputs here.
//!
//! exp(ΔD0) acts by uniformization: with Λ ≥ max_i(−D0_ii) and the
//! substochastic P = I + D0/Λ, p exp(ΔD0) = Σ_k Pois(k; ΛΔ) p P^k. The
//! series is summed until the Poisson weights left are below the f64
//! resolution of the mass already summed; ΛΔ is split into pieces whose
//! e^{−ΛΔ} does not underflow (each piece renormalizes and its normalizer
//! multiplies into the likelihood), so no tail mass is lost silently: the
//! omitted Poisson mass is returned as the step's error bound.
//!
//! The number of phases is not fixed: candidate laws of different orders,
//! fitted by their owner on the same matured samples, are compared by
//! their prospective log score and their measured work per step
//! (`select_order`).
use crate::Result;
use serde::{Deserialize, Serialize};

/// The observation law of one command: D0 and the marked matrices D_y,
/// dense row major (n × n), n hidden phases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationLaw {
    pub phases: usize,
    pub hidden: Vec<f64>,
    pub observed: Vec<Vec<f64>>,
}

/// The filtered belief of the hidden phase and the log likelihood of the
/// observations it has absorbed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseBelief {
    pub probabilities: Vec<f64>,
    pub log_likelihood: f64,
    /// Σ of the Poisson mass omitted by the uniformization series (an upper
    /// bound on the L1 error of the unnormalized belief, per unit mass).
    pub truncation: f64,
}

/// The largest uniformized Poisson mean per piece: e^{−x} stays a normal
/// f64 (ln of the smallest normal number), so the first weight is exact.
fn piece_limit() -> f64 {
    -f64::MIN_POSITIVE.ln() - 1.0
}

impl ObservationLaw {
    pub fn validate(&self) -> Result<()> {
        let n = self.phases;
        if n == 0 || self.hidden.len() != n * n || self.observed.iter().any(|d| d.len() != n * n) {
            return Err("command observation law dimensions differ".into());
        }
        for i in 0..n {
            let mut row = 0.0;
            let mut scale: f64 = 0.0;
            for j in 0..n {
                let h = self.hidden[i * n + j];
                if !h.is_finite() || (i != j && h < 0.0) || (i == j && h > 0.0) {
                    return Err("D0 is not a sub-generator".into());
                }
                row += h;
                scale = scale.max(h.abs());
                for d in &self.observed {
                    let v = d[i * n + j];
                    if !(v.is_finite() && v >= 0.0) {
                        return Err("an observation matrix has a negative or non-finite entry".into());
                    }
                    row += v;
                    scale = scale.max(v);
                }
            }
            // Rounding of the row sum: one ulp of the scale per term.
            if row.abs() > scale * f64::EPSILON * (n * (self.observed.len() + 1)) as f64 {
                return Err("D0 + Σ D_y rows do not sum to zero".into());
            }
        }
        Ok(())
    }

    /// Λ = max_i(−D0_ii); 0 when no phase can move or be observed.
    fn uniformization_rate(&self) -> f64 {
        (0..self.phases).map(|i| -self.hidden[i * self.phases + i]).fold(0.0, f64::max)
    }
}

impl PhaseBelief {
    /// The belief at send: the phase law the command starts in.
    pub fn new(law: &ObservationLaw, initial: Vec<f64>) -> Result<Self> {
        law.validate()?;
        if initial.len() != law.phases || initial.iter().any(|p| !(p.is_finite() && *p >= 0.0)) {
            return Err("initial phase law is not a probability vector".into());
        }
        let total: f64 = initial.iter().sum();
        if !(total > 0.0) {
            return Err("initial phase law has no mass".into());
        }
        Ok(Self { probabilities: initial.into_iter().map(|p| p / total).collect(), log_likelihood: 0.0, truncation: 0.0 })
    }

    fn normalize(&mut self, next: Vec<f64>, what: &str) -> Result<()> {
        let total: f64 = next.iter().sum();
        if !(total.is_finite() && total > 0.0) {
            return Err(format!("the command law does not support {what}").into());
        }
        self.log_likelihood += total.ln();
        self.probabilities = next.into_iter().map(|p| p / total).collect();
        Ok(())
    }

    /// No observable event for `seconds`: p ← p exp(ΔD0)/normalizer.
    pub fn advance(&mut self, law: &ObservationLaw, seconds: f64) -> Result<()> {
        if !(seconds.is_finite() && seconds >= 0.0) || self.probabilities.len() != law.phases {
            return Err("invalid command filter interval".into());
        }
        let rate = law.uniformization_rate();
        if seconds == 0.0 || rate == 0.0 {
            return Ok(());
        }
        let n = law.phases;
        let total = rate * seconds;
        let pieces = (total / piece_limit()).ceil().max(1.0);
        let x = total / pieces;
        for _ in 0..pieces as u64 {
            let mut term = self.probabilities.clone();
            let mut weight = (-x).exp();
            let mut summed = weight;
            let mut out: Vec<f64> = term.iter().map(|v| v * weight).collect();
            let mut k = 0u64;
            // Stop when the Poisson mass not yet summed cannot change the
            // summed mass in f64: past the mode the remaining weights are
            // bounded by the geometric series w·r/(1 − r), r = x/(k + 1).
            let omitted = |k: u64, weight: f64| {
                let r = x / (k + 1) as f64;
                if r < 1.0 { weight * r / (1.0 - r) } else { f64::INFINITY }
            };
            let mut tail = omitted(0, weight);
            while tail > f64::EPSILON * summed {
                k += 1;
                let mut next = vec![0.0; n];
                for i in 0..n {
                    let v = term[i];
                    if v == 0.0 {
                        continue;
                    }
                    for j in 0..n {
                        let p = law.hidden[i * n + j] / rate + if i == j { 1.0 } else { 0.0 };
                        next[j] += v * p;
                    }
                }
                term = next;
                weight *= x / k as f64;
                summed += weight;
                for (o, t) in out.iter_mut().zip(&term) {
                    *o += t * weight;
                }
                tail = omitted(k, weight);
            }
            self.truncation += tail;
            self.normalize(out, "an interval without an observable command event")?;
        }
        Ok(())
    }

    /// Observation y: p ← p D_y / normalizer.
    pub fn observe(&mut self, law: &ObservationLaw, observation: usize) -> Result<()> {
        let d = law.observed.get(observation).ok_or("unknown command observation")?;
        let next = Self::product(&self.probabilities, d, law.phases)?;
        self.normalize(next, "the observed command event")
    }

    /// A deterministic clock or atom with a nonnegative jump matrix K.
    pub fn jump(&mut self, law: &ObservationLaw, matrix: &[f64]) -> Result<()> {
        if matrix.len() != law.phases * law.phases || matrix.iter().any(|v| !(v.is_finite() && *v >= 0.0)) {
            return Err("invalid command clock jump".into());
        }
        let next = Self::product(&self.probabilities, matrix, law.phases)?;
        self.normalize(next, "the command clock atom")
    }

    fn product(p: &[f64], matrix: &[f64], n: usize) -> Result<Vec<f64>> {
        if p.len() != n {
            return Err("command belief dimension differs".into());
        }
        let mut out = vec![0.0; n];
        for i in 0..n {
            for j in 0..n {
                out[j] += p[i] * matrix[i * n + j];
            }
        }
        Ok(out)
    }

    /// The rate of observation y at the current belief, p D_y 1 (1/s).
    pub fn observation_rate(&self, law: &ObservationLaw, observation: usize) -> Result<f64> {
        let d = law.observed.get(observation).ok_or("unknown command observation")?;
        Ok(Self::product(&self.probabilities, d, law.phases)?.iter().sum())
    }
}

/// One candidate phase order with its prospective evidence: the summed
/// log score of matured samples it predicted before seeing them, and its
/// measured filter work per step (any consistent unit).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhaseCandidate {
    pub phases: usize,
    pub forward_log_score: f64,
    pub work: f64,
}

/// The order with the highest prospective log score among the candidates
/// whose work fits the available budget; equal scores keep the smaller
/// order. None when no candidate fits or none has a finite score.
pub fn select_order(candidates: &[PhaseCandidate], budget: f64) -> Option<PhaseCandidate> {
    candidates.iter().copied()
        .filter(|c| c.phases > 0 && c.forward_log_score.is_finite() && c.work.is_finite() && c.work <= budget)
        .fold(None, |best: Option<PhaseCandidate>, c| match best {
            Some(b) if b.forward_log_score > c.forward_log_score
                || (b.forward_log_score == c.forward_log_score && b.phases <= c.phases) => Some(b),
            _ => Some(c),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Erlang(2, μ) to an observed effect: phase 0 → 1 hidden at μ, phase 1
    /// observed at μ.
    fn erlang(mu: f64) -> ObservationLaw {
        ObservationLaw { phases: 2, hidden: vec![-mu, mu, 0.0, -mu], observed: vec![vec![0.0, 0.0, mu, 0.0]] }
    }

    /// Given no effect by t, P(phase 0) = e^{−μt} / (e^{−μt}(1 + μt)) and
    /// the normalizer is the survival e^{−μt}(1 + μt).
    #[test]
    fn silence_matches_the_erlang_posterior() {
        let (mu, t) = (3.0, 0.7);
        let law = erlang(mu);
        let mut belief = PhaseBelief::new(&law, vec![1.0, 0.0]).unwrap();
        belief.advance(&law, t).unwrap();
        assert!((belief.probabilities[0] - 1.0 / (1.0 + mu * t)).abs() < 1e-14);
        assert!((belief.log_likelihood - (-mu * t + (1.0 + mu * t).ln())).abs() < 1e-13);
        // The observed effect needs phase 1.
        belief.observe(&law, 0).unwrap();
        assert!((belief.probabilities[0] - 1.0).abs() < 1e-15);
        assert!(PhaseBelief::new(&law, vec![1.0, 0.0]).unwrap().observe(&law, 0).is_err());
    }

    /// §8: the filter of an observation sequence does not read the hidden
    /// phase. Two latent paths with the same observations — the hidden
    /// 0 → 1 transition early or late — yield the same belief, which only
    /// the observed times and the law determine.
    #[test]
    fn the_filter_does_not_read_the_hidden_phase() {
        let law = erlang(2.0);
        let run = |pieces: &[f64]| {
            let mut belief = PhaseBelief::new(&law, vec![1.0, 0.0]).unwrap();
            for piece in pieces {
                belief.advance(&law, *piece).unwrap();
            }
            belief
        };
        // The latent transition at 0.1 s or at 0.9 s is not an input; the
        // filter sees 1 s of silence either way, however it is sliced.
        let early = run(&[0.1, 0.9]);
        let late = run(&[0.9, 0.1]);
        let whole = run(&[1.0]);
        for (a, b) in early.probabilities.iter().zip(&whole.probabilities) {
            assert!((a - b).abs() < 1e-14);
        }
        for (a, b) in late.probabilities.iter().zip(&whole.probabilities) {
            assert!((a - b).abs() < 1e-14);
        }
        assert!((early.log_likelihood - whole.log_likelihood).abs() < 1e-13);
    }

    #[test]
    fn invalid_generators_are_refused() {
        let mut law = erlang(1.0);
        law.observed[0][2] = 0.5;
        assert!(law.validate().is_err());
    }

    /// A very long interval is split into pieces without losing the mass.
    #[test]
    fn long_intervals_do_not_underflow() {
        let law = erlang(1000.0);
        let mut belief = PhaseBelief::new(&law, vec![1.0, 0.0]).unwrap();
        belief.advance(&law, 2.0).unwrap();
        let (mu, t) = (1000.0f64, 2.0f64);
        assert!((belief.probabilities[0] - 1.0 / (1.0 + mu * t)).abs() < 1e-12);
        assert!((belief.log_likelihood - (-mu * t + (1.0 + mu * t).ln())).abs() < 1e-9);
    }

    #[test]
    fn order_selection_uses_score_within_budget() {
        let c = |phases, score, work| PhaseCandidate { phases, forward_log_score: score, work };
        let pick = select_order(&[c(1, -10.0, 1.0), c(2, -8.0, 2.0), c(4, -7.9, 9.0)], 5.0).unwrap();
        assert_eq!(pick.phases, 2);
        assert_eq!(select_order(&[c(3, -1.0, 1.0), c(2, -1.0, 1.0)], 5.0).unwrap().phases, 2);
        assert!(select_order(&[c(2, -1.0, 9.0)], 5.0).is_none());
    }
}
