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
        Ok(Self { powers })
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
        let mut times: Vec<f64> = self.powers.iter().rev().map(|&(k, _)| elapsed / k as f64).collect();
        times.dedup();
        let tails = running(&times, work)?;
        if tails.len() != times.len() || tails.iter().any(|tail| !(tail.is_finite() && *tail >= 0.0)) {
            return Err("transient bound: invalid cycle length tail".into());
        }
        for &(k, contraction) in &self.powers {
            let v_stop = elapsed / k as f64;
            let at = times.iter().position(|&time| time == v_stop).ok_or("transient bound: tail time lost")?;
            let probability = (contraction + k as f64 * tails[at]).min(1.0);
            if span * probability < best.bound {
                best = TransientBound {
                    boundary, elapsed, steps: k, v_stop, running: tails[at], unabsorbed: contraction, span,
                    bound: span * probability, window: None,
                };
            }
        }
        Ok(best)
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
