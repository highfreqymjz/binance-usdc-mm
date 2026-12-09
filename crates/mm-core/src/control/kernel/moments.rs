//! Conditional fill economics T/C on the counting extension of the one
//! joint generator (final design §5.4; #407 A1).
//!
//! The rows are built with a `Counting` extension: the counted fills of one
//! target generation are part of the responsibility class, capped at the
//! largest level a consumer reads, and frozen once the generation ends.
//! For each level k the consumer needs,
//!
//!   g_k(s) = E[1{F ≥ k}],  w_k(s) = E[ΔX · 1{F ≥ k}]  (ΔX in ticks),
//!
//!   g'_k = L g_k,  w'_k = L w_k + L¹ g_k,  g_k(0) = 1{F ≥ k},  w_k(0) = 0,
//!
//! L¹ the rate-weighted X increments of the real marks (`JointRows::tilt`,
//! real self-loops on its diagonal; the generator has no virtual jumps, so
//! none carries a price change). T_k = g_k and C_k = w_k at the start law.
//!
//! Uniformization with Λ ≥ max departure, P = I + L/Λ (stochastic), and
//! the block step g_{n+1} = P g_n, w_{n+1} = P w_n + (L¹/Λ) g_n gives
//! (g, w)(s) = Σ_n Pr(N = n)(g_n, w_n), N ~ Poisson(Λs), with the stable
//! weights and tails of `value::PoissonTails` (the same primitive as the
//! value propagation). The block system is not a stochastic generator, so
//! the span tail of the value does not apply: with c = ‖L¹/Λ‖_∞ the
//! increments grow at most linearly, ‖w_n‖ ≤ ‖w_m‖ + (n − m)c‖g_0‖, and the
//! remainder after the terms below m is bounded by
//!
//!   ‖Σ_{n≥m} p_n g_n‖ ≤ Pr(N ≥ m)‖g_0‖,
//!   ‖Σ_{n≥m} p_n w_n‖ ≤ Pr(N ≥ m)‖w_m‖ + c‖g_0‖ E[(N − m)₊].
//!
//! The probability and signed-moment errors are kept and checked apart.
//! A row that is not built, or that reaches one, has no moment. Only the
//! requested levels are computed (no full table).

use super::generator::{Counting, JointRows, Representatives, RowStatus};
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items};
use crate::control::value::{PoissonTails, poisson_pmf};

const EPS: f64 = f64::EPSILON;

/// T_k and C_k per row for the requested levels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CountMoments {
    pub levels: Vec<u64>,
    pub available: Vec<bool>,
    /// g_k(s) per level, per row: P(F ≥ k).
    pub probability: Vec<Vec<f64>>,
    /// w_k(s) per level, per row: E[ΔX · 1{F ≥ k}] in ticks.
    pub price: Vec<Vec<f64>>,
    /// Sup-norm error bound of every `probability` entry.
    pub probability_error: f64,
    /// Sup-norm error bound of every `price` entry (ticks).
    pub price_error: f64,
}

impl CountMoments {
    /// (T_k, C_k) of each level under a start law over rows.
    pub(crate) fn at(&self, start: &[(usize, f64)]) -> Result<Vec<(f64, f64)>> {
        let total: f64 = start.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0)
            || start.iter().any(|&(row, mass)| row >= self.available.len() || !self.available[row] || !(mass >= 0.0))
        {
            return Err("Unknown: a T/C start state has no counted moment".into());
        }
        Ok((0..self.levels.len()).map(|k| {
            let read = |table: &[Vec<f64>]| start.iter().map(|&(row, mass)| mass / total * table[k][row]).sum::<f64>();
            (read(&self.probability), read(&self.price))
        }).collect())
    }
}

/// Rows with a value: built, and reaching only such rows.
fn closed_available(rows: &JointRows) -> Vec<bool> {
    let n = rows.len();
    let mut available: Vec<bool> = rows.status.iter().map(|status| *status == RowStatus::Built).collect();
    loop {
        let mut changed = false;
        for i in 0..n {
            if available[i] && rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j]) {
                available[i] = false;
                changed = true;
            }
        }
        if !changed {
            return available;
        }
    }
}

/// T/C of `levels` over `seconds` (module doc), to the probability and
/// price (ticks) budgets.
pub(crate) fn count_moments(
    representatives: &Representatives, rows: &JointRows, counting: Counting, levels: &[u64], seconds: f64,
    probability_budget: f64, price_budget: f64, work: &mut dyn SolverWork,
) -> Result<CountMoments> {
    rows.validate()?;
    let n = rows.len();
    let tilt = rows.tilt.as_ref().ok_or("T/C rows were built without a counting extension")?;
    if representatives.leaves.len() != n || counting.side > 1 || levels.is_empty()
        || levels.iter().any(|&k| k == 0 || k > counting.cap) || levels.windows(2).any(|pair| pair[0] >= pair[1])
        || !(seconds.is_finite() && seconds >= 0.0)
        || !(probability_budget.is_finite() && probability_budget > 0.0)
        || !(price_budget.is_finite() && price_budget > 0.0)
    {
        return Err("invalid T/C request".into());
    }
    if tilt.value.iter().chain(&tilt.diagonal).any(|value| !value.is_finite()) {
        return Err("T/C tilt is not finite".into());
    }
    let available = closed_available(rows);
    let columns = levels.len();
    reserve_solver_items::<f64>(work, n.checked_mul(columns).and_then(|size| size.checked_mul(6)).ok_or("T/C size overflow")?)?;
    let start: Vec<Vec<f64>> = levels.iter().map(|&k| (0..n).map(|i| {
        f64::from(u8::from(available[i] && representatives.leaves[i].class.counted[counting.side] >= k))
    }).collect()).collect();
    // (L¹ v)_i over the available rows, with its rounding bound.
    let tilted = |vector: &[f64], out: &mut [f64]| -> f64 {
        let mut rounding = 0.0_f64;
        for i in 0..n {
            if !available[i] {
                out[i] = 0.0;
                continue;
            }
            let mut sum = tilt.diagonal[i] * vector[i];
            let mut magnitude = sum.abs();
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                let term = tilt.value[entry] * vector[rows.column[entry]];
                sum += term;
                magnitude += term.abs();
            }
            out[i] = sum;
            rounding = rounding.max((rows.row_start[i + 1] - rows.row_start[i] + 2) as f64 * EPS * magnitude);
        }
        rounding
    };
    let tilt_norm = (0..n).filter(|&i| available[i]).map(|i| {
        tilt.diagonal[i].abs() + tilt.value[rows.row_start[i]..rows.row_start[i + 1]].iter().map(|v| v.abs()).sum::<f64>()
    }).fold(0.0, f64::max);
    let lambda = (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0, f64::max);
    let mut probability = start.clone();
    let mut price = vec![vec![0.0; n]; columns];
    if lambda == 0.0 || seconds == 0.0 {
        // No departure: g stays, w(s) = s L¹ g₀ (real self-loop increments).
        let mut rounding = 0.0_f64;
        for k in 0..columns {
            rounding = rounding.max(tilted(&start[k], &mut price[k]));
            price[k].iter_mut().for_each(|w| *w *= seconds);
        }
        return Ok(CountMoments {
            levels: levels.to_vec(), available, probability, price,
            probability_error: 0.0,
            price_error: seconds * (rounding + EPS * tilt_norm) * (1.0 + 4.0 * EPS),
        });
    }
    let x = lambda * seconds;
    let c = tilt_norm / lambda;
    let mut tails = PoissonTails::new(x)?;
    let mut g = start.clone();
    let mut w = vec![vec![0.0_f64; n]; columns];
    let mut scratch = vec![0.0; n];
    probability.iter_mut().for_each(|column| column.iter_mut().for_each(|v| *v = 0.0));
    // Rounding: E_g(n), E_w(n) sup bounds on the iterates' errors, and
    // the accumulated sums' rounding.
    let (mut iterate_g, mut iterate_w) = (0.0_f64, 0.0_f64);
    let (mut sum_g, mut sum_w) = (0.0_f64, 0.0_f64);
    let row_len = (0..n).map(|i| rows.row_start[i + 1] - rows.row_start[i]).max().unwrap_or(0) as f64;
    let mut m = 0u64;
    loop {
        let tail = tails.advance()?;
        let (p, p_relative) = poisson_pmf(m, x);
        // Pr(N ≥ m) = Pr(N > m) + p_m.
        let at_least = tail.survival + tail.survival_error + p * (1.0 + p_relative);
        let w_norm = w.iter().flat_map(|column| column.iter()).fold(0.0_f64, |most, v| most.max(v.abs()));
        let g_tail = at_least;
        let w_tail = at_least * w_norm + c * tail.m1_upper();
        let g_error = (g_tail + sum_g) * (1.0 + 4.0 * EPS);
        let w_error = (w_tail + sum_w) * (1.0 + 4.0 * EPS);
        if g_error <= probability_budget && w_error <= price_budget {
            return Ok(CountMoments {
                levels: levels.to_vec(), available, probability, price,
                probability_error: g_error, price_error: w_error,
            });
        }
        // The accumulated rounding alone exceeds a budget: more terms only
        // add to it.
        if sum_g * (1.0 + 4.0 * EPS) > probability_budget || sum_w * (1.0 + 4.0 * EPS) > price_budget {
            return Err("Unknown: T/C did not meet its numerical resolution".into());
        }
        work.charge((rows.column.len() + n).saturating_mul(2 * columns))?;
        for k in 0..columns {
            for i in 0..n {
                probability[k][i] += p * g[k][i];
                price[k][i] += p * w[k][i];
            }
        }
        sum_g += p * (iterate_g + p_relative + 2.0 * EPS);
        sum_w += p * (iterate_w + (p_relative + 2.0 * EPS) * w_norm);
        // Block step: w ← P w + (L¹/Λ) g, then g ← P g.
        let mut step_g = 0.0_f64;
        let mut step_w = 0.0_f64;
        for k in 0..columns {
            step_w = step_w.max(tilted(&g[k], &mut scratch) / lambda);
            let mut next_w = vec![0.0; n];
            let mut next_g = vec![0.0; n];
            for i in (0..n).filter(|&i| available[i]) {
                let keep = 1.0 + rows.diagonal[i] / lambda;
                let (mut sum_w_i, mut sum_g_i) = (keep * w[k][i], keep * g[k][i]);
                let (mut magnitude_w, mut magnitude_g) = (sum_w_i.abs(), sum_g_i.abs());
                for entry in rows.row_start[i]..rows.row_start[i + 1] {
                    let weight = rows.rate[entry] / lambda;
                    let j = rows.column[entry];
                    sum_w_i += weight * w[k][j];
                    sum_g_i += weight * g[k][j];
                    magnitude_w += (weight * w[k][j]).abs();
                    magnitude_g += (weight * g[k][j]).abs();
                }
                next_w[i] = sum_w_i + scratch[i] / lambda;
                next_g[i] = sum_g_i;
                step_w = step_w.max((row_len + 3.0) * EPS * (magnitude_w + scratch[i].abs() / lambda));
                step_g = step_g.max((row_len + 2.0) * EPS * magnitude_g);
            }
            w[k] = next_w;
            g[k] = next_g;
        }
        // P is non-expansive; L¹/Λ multiplies a g error by at most c.
        iterate_w = iterate_w + c * iterate_g + step_w;
        iterate_g += step_g;
        m = m.checked_add(1).ok_or("T/C iteration overflow")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::generator::tests::{Law, Wait, base, constraints, economics, execution, mark, self_loop_chain};
    use super::super::generator::{PredictedEvent, build_rows};
    use super::super::joint_fill::{self, Change, tests::test_contract};
    use crate::joint::control::OrderKey;

    /// L = [−λ, λ; 0, 0] with the fill moving X by `jump` ticks:
    /// T_1(s) = 1 − e^{−λs} exactly, C_1(s) = jump·T_1(s).
    fn fill_chain(lambda: f64, jump: i64, seconds: f64) -> (f64, f64, CountMoments) {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut start = base();
        start.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            let mut changes = execution(0, 100, 1).to_vec();
            changes.push(Change::EconomicBbo(Some([100 + jump, 101 + jump])));
            vec![PredictedEvent { rate: lambda, marks: vec![mark(1.0, changes, true)] }]
        } else {
            Vec::new()
        })));
        let counting = Counting { side: 0, generation: key, cap: 1 };
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        let moments = count_moments(&representatives, &rows, counting, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let (t, c) = moments.at(&[(0, 1.0)]).unwrap()[0];
        (t, c, moments)
    }

    use super::super::generator::ModelState;

    /// §8: the two-state chain's exact fill probability, for a short and a
    /// long horizon, within the returned error.
    #[test]
    fn the_two_state_chain_fills_with_one_minus_exp() {
        for (lambda, seconds) in [(2.0, 0.3), (5.0, 40.0)] {
            let (t, c, moments) = fill_chain(lambda, 0, seconds);
            let exact = -(-lambda * seconds).exp_m1();
            assert!((t - exact).abs() <= moments.probability_error + 1e-15, "{t} {exact}");
            assert!(c.abs() <= moments.price_error);
        }
    }

    /// §8: the same T with opposite C: the fill moving X up or down one
    /// tick gives C = ±T.
    #[test]
    fn the_same_fill_probability_can_carry_opposite_conditional_returns() {
        let (up_t, up_c, up) = fill_chain(1.5, 1, 0.8);
        let (down_t, down_c, down) = fill_chain(1.5, -1, 0.8);
        assert!((up_t - down_t).abs() <= up.probability_error + down.probability_error);
        let exact = -(-1.2_f64).exp_m1();
        assert!((up_c - exact).abs() <= up.price_error + 1e-15, "{up_c} {exact}");
        assert!((down_c + exact).abs() <= down.price_error + 1e-15, "{down_c}");
        assert!(up_c > 0.0 && down_c < 0.0);
    }

    /// The real self-loop drift d before the fill enters C through the
    /// tilt diagonal: C(s) = d(1 − e^{−λs})/λ − d s e^{−λs} (the fill
    /// itself does not move X, the filled state is absorbing).
    #[test]
    fn self_loop_increments_enter_the_conditional_return() {
        let (fill_rate, move_rate, seconds) = (0.5, 2.0, 1.3);
        let (representatives, rows, counting) = self_loop_chain(fill_rate, move_rate);
        let moments = count_moments(&representatives, &rows, counting, &[1], seconds, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        let (t, c) = moments.at(&[(0, 1.0)]).unwrap()[0];
        let drift = move_rate / 2.0;
        let decay = (-fill_rate * seconds).exp();
        assert!((t - (1.0 - decay)).abs() <= moments.probability_error + 1e-15);
        let exact = drift * (1.0 - decay) / fill_rate - drift * seconds * decay;
        assert!((c - exact).abs() <= moments.price_error + 1e-14, "{c} {exact}");
        // w'(0) = L¹g₀ = 0 at the unfilled row (g₀ = 0 there, the fill
        // moves no X) and the filled row is absorbing: C is O(s²) at 0.
        let short = count_moments(&representatives, &rows, counting, &[1], 1e-6, 1e-10, 1e-10, &mut usize::MAX.clone()).unwrap();
        assert!(short.at(&[(0, 1.0)]).unwrap()[0].1.abs() <= short.price_error + 1e-12);
    }
}
