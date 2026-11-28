//! `RelativeValue` solve of a fixed continuation policy on the reduced
//! embedded chain (final design §8.3, first version): the vector gain
//! g^π = (ϱᵀr^π)/(ϱᵀd^π), the relative value h^π with h^π(s_ref) = 0 from
//! (I − P^π)h^π = r^π − d^π g^π, policy improvement under the scalarization,
//! and the finite-horizon terminal correction near the authorization end.
//! The Learner runs this; the Trader only reads the published tables.
use super::reward::OperatingMultipliers;
use super::snapshot::COMPONENTS;
use crate::Result;

pub type Point = [f64; COMPONENTS];

/// One transition row of an abstract action: its probability and the
/// successor states with interpolation weights (summing to 1).
#[derive(Debug, Clone, PartialEq)]
pub struct ChainRow {
    pub probability: f64,
    pub successors: Vec<(usize, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChainAction {
    pub label: String,
    /// Expected reward vector of the step (midpoints) and its half-widths.
    pub reward: Point,
    pub reward_half: Point,
    /// Expected holding time of the step (s).
    pub holding_seconds: f64,
    pub rows: Vec<ChainRow>,
}

/// The embedded chain: the abstract actions available at every reduced state.
#[derive(Debug, Clone, Default)]
pub struct Chain {
    pub actions: Vec<Vec<ChainAction>>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Solution {
    pub gain: Point,
    pub relative: Vec<Point>,
    pub policy: Vec<usize>,
    /// Largest change of h in the last evaluation sweep, per component.
    pub residual: Point,
    pub sweeps: usize,
    pub improvements: usize,
    pub converged: bool,
}

impl Chain {
    pub fn validate(&self) -> Result<()> {
        let states = self.actions.len();
        if states == 0 {
            return Err("empty chain".into());
        }
        for actions in &self.actions {
            if actions.is_empty() {
                return Err("a reduced state has no action".into());
            }
            for action in actions {
                if !action.holding_seconds.is_finite()
                    || action.holding_seconds <= 0.0
                    || action.reward.iter().any(|v| !v.is_finite())
                    || action.reward_half.iter().any(|v| !v.is_finite() || *v < 0.0)
                {
                    return Err("invalid chain action".into());
                }
                let mass: f64 = action.rows.iter().map(|row| row.probability).sum();
                if (mass - 1.0).abs() > 1e-6 {
                    return Err("chain action rows do not sum to one".into());
                }
                for row in &action.rows {
                    if row.probability < 0.0 {
                        return Err("negative chain probability".into());
                    }
                    let weight: f64 = row.successors.iter().map(|(_, w)| w).sum();
                    if (weight - 1.0).abs() > 1e-6
                        || row.successors.iter().any(|(s, w)| *s >= states || *w < 0.0)
                    {
                        return Err("chain successor weights invalid".into());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Expected value of `values` after one step of `action`: Σ p Σ w · v(s′).
fn expected(action: &ChainAction, values: &[Point]) -> Point {
    let mut out = [0.0; COMPONENTS];
    for row in &action.rows {
        for (state, weight) in &row.successors {
            let factor = row.probability * weight;
            for (slot, value) in out.iter_mut().zip(&values[*state]) {
                *slot += factor * value;
            }
        }
    }
    out
}

/// Howard policy iteration with relative-value evaluation.
///
/// Evaluation of a fixed policy iterates w = r + P h, g = w(ref)/d(ref),
/// h′ = w − g d, which keeps h′(ref) = 0 and converges on an aperiodic
/// unichain (every state has a positive-probability self-transition
/// through the horizon row). Improvement maximizes the scalarization of
/// r_a − d_a g + P_a h at each state, keeping the incumbent action on ties.
pub fn solve(
    chain: &Chain,
    multipliers: &OperatingMultipliers,
    reference_state: usize,
    tolerance: f64,
    max_sweeps: usize,
    max_improvements: usize,
    initial: Option<&Solution>,
) -> Result<Solution> {
    chain.validate()?;
    multipliers.validate()?;
    let states = chain.actions.len();
    if reference_state >= states || !tolerance.is_finite() || tolerance <= 0.0 || max_sweeps == 0 {
        return Err("invalid solve request".into());
    }
    let mut policy = match initial {
        Some(previous) if previous.policy.len() == states => previous
            .policy
            .iter()
            .enumerate()
            .map(|(s, a)| (*a).min(chain.actions[s].len() - 1))
            .collect(),
        _ => vec![0usize; states],
    };
    let mut relative = match initial {
        Some(previous) if previous.relative.len() == states => previous.relative.clone(),
        _ => vec![[0.0; COMPONENTS]; states],
    };
    let mut gain = initial.map_or([0.0; COMPONENTS], |p| p.gain);
    let mut residual = [f64::INFINITY; COMPONENTS];
    let mut sweeps_total = 0;
    let mut improvements = 0;
    let mut converged = false;
    loop {
        // Policy evaluation.
        let mut evaluated = false;
        for _ in 0..max_sweeps {
            sweeps_total += 1;
            let mut w = vec![[0.0; COMPONENTS]; states];
            for s in 0..states {
                let action = &chain.actions[s][policy[s]];
                let continuation = expected(action, &relative);
                for c in 0..COMPONENTS {
                    w[s][c] = action.reward[c] + continuation[c];
                }
            }
            let reference = &chain.actions[reference_state][policy[reference_state]];
            for c in 0..COMPONENTS {
                gain[c] = w[reference_state][c] / reference.holding_seconds;
            }
            let mut change = [0.0f64; COMPONENTS];
            for s in 0..states {
                let d = chain.actions[s][policy[s]].holding_seconds;
                for c in 0..COMPONENTS {
                    let next = w[s][c] - gain[c] * d;
                    change[c] = change[c].max((next - relative[s][c]).abs());
                    relative[s][c] = next;
                }
            }
            residual = change;
            if change.iter().all(|c| *c <= tolerance) {
                evaluated = true;
                break;
            }
        }
        // Policy improvement.
        let mut changed = 0usize;
        for s in 0..states {
            let incumbent = policy[s];
            let score = |a: usize| -> f64 {
                let action = &chain.actions[s][a];
                let continuation = expected(action, &relative);
                let mut value = [0.0; COMPONENTS];
                for c in 0..COMPONENTS {
                    value[c] = action.reward[c] - action.holding_seconds * gain[c] + continuation[c];
                }
                multipliers.score_point(&value)
            };
            let current = score(incumbent);
            let mut best = (incumbent, current);
            for a in 0..chain.actions[s].len() {
                if a == incumbent {
                    continue;
                }
                let value = score(a);
                if value > best.1 + tolerance {
                    best = (a, value);
                }
            }
            if best.0 != incumbent {
                policy[s] = best.0;
                changed += 1;
            }
        }
        improvements += 1;
        if changed == 0 {
            converged = evaluated;
            break;
        }
        if improvements >= max_improvements {
            break;
        }
    }
    Ok(Solution {
        gain,
        relative,
        policy,
        residual,
        sweeps: sweeps_total,
        improvements,
        converged,
    })
}

/// Finite-horizon values V(τ, s) of the fixed policy on the remaining-time
/// grid (ascending from 0), from the disposal values `terminal` at τ = 0:
/// V(τ, s) = r min(1, τ/d) + Σ P V(max(τ − d, 0), s′), interpolating τ on
/// the grid. Returns b_T(τ, s) = V(τ, s) − g τ − h(s) per grid point.
pub fn terminal_corrections(
    chain: &Chain,
    solution: &Solution,
    grid_seconds: &[f64],
    terminal: &[Point],
) -> Result<Vec<Vec<Point>>> {
    chain.validate()?;
    let states = chain.actions.len();
    if terminal.len() != states
        || solution.policy.len() != states
        || grid_seconds.first() != Some(&0.0)
        || grid_seconds.windows(2).any(|w| w[0] >= w[1])
    {
        return Err("invalid terminal correction request".into());
    }
    let mut values: Vec<Vec<Point>> = vec![terminal.to_vec()];
    for (j, &tau) in grid_seconds.iter().enumerate().skip(1) {
        let mut row = vec![[0.0; COMPONENTS]; states];
        for s in 0..states {
            let action = &chain.actions[s][solution.policy[s]];
            let d = action.holding_seconds;
            let remaining = (tau - d).max(0.0);
            let fraction = (tau / d).min(1.0);
            // Interpolate the already computed value at `remaining`.
            let upper = grid_seconds[..j].partition_point(|t| *t <= remaining);
            let (k, u) = if upper == 0 {
                (0, 0.0)
            } else if upper >= j {
                (j - 1, 0.0)
            } else {
                let (t0, t1) = (grid_seconds[upper - 1], grid_seconds[upper]);
                (upper - 1, (remaining - t0) / (t1 - t0))
            };
            let mut continuation = [0.0; COMPONENTS];
            for chain_row in &action.rows {
                for (succ, weight) in &chain_row.successors {
                    let factor = chain_row.probability * weight;
                    for c in 0..COMPONENTS {
                        let v = if u > 0.0 && k + 1 < values.len() {
                            (1.0 - u) * values[k][*succ][c] + u * values[k + 1][*succ][c]
                        } else {
                            values[k][*succ][c]
                        };
                        continuation[c] += factor * v;
                    }
                }
            }
            for c in 0..COMPONENTS {
                row[s][c] = action.reward[c] * fraction + continuation[c];
            }
        }
        values.push(row);
    }
    Ok(values
        .iter()
        .zip(grid_seconds)
        .map(|(row, tau)| {
            row.iter()
                .zip(&solution.relative)
                .map(|(v, h)| {
                    let mut b = [0.0; COMPONENTS];
                    for c in 0..COMPONENTS {
                        b[c] = v[c] - solution.gain[c] * tau - h[c];
                    }
                    b
                })
                .collect()
        })
        .collect())
}

/// Expected number of steps to reach `reference` from every state under
/// the solution's policy: m = 1 + P_{−ref} m with m(ref) = 0, by value
/// iteration. None when some state does not reach the reference within the
/// sweep budget (more than one recurrent class, or a transient escape):
/// the anchored relative-value system is then not a single unichain.
pub fn reference_hitting_steps(
    chain: &Chain,
    policy: &[usize],
    reference: usize,
    max_sweeps: usize,
) -> Result<Option<Vec<f64>>> {
    let states = chain.actions.len();
    if policy.len() != states || reference >= states || max_sweeps == 0 {
        return Err("invalid hitting-time request".into());
    }
    let mut steps = vec![0.0f64; states];
    let cap = 1e9;
    for _ in 0..max_sweeps {
        let mut change = 0.0f64;
        for s in 0..states {
            if s == reference {
                continue;
            }
            let action = &chain.actions[s][policy[s]];
            let mut next = 1.0;
            for row in &action.rows {
                for (successor, weight) in &row.successors {
                    next += row.probability * weight * steps[*successor];
                }
            }
            let next = next.min(cap);
            change = change.max((next - steps[s]).abs());
            steps[s] = next;
        }
        if change <= 1e-9 * (1.0 + steps.iter().cloned().fold(0.0, f64::max)) {
            return Ok(if steps.iter().any(|m| *m >= cap) { None } else { Some(steps) });
        }
    }
    Ok(None)
}

/// Expected seconds to reach a state satisfying `absorbing` from every
/// state under the policy, weighting each step by its expected holding
/// time: t = d + P_{−A} t with t(A) = 0. None when the sweep budget does not
/// resolve it (some state never reaches the set).
pub fn expected_seconds_to(
    chain: &Chain,
    policy: &[usize],
    absorbing: impl Fn(usize) -> bool,
    max_sweeps: usize,
) -> Result<Option<Vec<f64>>> {
    let states = chain.actions.len();
    if policy.len() != states || max_sweeps == 0 {
        return Err("invalid exit-time request".into());
    }
    let mut seconds = vec![0.0f64; states];
    let cap = 1e12;
    for _ in 0..max_sweeps {
        let mut change = 0.0f64;
        for s in 0..states {
            if absorbing(s) {
                continue;
            }
            let action = &chain.actions[s][policy[s]];
            let mut next = action.holding_seconds;
            for row in &action.rows {
                for (successor, weight) in &row.successors {
                    next += row.probability * weight * seconds[*successor];
                }
            }
            let next = next.min(cap);
            change = change.max((next - seconds[s]).abs());
            seconds[s] = next;
        }
        if change <= 1e-9 * (1.0 + seconds.iter().cloned().fold(0.0, f64::max)) {
            return Ok(if seconds.iter().any(|t| *t >= cap) { None } else { Some(seconds) });
        }
    }
    Ok(None)
}

/// The finite-horizon value contract (final design §9): bounded backward
/// evaluation on the remaining-time grid under the same kernel rows,
/// legal actions and reward vector. At each (τ, s) the action maximizing
/// the scalarization of r min(1, τ/d) + Σ P V(τ − d, s′) under the fixed
/// multipliers is chosen first, then the whole vector follows it. Returns
/// V(τ, s) per grid point and the policy at the longest grid point.
pub fn finite_horizon(
    chain: &Chain,
    multipliers: &OperatingMultipliers,
    grid_seconds: &[f64],
    terminal: &[Point],
) -> Result<(Vec<Vec<Point>>, Vec<usize>)> {
    chain.validate()?;
    multipliers.validate()?;
    let states = chain.actions.len();
    if terminal.len() != states
        || grid_seconds.first() != Some(&0.0)
        || grid_seconds.windows(2).any(|w| w[0] >= w[1])
    {
        return Err("invalid finite-horizon request".into());
    }
    let mut values: Vec<Vec<Point>> = vec![terminal.to_vec()];
    let mut policy = vec![0usize; states];
    for (j, &tau) in grid_seconds.iter().enumerate().skip(1) {
        let mut row = vec![[0.0; COMPONENTS]; states];
        for s in 0..states {
            let mut best: Option<(usize, f64, Point)> = None;
            for (a, action) in chain.actions[s].iter().enumerate() {
                let d = action.holding_seconds;
                let remaining = (tau - d).max(0.0);
                let fraction = (tau / d).min(1.0);
                let upper = grid_seconds[..j].partition_point(|t| *t <= remaining);
                let (k, u) = if upper == 0 {
                    (0, 0.0)
                } else if upper >= j {
                    (j - 1, 0.0)
                } else {
                    let (t0, t1) = (grid_seconds[upper - 1], grid_seconds[upper]);
                    (upper - 1, (remaining - t0) / (t1 - t0))
                };
                let mut value = [0.0; COMPONENTS];
                for chain_row in &action.rows {
                    for (succ, weight) in &chain_row.successors {
                        let factor = chain_row.probability * weight;
                        for c in 0..COMPONENTS {
                            let v = if u > 0.0 && k + 1 < values.len() {
                                (1.0 - u) * values[k][*succ][c] + u * values[k + 1][*succ][c]
                            } else {
                                values[k][*succ][c]
                            };
                            value[c] += factor * v;
                        }
                    }
                }
                for c in 0..COMPONENTS {
                    value[c] += action.reward[c] * fraction;
                }
                let score = multipliers.score_point(&value);
                let better = match &best {
                    None => true,
                    // Ties keep the earlier action (the incumbent-first order).
                    Some((_, current, _)) => score > *current + 1e-12,
                };
                if better {
                    best = Some((a, score, value));
                }
            }
            let (a, _, value) = best.ok_or("a reduced state has no action")?;
            row[s] = value;
            policy[s] = a;
        }
        values.push(row);
    }
    Ok((values, policy))
}
