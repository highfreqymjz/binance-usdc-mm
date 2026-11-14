//! Finite-horizon reference solution for passive quoting decisions.
//!
//! A small market solved exactly by backward induction over time:
//! - state `(t, q)`: step `t = 0..T` and inventory `q` in `[-Q, Q]` lots;
//! - action: quote a bid and/or an ask at `half_spread` ticks from the mid
//!   (a side is illegal when its fill would breach `Q`);
//! - each step, a market sell arrives with probability `p_sell` (filling a
//!   quoted bid) and a market buy with `p_buy`; the mid then moves jointly
//!   with that flow: after a lone sell it falls one tick with probability
//!   `adverse`, after a lone buy it rises with `adverse`; with no arrival it
//!   moves one step either way with probability `volatility / 2`; a step
//!   is `move_ticks` ticks (1 in the textbook case; a calibrated model sets
//!   it to the mean size of a nonzero mid move);
//! - reward, marked to the mid in tick*lot units: `half_spread - maker_fee`
//!   per filled lot plus `q' * dmid * move_ticks` on the post-fill
//!   inventory `q'`;
//! - terminal value `V_T(q) = -|q| * (exit_half_spread + taker_fee)`.
//!
//! `V_t(q) = max_a sum_o P(o) [r(q, a, o) + V_{t+1}(q')]`, `t = T-1 .. 0`.
//! Action values `Q_t(q, a)` come from the same table, so the regret
//! `V_t(q) - Q_t(q, a)` is nonnegative and zero for the optimal action, and
//! a policy's regret `V_0(0) - V^pi_0(0)` uses the exact value of that
//! policy computed the same way.
//!
//! Information structure: the solver and every policy evaluated here see the
//! same state `(t, q)` and nothing else. Inside the simulator, `reference`
//! calibrates this model on a scenario's own paths, runs the optimal
//! policy as a strategy that sees only the review clock and its delivered
//! position, and reports each baseline's regret in the calibrated model
//! next to the simulated paired comparison.

use mm_core::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotingModel {
    pub steps: usize,
    pub max_inventory: i64,
    pub half_spread: f64,
    pub exit_half_spread: f64,
    pub maker_fee: f64,
    pub taker_fee: f64,
    pub p_sell: f64,
    pub p_buy: f64,
    pub adverse: f64,
    pub volatility: f64,
    /// Ticks per mid step.
    pub move_ticks: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Quote {
    pub bid: bool,
    pub ask: bool,
}

pub const ACTIONS: [Quote; 4] = [
    Quote {
        bid: false,
        ask: false,
    },
    Quote {
        bid: true,
        ask: false,
    },
    Quote {
        bid: false,
        ask: true,
    },
    Quote {
        bid: true,
        ask: true,
    },
];

/// One joint outcome of a step: probability, sell arrived, buy arrived, dmid.
type Outcome = (f64, bool, bool, i64);

impl QuotingModel {
    pub fn validate(&self) -> Result<()> {
        let probs = [self.p_sell, self.p_buy, self.adverse, self.volatility];
        if self.steps == 0
            || self.max_inventory <= 0
            || probs.iter().any(|p| !(0.0..=1.0).contains(p))
            || [
                self.half_spread,
                self.exit_half_spread,
                self.taker_fee,
                self.move_ticks,
            ]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
            || !self.maker_fee.is_finite()
        {
            return Err("invalid quoting model".into());
        }
        Ok(())
    }

    /// The joint law of one step's flow and mid move; sums to one.
    pub fn outcomes(&self) -> Vec<Outcome> {
        let (s, b) = (self.p_sell, self.p_buy);
        let mut out = Vec::new();
        // Both arrive: no net information, mid unchanged.
        out.push((s * b, true, true, 0));
        // Lone sell.
        let ls = s * (1.0 - b);
        out.push((ls * self.adverse, true, false, -1));
        out.push((ls * (1.0 - self.adverse), true, false, 0));
        let lb = b * (1.0 - s);
        out.push((lb * self.adverse, false, true, 1));
        out.push((lb * (1.0 - self.adverse), false, true, 0));
        let none = (1.0 - s) * (1.0 - b);
        out.push((none * self.volatility / 2.0, false, false, 1));
        out.push((none * self.volatility / 2.0, false, false, -1));
        out.push((none * (1.0 - self.volatility), false, false, 0));
        out.retain(|o| o.0 > 0.0);
        out
    }

    pub fn legal(&self, q: i64, a: Quote) -> bool {
        (!a.bid || q < self.max_inventory) && (!a.ask || q > -self.max_inventory)
    }

    fn index(&self, q: i64) -> usize {
        (q + self.max_inventory) as usize
    }

    fn terminal(&self, q: i64) -> f64 {
        -(q.abs() as f64) * (self.exit_half_spread + self.taker_fee)
    }

    /// Expected reward plus continuation for (q, a) given next values.
    fn action_value(&self, q: i64, a: Quote, next: &[f64], law: &[Outcome]) -> f64 {
        let mut v = 0.0;
        for &(p, sell, buy, dmid) in law {
            let bought = i64::from(a.bid && sell);
            let sold = i64::from(a.ask && buy);
            let q2 = q + bought - sold;
            let fills = (bought + sold) as f64;
            let r =
                fills * (self.half_spread - self.maker_fee) + (q2 * dmid) as f64 * self.move_ticks;
            v += p * (r + next[self.index(q2)]);
        }
        v
    }

    pub fn solve(&self) -> Result<Solution> {
        self.validate()?;
        let law = self.outcomes();
        let width = (2 * self.max_inventory + 1) as usize;
        let mut values = vec![vec![0.0; width]; self.steps + 1];
        let mut actions = vec![vec![ACTIONS[0]; width]; self.steps];
        for q in -self.max_inventory..=self.max_inventory {
            values[self.steps][self.index(q)] = self.terminal(q);
        }
        for t in (0..self.steps).rev() {
            for q in -self.max_inventory..=self.max_inventory {
                let mut best = (f64::NEG_INFINITY, ACTIONS[0]);
                for a in ACTIONS {
                    if !self.legal(q, a) {
                        continue;
                    }
                    let v = self.action_value(q, a, &values[t + 1], &law);
                    if v > best.0 + 1e-12 {
                        best = (v, a);
                    }
                }
                values[t][self.index(q)] = best.0;
                actions[t][self.index(q)] = best.1;
            }
        }
        Ok(Solution {
            model: self.clone(),
            values,
            actions,
        })
    }

    /// Exact value of a policy `(t, q) -> Quote` by the same recursion.
    pub fn evaluate(&self, policy: &dyn Fn(usize, i64) -> Quote) -> Result<Vec<Vec<f64>>> {
        self.validate()?;
        let law = self.outcomes();
        let width = (2 * self.max_inventory + 1) as usize;
        let mut values = vec![vec![0.0; width]; self.steps + 1];
        for q in -self.max_inventory..=self.max_inventory {
            values[self.steps][self.index(q)] = self.terminal(q);
        }
        for t in (0..self.steps).rev() {
            for q in -self.max_inventory..=self.max_inventory {
                let a = policy(t, q);
                if !self.legal(q, a) {
                    return Err("policy chose an illegal quote".into());
                }
                values[t][self.index(q)] = self.action_value(q, a, &values[t + 1], &law);
            }
        }
        Ok(values)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Solution {
    pub model: QuotingModel,
    /// values[t][q + Q]
    pub values: Vec<Vec<f64>>,
    pub actions: Vec<Vec<Quote>>,
}

impl Solution {
    pub fn value(&self, t: usize, q: i64) -> f64 {
        self.values[t][self.model.index(q)]
    }
    pub fn action(&self, t: usize, q: i64) -> Quote {
        self.actions[t][self.model.index(q)]
    }
    /// Q_t(q, a) from the solved continuation V_{t+1}.
    pub fn action_value(&self, t: usize, q: i64, a: Quote) -> Result<f64> {
        if t >= self.model.steps || !self.model.legal(q, a) {
            return Err("action value outside the model".into());
        }
        Ok(self
            .model
            .action_value(q, a, &self.values[t + 1], &self.model.outcomes()))
    }
    /// V_t(q) - Q_t(q, a) >= 0.
    pub fn regret(&self, t: usize, q: i64, a: Quote) -> Result<f64> {
        Ok(self.value(t, q) - self.action_value(t, q, a)?)
    }
    /// V_0(0) - V^pi_0(0) >= 0.
    pub fn policy_regret(&self, policy: &dyn Fn(usize, i64) -> Quote) -> Result<f64> {
        let v = self.model.evaluate(policy)?;
        Ok(self.value(0, 0) - v[0][self.model.index(0)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::summarize;
    use mm_core::joint::numeric::Random;

    fn model(adverse: f64) -> QuotingModel {
        QuotingModel {
            steps: 50,
            max_inventory: 4,
            half_spread: 0.5,
            exit_half_spread: 0.5,
            maker_fee: 0.0,
            taker_fee: 0.4,
            p_sell: 0.2,
            p_buy: 0.2,
            adverse,
            volatility: 0.1,
            move_ticks: 1.0,
        }
    }

    fn always(_: usize, q: i64) -> Quote {
        Quote {
            bid: q < 4,
            ask: q > -4,
        }
    }

    #[test]
    fn the_outcome_law_is_normalized() {
        let total: f64 = model(0.3).outcomes().iter().map(|o| o.0).sum();
        assert!((total - 1.0).abs() < 1e-12);
    }

    #[test]
    fn regret_is_nonnegative_and_zero_at_the_optimum() {
        let s = model(0.4).solve().unwrap();
        for t in 0..s.model.steps {
            for q in -4..=4 {
                assert!(s.regret(t, q, s.action(t, q)).unwrap().abs() < 1e-12);
                for a in ACTIONS {
                    if s.model.legal(q, a) {
                        assert!(s.regret(t, q, a).unwrap() >= -1e-12);
                    }
                }
            }
        }
        assert!(s.policy_regret(&always).unwrap() >= -1e-12);
        let optimal = |t: usize, q: i64| s.action(t, q);
        assert!(s.policy_regret(&optimal).unwrap().abs() < 1e-12);
    }

    /// Without adverse selection quoting both sides earns the half spread:
    /// the value is positive and the optimum quotes both sides when flat.
    #[test]
    fn spread_capture_is_valued_and_used() {
        let s = model(0.0).solve().unwrap();
        assert!(s.value(0, 0) > 1.0, "{}", s.value(0, 0));
        assert_eq!(
            s.action(0, 0),
            Quote {
                bid: true,
                ask: true
            }
        );
        // Near the end, holding inventory costs the exit: the optimum
        // quotes only the reducing side.
        assert_eq!(
            s.action(49, 2),
            Quote {
                bid: false,
                ask: true
            }
        );
    }

    /// Strong adverse selection makes quoting a loss: the optimum stops,
    /// and always quoting has strictly positive regret.
    #[test]
    fn adverse_selection_changes_the_decision() {
        let s = model(0.9).solve().unwrap();
        assert_eq!(
            s.action(0, 0),
            Quote {
                bid: false,
                ask: false
            }
        );
        assert!(s.value(0, 0).abs() < 1e-12);
        assert!(s.policy_regret(&always).unwrap() > 1.0);
    }

    /// Monte Carlo of the model reproduces the exact policy value.
    #[test]
    fn policy_value_matches_simulation() {
        let m = model(0.4);
        let exact = m.evaluate(&always).unwrap()[0][m.index(0)];
        let law = m.outcomes();
        let weights: Vec<f64> = law.iter().map(|o| o.0).collect();
        let mut rng = Random::new(3);
        let n = 40_000;
        let mut xs = Vec::with_capacity(n);
        for _ in 0..n {
            let mut q = 0i64;
            let mut w = 0.0;
            for t in 0..m.steps {
                let a = always(t, q);
                let (_, sell, buy, dmid) = law[rng.categorical(&weights).unwrap()];
                let bought = i64::from(a.bid && sell);
                let sold = i64::from(a.ask && buy);
                q += bought - sold;
                w += (bought + sold) as f64 * (m.half_spread - m.maker_fee)
                    + (q * dmid) as f64 * m.move_ticks;
            }
            w += m.terminal(q);
            xs.push(w);
        }
        let s = summarize(&xs).unwrap();
        let se = s.standard_error.unwrap();
        assert!(
            (s.mean - exact).abs() < 4.0 * se,
            "{} vs {exact} (se {se})",
            s.mean
        );
    }
}
