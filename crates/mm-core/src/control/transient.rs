//! The transient of the finite-horizon values after a boundary, bounded by
//! the embedded chain of the published policy (#660, R3 §10:
//! V = g t + b + the transient, contracting at the policy's mixing speed).
//!
//! Far from every boundary the published values are
//! A(t, q) = g(q) t + b(q) + d∞(q) (`inventory::FarValues`). Between the
//! boundary below the clock (the operating end, or a settlement) and the
//! clock, V and A satisfy the same renewal equation: each step of the
//! embedded chain (a quote's cycle, a Wait review) earns the same reward and
//! leads to the same successor law; they differ only in what is read at the
//! boundary. A state that waits for ever (a closed class of one Wait state)
//! is exactly affine on both sides of it, its constant included
//! (`smdp::absorbed`). So a path from (t, q) on which the chain is absorbed
//! into such a class before reaching the boundary has the same value under
//! V and A, and
//!
//!   |V(t, q) − A(t, q)| ≤ S · P(the chain from q is not absorbed before
//!                              the elapsed time u = t − boundary),
//!
//! where S bounds |V − A| at the boundary (`span`). Not absorbed by elapsed u
//! means one of two events: the chain is not absorbed within its first k
//! steps, or the first k steps take longer than u, which needs one of them
//! longer than u/k (a union bound over the k steps, each bounded by the
//! cycle's own length tail at u/k, `running`, from any state). Hence
//!
//!   P ≤ ‖P_TT^k 1‖∞ + k · sup_z running_z(u/k),
//!
//! P_TT the chain restricted to its transient states (sub-stochastic), for
//! every k ≥ 1; the bound takes the least over k = 2^j. A closed class of
//! quotes (a recurrent class whose constant is not computed) contracts the
//! differences inside it instead: |d(q) − d(q′)| ≤ δ(P^k) S with Dobrushin's
//! coefficient δ(P^k) = max over pairs of the total variation between rows
//! of P^k on the class, and the same union bound on the steps' times.
//!
//! The window W of a boundary is the least elapsed time whose bound is
//! within the ranking precision: the values are published far from every
//! boundary (no calendar solved) when the read window starts at least W
//! after the boundary below it.

use super::inventory::{SolverWork, reserve_solver_items};
use super::smdp::{ReviewLaw, Solution};
use crate::Result;
use serde::{Deserialize, Serialize};

/// The bound on the transient at an elapsed time after a boundary, with
/// its parts (`transient` module).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransientBound {
    /// The boundary, seconds before the operating end (0 the end).
    pub boundary: f64,
    /// The elapsed time u after it the bound is for.
    pub elapsed: f64,
    /// The k = 2^j that gives the least bound, v_stop = u/k, and the
    /// cycles' length tail there.
    pub steps: u64,
    pub v_stop: f64,
    pub running: f64,
    /// ‖P_TT^k 1‖∞, or for a closed class of quotes Dobrushin's δ(P^k).
    pub unabsorbed: f64,
    /// S: the bound on |V − A| at the boundary.
    pub span: f64,
    /// S · (unabsorbed + k · running), at most S.
    pub bound: f64,
    /// The least elapsed time whose bound is within the ranking precision,
    /// when one was found within the horizon.
    #[serde(deserialize_with = "Option::deserialize")]
    pub window: Option<f64>,
}

/// The embedded chain's contraction per number of steps k = 2^j,
/// j = 0..: ‖P_TT^k 1‖∞ over the transient states, and δ(P^k) over every
/// closed class of quotes, the larger of the two.
pub(crate) struct Contraction {
    /// (k, contraction), k increasing.
    pub powers: Vec<(u64, f64)>,
    /// The cycles' length tail read so far, at whole powers of two seconds
    /// (`tails`), times increasing.
    read: std::cell::RefCell<Vec<(f64, f64)>>,
}

impl Contraction {
    /// The contraction of the chain of `laws` under `solution`, for k = 2^j
    /// while it is above `floor` and the work allows (at most `limit` steps).
    /// `quoting[i]`: whether state i quotes (a closed class with a quoting
    /// state is a class of quotes).
    pub(crate) fn of(
        laws: &[&ReviewLaw], solution: &Solution, quoting: &[bool], floor: f64, limit: u64, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let n = laws.len();
        if solution.class.len() != n || quoting.len() != n {
            return Err("transient bound: policy and solution differ".into());
        }
        // The transient states, by vector iteration of P_TT on 1.
        let transient: Vec<usize> = (0..n).filter(|&state| solution.class[state].is_none()).collect();
        let edges: usize = transient.iter().map(|&state| laws[state].successors.len()).sum();
        reserve_solver_items::<f64>(work, n.saturating_mul(2))?;
        let mut mass = vec![0.0; n];
        for &state in &transient {
            mass[state] = 1.0;
        }
        // The closed classes of quotes, each as a dense row-stochastic
        // matrix on its members, squared in turn: P^(2^j).
        let classes = solution.anchors.len();
        let mut members: Vec<Vec<usize>> = vec![Vec::new(); classes];
        for state in 0..n {
            if let Some(class) = solution.class[state] {
                members[class].push(state);
            }
        }
        let mut dense: Vec<(Vec<usize>, Vec<f64>)> = Vec::new();
        for list in members.into_iter().filter(|list| list.len() > 1 && list.iter().any(|&state| quoting[state])) {
            let m = list.len();
            reserve_solver_items::<f64>(work, m.saturating_mul(m).saturating_mul(2))?;
            let mut matrix = vec![0.0; m * m];
            for (row, &state) in list.iter().enumerate() {
                for &(target, probability) in &laws[state].successors {
                    let column = list.binary_search(&target).map_err(|_| "transient bound: a closed class leaks")?;
                    matrix[row * m + column] += probability;
                }
            }
            dense.push((list, matrix));
        }
        let dobrushin = |matrix: &[f64], m: usize, work: &mut dyn SolverWork| -> Result<f64> {
            work.charge(m.saturating_mul(m).saturating_mul(m))?;
            let mut largest = 0.0_f64;
            for a in 0..m {
                for b in a + 1..m {
                    let variation: f64 = (0..m).map(|column| (matrix[a * m + column] - matrix[b * m + column]).abs()).sum::<f64>() / 2.0;
                    largest = largest.max(variation);
                }
            }
            Ok(largest.min(1.0))
        };
        let mut powers = Vec::new();
        let mut steps_done: u64 = 0;
        let mut k: u64 = 1;
        while k <= limit {
            // Transient: advance the vector to k steps.
            while steps_done < k {
                work.charge(edges.max(1))?;
                let mut next = vec![0.0; n];
                for &state in &transient {
                    next[state] = laws[state].successors.iter()
                        .filter(|(target, _)| solution.class[*target].is_none())
                        .map(|&(target, probability)| probability * mass[target]).sum::<f64>();
                }
                mass = next;
                steps_done += 1;
            }
            let mut contraction = transient.iter().map(|&state| mass[state]).fold(0.0_f64, f64::max);
            for (list, matrix) in &dense {
                contraction = contraction.max(dobrushin(matrix, list.len(), work)?);
            }
            powers.push((k, contraction.min(1.0)));
            if contraction <= floor {
                break;
            }
            // Square every class's matrix for the next power of two.
            for (list, matrix) in &mut dense {
                let m = list.len();
                work.charge(m.saturating_mul(m).saturating_mul(m))?;
                let mut squared = vec![0.0; m * m];
                for row in 0..m {
                    for middle in 0..m {
                        let left = matrix[row * m + middle];
                        if left == 0.0 {
                            continue;
                        }
                        for column in 0..m {
                            squared[row * m + column] += left * matrix[middle * m + column];
                        }
                    }
                }
                *matrix = squared;
            }
            k = k.saturating_mul(2);
        }
        Ok(Self { powers, read: Default::default() })
    }

    /// The bound at `elapsed` after `boundary` with span `span`: the least
    /// over the computed k of S (contraction_k + k · running(elapsed / k)),
    /// at most S. `running` gives the cycles' length tail at increasing
    /// elapsed times (`kernel::InventoryReview::cycle_running_bound`).
    pub(crate) fn bound(
        &self, boundary: f64, elapsed: f64, span: f64,
        running: &mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>>, work: &mut dyn SolverWork,
    ) -> Result<TransientBound> {
        let mut best = TransientBound {
            boundary, elapsed, steps: 0, v_stop: elapsed, running: 1.0, unabsorbed: 1.0, span, bound: span, window: None,
        };
        if !(elapsed > 0.0) || self.powers.is_empty() {
            return Ok(best);
        }
        // The times the tail is read at: u/k for each computed k, and below
        // the shortest of them its halves while the tail there is still
        // below one (the steps' lengths below u/k for the largest k: without
        // them every copy of Ȳ is at least that long and the largest k's sum
        // always reaches u).
        let mut times: Vec<f64> = self.powers.iter().rev().map(|&(k, _)| elapsed / k as f64).collect();
        times.dedup();
        for _ in 0..f64::MANTISSA_DIGITS {
            let finer = 0.5 * times[0];
            if !(finer > 0.0 && finer < times[0]) {
                break;
            }
            let below_one = self.tails(&[finer], running, work)?[0] < 1.0;
            times.insert(0, finer);
            if !below_one {
                break;
            }
        }
        let tails = self.tails(&times, running, work)?;
        // The steps' lengths, each dominated given the past by the tail
        // `running` from any state, are dominated in sum by k independent
        // copies of Y = min(length, u), and that by Ȳ, Y read up to the grid
        // of the times above (0, u/k for each k, u): P(Ȳ ≥ the next grid
        // time) = running at this one, nonincreasing.
        let mut least = 1.0_f64;
        let grid: Vec<(f64, f64)> = std::iter::once((0.0, 1.0))
            .chain(times.iter().zip(&tails).map(|(&time, &tail)| { least = least.min(tail); (time, least) })).collect();
        let mut support: Vec<(f64, f64)> = Vec::with_capacity(grid.len());
        for pair in grid.windows(2) {
            let ((_, above), (time, next)) = (pair[0], pair[1]);
            let last = time >= elapsed;
            let weight = if last { above } else { above - next };
            if weight > 0.0 {
                support.push((time, weight));
            }
            if last {
                break;
            }
        }
        for &(k, contraction) in &self.powers {
            let v_stop = elapsed / k as f64;
            let at = times.iter().position(|&time| time == v_stop).ok_or("transient bound: tail time lost")?;
            // The first k steps take longer than u: a union bound over the
            // steps at u/k, or Chernoff's bound on the sum of k copies of Ȳ,
            // the lesser.
            let longer = (k as f64 * tails[at]).min(sum_exceeds(&support, k, elapsed, work)?);
            let probability = (contraction + longer).min(1.0);
            if span * probability < best.bound {
                best = TransientBound {
                    boundary, elapsed, steps: k, v_stop, running: longer, unabsorbed: contraction, span,
                    bound: span * probability, window: None,
                };
            }
        }
        Ok(best)
    }

    /// The cycles' length tail at `times` (increasing, positive): read at
    /// the whole power of two seconds at or below each, where the tail is
    /// at least as large (it does not increase), once per power over this
    /// contraction's bounds, so the window's search and every boundary
    /// read one short list of times.
    fn tails(
        &self, times: &[f64], running: &mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>>, work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        let floor = |time: f64| 2.0_f64.powi(time.log2().floor() as i32);
        let mut read = self.read.borrow_mut();
        let mut missing: Vec<f64> = times.iter().map(|&time| floor(time))
            .filter(|&power| read.binary_search_by(|(known, _)| known.total_cmp(&power)).is_err()).collect();
        missing.sort_unstable_by(f64::total_cmp);
        missing.dedup();
        if !missing.is_empty() {
            let tails = running(&missing, work)?;
            if tails.len() != missing.len() || tails.iter().any(|tail| !(tail.is_finite() && *tail >= 0.0)) {
                return Err("transient bound: invalid cycle length tail".into());
            }
            reserve_solver_items::<(f64, f64)>(work, missing.len())?;
            read.extend(missing.into_iter().zip(tails));
            read.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            // Each read bounds every later time too.
            let mut least = 1.0_f64;
            for entry in read.iter_mut() {
                least = least.min(entry.1);
                entry.1 = least;
            }
        }
        times.iter().map(|&time| {
            let power = floor(time);
            read.binary_search_by(|(known, _)| known.total_cmp(&power)).map(|at| read[at].1)
                .map_err(|_| "transient bound: tail time lost".into())
        }).collect()
    }

    /// The least elapsed time within `horizon` whose bound with span `span`
    /// is within `resolution`: the bound only falls with the elapsed time,
    /// so a doubling search brackets it and a bisection narrows it to the
    /// precision of the tail's own grid. None when even `horizon` is not.
    pub(crate) fn window(
        &self, span: f64, resolution: f64, horizon: f64,
        running: &mut dyn FnMut(&[f64], &mut dyn SolverWork) -> Result<Vec<f64>>, work: &mut dyn SolverWork,
    ) -> Result<Option<f64>> {
        if span <= resolution {
            return Ok(Some(0.0));
        }
        if self.bound(0.0, horizon, span, running, work)?.bound > resolution {
            return Ok(None);
        }
        let (mut low, mut high) = (0.0_f64, horizon);
        // Bisection on [low, high], bound(high) within the precision: the
        // window is known to the width the loop leaves, at most one part in
        // 2^-mantissa of the horizon when it runs to the end.
        while high - low > f64::EPSILON * horizon {
            let middle = low + (high - low) / 2.0;
            if !(low < middle && middle < high) {
                break;
            }
            if self.bound(0.0, middle, span, running, work)?.bound <= resolution {
                high = middle;
            } else {
                low = middle;
            }
        }
        Ok(Some(high))
    }
}

/// P(Ȳ_1 + … + Ȳ_k ≥ u) for k independent copies of Ȳ, the law `support`
/// (time, probability) on (0, u], by Chernoff's bound
/// inf over θ ≥ 0 of exp(−θu) E[e^{θȲ}]^k: ln E[e^{θȲ}] is convex in θ, so
/// the exponent's derivative −u + k E_θ[Ȳ] (the mean under the law tilted
/// by e^{θȲ}) increases, and its root is found by doubling then bisection
/// to the resolution of θ. Exactly 0 when k Ȳ's largest value is below u.
pub(crate) fn sum_exceeds(support: &[(f64, f64)], k: u64, elapsed: f64, work: &mut dyn SolverWork) -> Result<f64> {
    if !(elapsed > 0.0) || k == 0 {
        return Ok(1.0);
    }
    let Some(&(largest, top)) = support.last() else { return Ok(0.0) };
    let k = k as f64;
    if k * largest < elapsed {
        return Ok(0.0);
    }
    if k * largest == elapsed {
        return Ok(top.powf(k).min(1.0));
    }
    // ln E[e^{θȲ}] and the tilted mean, shifted by the largest term.
    let moments = |theta: f64| -> (f64, f64) {
        let shift = support.iter().map(|&(time, weight)| weight.ln() + theta * time).fold(f64::NEG_INFINITY, f64::max);
        let (mut total, mut first) = (0.0, 0.0);
        for &(time, weight) in support {
            let term = (weight.ln() + theta * time - shift).exp();
            total += term;
            first += term * time;
        }
        (shift + total.ln(), first / total)
    };
    let exponent = |theta: f64| -> f64 { -theta * elapsed + k * moments(theta).0 };
    if k * moments(0.0).1 >= elapsed {
        return Ok(1.0);
    }
    let rounds = |work: &mut dyn SolverWork| work.charge(support.len().max(1));
    let (mut low, mut high) = (0.0_f64, 1.0 / elapsed);
    loop {
        rounds(work)?;
        if k * moments(high).1 >= elapsed {
            break;
        }
        low = high;
        high *= 2.0;
        if !high.is_finite() {
            return Ok(exponent(low).exp().min(1.0));
        }
    }
    loop {
        let middle = low + (high - low) / 2.0;
        if !(low < middle && middle < high) {
            break;
        }
        rounds(work)?;
        if k * moments(middle).1 >= elapsed { high = middle } else { low = middle }
    }
    Ok(exponent(low).min(exponent(high)).exp().min(1.0))
}

#[cfg(test)]
mod tests {
    use super::sum_exceeds;

    /// Ȳ = 1 or 2 with probability ½: the sum of 10 copies is at least 18
    /// with probability 56/1024 (8, 9 or 10 twos); Chernoff's bound is
    /// above it and below the union bound, and the sum can never reach 21.
    #[test]
    fn chernoffs_bound_covers_the_exact_tail() {
        let support = [(1.0, 0.5), (2.0, 0.5)];
        let bound = sum_exceeds(&support, 10, 18.0, &mut usize::MAX).unwrap();
        let exact = 56.0 / 1024.0;
        assert!(bound >= exact && bound < 0.5, "{bound}");
        assert_eq!(sum_exceeds(&support, 10, 21.0, &mut usize::MAX).unwrap(), 0.0);
        assert!((sum_exceeds(&support, 10, 20.0, &mut usize::MAX).unwrap() - 0.5_f64.powi(10)).abs() < 1e-15);
        assert_eq!(sum_exceeds(&support, 10, 15.0, &mut usize::MAX).unwrap(), 1.0);
    }
}
