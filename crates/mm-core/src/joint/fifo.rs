//! FIFO belief of the external queue ahead of one own order (final design
//! §3 FIFO, §4.1 orders).
//!
//! The Trader never observes the queue ahead A of its order: it holds a
//! normalized sparse probability belief π_A over lots, never its mean. Every
//! update below acts on the whole belief and keeps all of its mass (no tail
//! is pruned); the support grows only with the distinct values an update
//! creates.
//!
//! Units: lots of the instrument. A, V, D, B and Q are nonnegative integers.
//!
//! * Aggressive service V against the level (the effective active volume
//!   that reaches the price, from the conditional service law):
//!   A' = max(A − V, 0), own fill f = min(Q_rem, max(V − A, 0)).
//! * A non-trade decrease D of the displayed level with B lots visible
//!   behind the own order: the part D_a taken from ahead has support
//!   max(0, D − B) ≤ D_a ≤ min(A, D). Under declared conditional
//!   exchangeability of the removed lots P(D_a = k) = C(A,k)C(B,D−k)/C(A+B,D)
//!   (hypergeometric); the removal odds ω of ahead versus behind lots, when
//!   private evidence identified them (`QueueRemovalLaw::ahead_odds`),
//!   weights k by ω^k (Fisher noncentral hypergeometric), ω = 1 being the
//!   baseline. Cancellations act per order, not per independent lot; the
//!   exchangeability is the declared approximation.
//! * Additions behind the own order never change A.
//! * A new order (or an amend, which resets priority by exchange rule)
//!   starts from the belief of the external same-price queue at its real
//!   effect, which is the visible level at send carried through the in-flight
//!   interval by these same updates (`QueueBelief::level`), not the cut's
//!   depth as if it were the future depth. Fills of the old generation
//!   before the amend's effect stay with the old generation (the caller's
//!   ledger), the new generation starts from the reset belief.
//! * A private fill reported late updates the belief at its real match time
//!   (`QueueBelief::condition_on_fill`): only the head of the queue at that
//!   instant is inferred, and the caller replays the events after the match
//!   time on the posterior; the current belief is never cleared wholesale.
//!
//! First-lot probability of one conditional service episode:
//! T_k = Σ_a π_A(a) Pr(V ≥ a + k | A = a, z).
use crate::Result;
use serde::{Deserialize, Serialize};

/// A normalized sparse belief over the lots ahead. Invariants: strictly
/// increasing lots, every probability finite and positive, total 1 within
/// the rounding of its construction (renormalized at every update).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueBelief {
    support: Vec<(u64, f64)>,
}

/// One outcome of a service update: the own fill f, its probability, and
/// the belief of the queue ahead after it (the point 0 when f > 0).
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceOutcome {
    pub fill: u64,
    pub probability: f64,
    pub ahead: QueueBelief,
}

impl QueueBelief {
    /// A belief known exactly (the visible level when nothing can be ahead
    /// of it but those lots, e.g. an order joining an observed level at its
    /// effect with no event in between).
    pub fn point(lots: u64) -> Self {
        Self { support: vec![(lots, 1.0)] }
    }

    /// Normalize nonnegative masses; duplicate lots are merged. Errors when
    /// a mass is not finite or negative, or when no mass is positive.
    pub fn from_masses(masses: impl IntoIterator<Item = (u64, f64)>) -> Result<Self> {
        let mut support: Vec<(u64, f64)> = Vec::new();
        for (lots, mass) in masses {
            if !mass.is_finite() || mass < 0.0 {
                return Err("queue belief mass is not a finite nonnegative number".into());
            }
            if mass > 0.0 {
                support.push((lots, mass));
            }
        }
        support.sort_unstable_by_key(|(lots, _)| *lots);
        let mut merged: Vec<(u64, f64)> = Vec::with_capacity(support.len());
        for (lots, mass) in support {
            match merged.last_mut() {
                Some((last, total)) if *last == lots => *total += mass,
                _ => merged.push((lots, mass)),
            }
        }
        let total: f64 = merged.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("queue belief has no positive finite mass".into());
        }
        for (_, mass) in &mut merged {
            *mass /= total;
        }
        Ok(Self { support: merged })
    }

    pub fn support(&self) -> &[(u64, f64)] {
        &self.support
    }

    pub fn validate(&self) -> Result<()> {
        let total: f64 = self.support.iter().map(|(_, p)| p).sum();
        if self.support.is_empty()
            || self.support.iter().any(|(_, p)| !(p.is_finite() && *p > 0.0))
            || self.support.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || (total - 1.0).abs() > 4.0 * f64::EPSILON * self.support.len() as f64
        {
            return Err("queue belief is not a normalized sparse distribution".into());
        }
        Ok(())
    }

    /// E[A], a diagnostic only: no update or prediction reads it.
    pub fn mean(&self) -> f64 {
        self.support.iter().map(|(lots, p)| *lots as f64 * p).sum()
    }

    pub fn largest(&self) -> u64 {
        self.support.last().map_or(0, |(lots, _)| *lots)
    }

    /// T_k = Σ_a π(a) Pr(V ≥ a + k) for the k-th own lot (k ≥ 1) of one
    /// service episode, `tail(n)` = Pr(V ≥ n) of the conditional service law.
    pub fn lot_probability(&self, k: u64, tail: impl Fn(u64) -> f64) -> Result<f64> {
        if k == 0 {
            return Err("own lots are counted from 1".into());
        }
        let mut total = 0.0;
        for (lots, p) in &self.support {
            let n = lots.checked_add(k).ok_or("queue position overflow")?;
            let q = tail(n);
            if !(q.is_finite() && (0.0..=1.0).contains(&q)) {
                return Err("service tail is not a probability".into());
            }
            total += p * q;
        }
        Ok(total)
    }

    /// The joint law of the own fill and the queue ahead after one service
    /// episode of law `service` (pairs (V, probability), normalized over
    /// its own support) against an order with `remaining` lots.
    pub fn serve(&self, service: &[(u64, f64)], remaining: u64) -> Result<Vec<ServiceOutcome>> {
        let law = Self::from_masses(service.iter().copied())?;
        let mut filled: std::collections::BTreeMap<u64, f64> = std::collections::BTreeMap::new();
        let mut unfilled: Vec<(u64, f64)> = Vec::new();
        for (a, pa) in &self.support {
            for (v, pv) in &law.support {
                let mass = pa * pv;
                let fill = v.saturating_sub(*a).min(remaining);
                if fill > 0 {
                    *filled.entry(fill).or_insert(0.0) += mass;
                } else {
                    unfilled.push((a.saturating_sub(*v), mass));
                }
            }
        }
        let mut out = Vec::with_capacity(filled.len() + 1);
        let unfilled_mass: f64 = unfilled.iter().map(|(_, m)| m).sum();
        if unfilled_mass > 0.0 {
            out.push(ServiceOutcome { fill: 0, probability: unfilled_mass, ahead: Self::from_masses(unfilled)? });
        }
        for (fill, probability) in filled {
            out.push(ServiceOutcome { fill, probability, ahead: Self::point(0) });
        }
        Ok(out)
    }

    /// A non-trade decrease of `decrease` lots at the level with `behind`
    /// lots visible behind the own order; `odds` is the removal odds ω of a
    /// lot ahead relative to one behind (1 under exchangeability). Errors if
    /// the decrease exceeds every supported A + B (the belief does not
    /// support the observation: the caller must check its facts).
    pub fn remove(&self, decrease: u64, behind: u64, odds: f64) -> Result<Self> {
        if !(odds.is_finite() && odds > 0.0) {
            return Err("queue removal odds must be finite and positive".into());
        }
        let mut masses = Vec::new();
        for (a, pa) in &self.support {
            let (a, pa) = (*a, *pa);
            let Some(total) = a.checked_add(behind) else {
                return Err("queue level overflow".into());
            };
            if decrease > total {
                continue;
            }
            let low = decrease.saturating_sub(behind);
            let high = a.min(decrease);
            // ln of C(A,k) C(B,D−k) ω^k, normalized over its own support.
            let terms: Vec<(u64, f64)> = (low..=high)
                .map(|k| (k, ln_choose(a, k) + ln_choose(behind, decrease - k) + k as f64 * odds.ln()))
                .collect();
            let top = terms.iter().map(|(_, l)| *l).fold(f64::NEG_INFINITY, f64::max);
            let normalizer: f64 = terms.iter().map(|(_, l)| (l - top).exp()).sum();
            for (k, l) in terms {
                masses.push((a - k, pa * (l - top).exp() / normalizer));
            }
        }
        if masses.is_empty() {
            return Err("the queue belief does not support the observed decrease".into());
        }
        Self::from_masses(masses)
    }

    /// The belief of the external queue at a new order's (or reset amend's)
    /// effect: the visible same-price level at send, carried through the
    /// in-flight interval by `evolve` (service and removal updates on the
    /// level itself, nothing behind an order that does not exist yet).
    pub fn level(visible_at_send: u64, evolve: impl FnOnce(Self) -> Result<Self>) -> Result<Self> {
        let belief = evolve(Self::point(visible_at_send))?;
        belief.validate()?;
        Ok(belief)
    }

    /// The posterior at the real match time of a private fill of `fill`
    /// lots (f > 0) from one service episode of law `service` against an
    /// order with `remaining` lots: π(a | f) ∝ π(a) Pr(min(Q, max(V − a, 0)) = f).
    /// The queue ahead after the match is 0 on that posterior; the returned
    /// value is the posterior of A just before the match, for the caller's
    /// attribution, together with the likelihood of the fill. Errors when
    /// the fill has zero probability (the model does not support it).
    pub fn condition_on_fill(&self, service: &[(u64, f64)], remaining: u64, fill: u64) -> Result<(Self, f64)> {
        if fill == 0 || fill > remaining {
            return Err("a private fill must be positive and at most the remaining lots".into());
        }
        let law = Self::from_masses(service.iter().copied())?;
        let mut posterior = Vec::new();
        let mut likelihood = 0.0;
        for (a, pa) in &self.support {
            let p: f64 = law.support.iter()
                .filter(|(v, _)| v.saturating_sub(*a).min(remaining) == fill)
                .map(|(_, pv)| pv)
                .sum();
            if p > 0.0 {
                posterior.push((*a, pa * p));
                likelihood += pa * p;
            }
        }
        if !(likelihood > 0.0) {
            return Err("the private fill has zero probability under the queue belief".into());
        }
        Ok((Self::from_masses(posterior)?, likelihood))
    }
}

/// ln C(n, k) by lgamma; exact for the small arguments where it matters up
/// to the rounding of lgamma.
fn ln_choose(n: u64, k: u64) -> f64 {
    if k > n {
        return f64::NEG_INFINITY;
    }
    if k == 0 || k == n {
        return 0.0;
    }
    let (n, k) = (n as f64, k as f64);
    libm::lgamma(n + 1.0) - libm::lgamma(k + 1.0) - libm::lgamma(n - k + 1.0)
}

/// Pr(V ≥ n) for V ~ Poisson(mean), summed from the complementary side
/// with the recurrence of the probabilities (no tail is dropped).
pub fn poisson_tail(mean: f64, n: u64) -> f64 {
    if n == 0 {
        return 1.0;
    }
    let mut term = (-mean).exp();
    let mut below = term;
    for j in 1..n {
        term *= mean / j as f64;
        below += term;
    }
    (1.0 - below).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §8: a queue ahead of 0 or 20 lots with probability ½ each, Poisson(5)
    /// service: the first lot fills with probability ½(1 − e⁻⁵) + ½P(V ≥ 21)
    /// ≈ .4966, not the .0137 of the mean queue 10.
    #[test]
    fn mixed_queue_first_lot_is_not_the_mean_queue() {
        let belief = QueueBelief::from_masses([(0, 0.5), (20, 0.5)]).unwrap();
        let mixed = belief.lot_probability(1, |n| poisson_tail(5.0, n)).unwrap();
        let exact = 0.5 * (1.0 - (-5.0f64).exp()) + 0.5 * poisson_tail(5.0, 21);
        assert!((mixed - exact).abs() < 1e-15);
        assert!((mixed - 0.4966).abs() < 5e-5, "{mixed}");
        let mean = QueueBelief::point(belief.mean() as u64).lot_probability(1, |n| poisson_tail(5.0, n)).unwrap();
        assert!((mean - 0.0137).abs() < 5e-5, "{mean}");
    }

    #[test]
    fn service_splits_fill_and_queue() {
        let belief = QueueBelief::from_masses([(1, 0.5), (3, 0.5)]).unwrap();
        // V = 2 with certainty against 2 own lots.
        let out = belief.serve(&[(2, 1.0)], 2).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].fill, 0);
        assert_eq!(out[0].ahead.support(), &[(1, 1.0)]);
        assert_eq!(out[1].fill, 1);
        assert_eq!(out[1].ahead, QueueBelief::point(0));
        assert!((out[0].probability - 0.5).abs() < 1e-15 && (out[1].probability - 0.5).abs() < 1e-15);
    }

    /// Hypergeometric baseline with A = 2, B = 1, D = 2: D_a ∈ {1, 2} with
    /// C(2,1)C(1,1)/C(3,2) = 2/3 and C(2,2)C(1,0)/C(3,2) = 1/3.
    #[test]
    fn removal_follows_the_hypergeometric_support() {
        let out = QueueBelief::point(2).remove(2, 1, 1.0).unwrap();
        let support = out.support();
        assert_eq!(support.len(), 2);
        assert_eq!(support[0].0, 0);
        assert!((support[0].1 - 1.0 / 3.0).abs() < 1e-14);
        assert_eq!(support[1].0, 1);
        assert!((support[1].1 - 2.0 / 3.0).abs() < 1e-14);
        // Nothing behind: the whole decrease is ahead.
        assert_eq!(QueueBelief::point(5).remove(3, 0, 1.0).unwrap(), QueueBelief::point(2));
        // More than the level cannot be removed.
        assert!(QueueBelief::point(1).remove(3, 1, 1.0).is_err());
    }

    /// A late private fill conditions the queue at its match time: with A
    /// ∈ {0, 4} and V ∈ {1, 5}, a fill of 1 lot of 1 has likelihood
    /// ½·1 + ½·½ and posterior A = 0 with 2/3.
    #[test]
    fn a_late_fill_conditions_at_its_match_time() {
        let belief = QueueBelief::from_masses([(0, 0.5), (4, 0.5)]).unwrap();
        let (posterior, likelihood) = belief.condition_on_fill(&[(1, 0.5), (5, 0.5)], 1, 1).unwrap();
        assert!((likelihood - 0.75).abs() < 1e-15);
        assert!((posterior.support()[0].1 - 2.0 / 3.0).abs() < 1e-15);
        assert!(belief.condition_on_fill(&[(0, 1.0)], 1, 1).is_err());
    }

    /// A new order's start: the level seen at send, served by one lot in
    /// flight with probability ½, is ahead of it at effect.
    #[test]
    fn a_new_order_starts_from_the_evolved_level() {
        let start = QueueBelief::level(3, |level| {
            let outcomes = level.serve(&[(0, 0.5), (1, 0.5)], 0)?;
            QueueBelief::from_masses(outcomes.into_iter().flat_map(|o| {
                let p = o.probability;
                o.ahead.support.into_iter().map(move |(lots, q)| (lots, p * q))
            }))
        }).unwrap();
        assert_eq!(start.support(), &[(2, 0.5), (3, 0.5)]);
    }
}
