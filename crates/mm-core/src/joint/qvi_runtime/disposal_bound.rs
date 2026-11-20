//! Fixed-g expected incremental wealth for the embedded disposal jump chain.
use super::{EXIT_TAIL_SCOPE, Interval, JointExitTailContract, qvi};
use crate::Result;

pub(super) fn solve(
    mut transition: Vec<Vec<(usize, Interval)>>,
    mut reward: Vec<Interval>,
    mut live: Vec<Interval>,
    tail: Option<&JointExitTailContract>,
) -> Result<Vec<Interval>> {
    let zero = Interval::point(0.0);
    if live.iter().all(|p| *p == zero) {
        return Ok(vec![zero; live.len()]);
    }
    let tail = tail.ok_or(EXIT_TAIL_SCOPE)?;
    // The caller has bounded the graph by the release's state/edge limits.
    // Solve finite-depth exit suffixes once in reverse dependency order.
    // Count edges, not distinct destinations: parallel marks incur separate
    // probabilities and share the same destination continuation.
    let mut incoming = vec![Vec::new(); live.len()];
    let mut outstanding = vec![0usize; live.len()];
    let mut has_retry = vec![false; live.len()];
    for (i, row) in transition.iter().enumerate() {
        for &(j, p) in row {
            if i == j {
                has_retry[i] |= p.upper > 0.0;
            } else if p.upper > 0.0 {
                incoming[j].push((i, p));
                outstanding[i] += 1;
            }
        }
    }
    let mut fixed = vec![None; live.len()];
    let mut queue = std::collections::VecDeque::new();
    for (i, &v) in live.iter().enumerate() {
        if v == zero {
            fixed[i] = Some(zero);
            queue.push_back(i);
        }
    }
    let mut exit_mass = vec![zero; live.len()];
    // First value terminating suffixes. Then solve closed single-successor
    // retry cycles and propagate their values into their predecessors as well.
    for pass in 0..2 {
        while let Some(j) = queue.pop_front() {
            let value = fixed[j].ok_or("unvalued disposal suffix")?;
            for &(i, p) in &incoming[j] {
                if fixed[i].is_some() {
                    continue;
                }
                reward[i] = reward[i].add(p.mul(value)?)?;
                exit_mass[i] = exit_mass[i].add(p)?;
                outstanding[i] -= 1;
                if outstanding[i] == 0 {
                    if has_retry[i] {
                        if exit_mass[i].lower <= 0.0 {
                            continue;
                        }
                        reward[i] = reward[i].div_positive(exit_mass[i])?;
                    }
                    fixed[i] = Some(reward[i]);
                    queue.push_back(i);
                }
            }
        }
        if pass == 0 {
            // Snapshot the remaining rows before marking new suffixes: their
            // boundary rewards are not folded in until the next queue drain.
            let partners = transition
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    if fixed[i].is_some() {
                        Ok(None)
                    } else {
                        only_partner(i, row, &fixed)
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            for (index, value) in retry_cycles(&partners, &exit_mass, &reward)? {
                reward[index] = value;
                fixed[index] = Some(value);
                queue.push_back(index);
            }
        }
    }
    if fixed.iter().all(Option::is_some) {
        return Ok(reward);
    }
    // P now runs only until first entry to a proved suffix. Its *full* value,
    // including disposal costs after that entry, is already in reward.
    for (i, row) in transition.iter_mut().enumerate() {
        if fixed[i].is_some() {
            row.clear();
            reward[i] = zero;
            live[i] = zero;
            exit_mass[i] = zero;
        } else {
            row.retain(|(j, p)| fixed[*j].is_none() && p.upper > 0.0);
        }
    }
    let mut bounds = ranked_tail(&incoming, &fixed, &reward)?;
    drop(incoming);
    // After n jumps, V = b_n + P^n V. Once ||P^n||∞ < 1, all
    // live states settle a.s. with finite expected jump count and
    // (finite domain and positive holding rates) integrable wealth.
    let advance = |initial: &[Interval], values: &[Interval]| -> Result<Vec<Interval>> {
        transition
            .iter()
            .zip(initial)
            .map(|(edges, start)| {
                edges
                    .iter()
                    .try_fold(*start, |acc, (at, p)| acc.add(p.mul(values[*at])?))
            })
            .collect()
    };
    let zeros = vec![zero; live.len()];
    let mut partial = zeros.clone();
    let mut absorbed = zeros.clone();
    for _ in 0..tail.maximum_iterations {
        partial = advance(&reward, &partial)?;
        live = advance(&zeros, &live)?;
        for survival in &mut live {
            survival.lower = survival.lower.max(0.0);
            survival.upper = survival.upper.min(1.0);
        }
        let q = live.iter().map(|p| p.upper).fold(0.0, f64::max);
        absorbed = advance(&exit_mass, &absorbed)?;
        for p in &mut absorbed {
            p.lower = p.lower.max(0.0);
            p.upper = p.upper.min(1.0);
            p.validate()?;
        }
        // Direct lower mass on exits survives even if 1-q rounds to
        // zero for a rare absorbing edge next to a near-unit self loop.
        let exit_floor = absorbed
            .iter()
            .enumerate()
            .filter(|(i, _)| fixed[*i].is_none())
            .map(|(_, p)| p.lower)
            .fold(1.0, f64::min);
        let gap = Interval {
            lower: Interval::point(1.0)
                .sub(Interval::point(q))?
                .lower
                .max(exit_floor),
            upper: 1.0,
        };
        if gap.lower <= 0.0 {
            // The ranked proof can cover more steps than the iteration
            // budget. One Bellman inclusion still refines its valid box.
            if let Some(previous) = &mut bounds {
                let next = advance(&reward, previous)?;
                for (old, new) in previous.iter_mut().zip(next) {
                    old.lower = old.lower.max(new.lower);
                    old.upper = old.upper.min(new.upper);
                    old.validate()?;
                }
            }
            continue;
        }
        let lo = partial.iter().map(|v| v.lower).fold(0.0, f64::min);
        let hi = partial.iter().map(|v| v.upper).fold(0.0, f64::max);
        let uniform = Interval {
            lower: lo,
            upper: hi,
        }
        .div_positive(gap)?;
        let mut values = Vec::with_capacity(live.len());
        let mut narrow = true;
        for (i, (sum, survival)) in partial.iter().zip(&live).enumerate() {
            let mut v = sum.add(survival.mul(uniform)?)?;
            if let Some(previous) = &bounds {
                v.lower = v.lower.max(previous[i].lower);
                v.upper = v.upper.min(previous[i].upper);
            }
            v.validate()?;
            narrow &= v.upper - v.lower <= tail.absolute_tolerance;
            values.push(v);
        }
        bounds = Some(values);
        if narrow {
            break;
        }
    }
    let mut bounds = bounds.ok_or(qvi::COMPUTE_DEADLINE)?;
    for (result, proved) in bounds.iter_mut().zip(fixed) {
        if let Some(value) = proved {
            *result = value;
        }
    }
    Ok(bounds)
}

/// All unresolved, non-self marks must lead to the same partner. Distinct
/// marks can share that destination; their probabilities add, not multiply.
fn only_partner(
    i: usize,
    row: &[(usize, Interval)],
    fixed: &[Option<Interval>],
) -> Result<Option<(usize, Interval)>> {
    let mut partner = None;
    let mut mass = Interval::point(0.0);
    for &(j, p) in row {
        if j == i || fixed[j].is_some() || p.upper == 0.0 {
            continue;
        }
        if partner.is_some_and(|k| k != j) {
            return Ok(None);
        }
        partner = Some(j);
        mass = mass.add(p)?;
    }
    Ok(partner.map(|j| (j, mass)))
}

/// Solve every cycle in the unresolved single-successor graph in linear work.
/// Removing self retries gives x_i = r_i + p_i x_next. The probability of
/// leaving a full circuit is the positive sum of prefix survival times each
/// row's exit mass. This avoids subtracting a near-unit circuit probability.
/// Already valued suffix rewards have been folded into `reward` by the caller.
fn retry_cycles(
    partners: &[Option<(usize, Interval)>],
    exit_mass: &[Interval],
    reward: &[Interval],
) -> Result<Vec<(usize, Interval)>> {
    let mut visited = vec![false; partners.len()];
    let mut position = vec![usize::MAX; partners.len()];
    let mut values = Vec::new();
    for root in 0..partners.len() {
        if visited[root] {
            continue;
        }
        let mut path = Vec::new();
        let mut at = root;
        while !visited[at] {
            visited[at] = true;
            position[at] = path.len();
            path.push(at);
            let Some((next, _)) = partners[at] else { break };
            at = next;
        }
        // Only positions on this traversal remain set. A previously explored
        // path, including an unsupported or nonabsorbing cycle, ends the walk.
        if position[at] != usize::MAX && partners[at].is_some() {
            let cycle = &path[position[at]..];
            if let Some(bounds) = retry_cycle(cycle, partners, exit_mass, reward)? {
                values.extend(cycle.iter().copied().zip(bounds));
            }
        }
        for index in path {
            position[index] = usize::MAX;
        }
    }
    Ok(values)
}

fn retry_cycle(
    cycle: &[usize],
    partners: &[Option<(usize, Interval)>],
    exit_mass: &[Interval],
    reward: &[Interval],
) -> Result<Option<Vec<Interval>>> {
    let zero = Interval::point(0.0);
    let mut prefix = Interval::point(1.0);
    let mut circuit_reward = zero;
    let mut circuit_exit = zero;
    let mut rows = Vec::with_capacity(cycle.len());
    for &index in cycle {
        let (_, onward) = partners[index].ok_or("missing disposal retry partner")?;
        let exit = exit_mass[index];
        let departure = onward.add(exit)?;
        if departure.lower <= 0.0 {
            return Ok(None);
        }
        // Both ratios are probabilities for the true common row. Intersect
        // with [0,1] after interval division to retain that known constraint.
        let probability = |mass: Interval| -> Result<Interval> {
            let ratio = mass.div_positive(departure)?;
            let bound = Interval {
                lower: ratio.lower.max(0.0),
                upper: ratio.upper.min(1.0),
            };
            bound.validate()?;
            Ok(bound)
        };
        let onward = probability(onward)?;
        let exit = probability(exit)?;
        let step_reward = reward[index].div_positive(departure)?;
        circuit_reward = circuit_reward.add(prefix.mul(step_reward)?)?;
        circuit_exit = circuit_exit.add(prefix.mul(exit)?)?;
        prefix = prefix.mul(onward)?;
        rows.push((step_reward, onward));
    }
    if circuit_exit.lower <= 0.0 {
        return Ok(None);
    }
    // Positive circuit exit mass proves almost-sure absorption and a finite
    // mean retry count. All cycle rewards and suffix values are integrable.
    let first = circuit_reward.div_positive(circuit_exit)?;
    let mut bounds = vec![first; cycle.len()];
    let mut next = first;
    for index in (1..cycle.len()).rev() {
        let (reward, onward) = rows[index];
        next = reward.add(onward.mul(next)?)?;
        bounds[index] = next;
    }
    Ok(Some(bounds))
}

/// Build a positive lower bound on entering an already valued suffix in at
/// most D jumps from every remaining state. Shortest decreasing-rank paths
/// suffice. Distinct edges leaving a state are disjoint marks of its same-K
/// row, so their lower masses may be added even for a shared destination.
fn ranked_tail(
    incoming: &[Vec<(usize, Interval)>],
    fixed: &[Option<Interval>],
    reward: &[Interval],
) -> Result<Option<Vec<Interval>>> {
    let mut depth = vec![usize::MAX; fixed.len()];
    let mut mass = vec![0.0; fixed.len()];
    let mut queue = std::collections::VecDeque::new();
    for (i, value) in fixed.iter().enumerate() {
        if value.is_some() {
            depth[i] = 0;
            mass[i] = 1.0;
            queue.push_back(i);
        }
    }
    while let Some(j) = queue.pop_front() {
        let d = depth[j].checked_add(1).ok_or("disposal rank overflow")?;
        for &(i, p) in &incoming[j] {
            if depth[i] < d || p.lower <= 0.0 {
                continue;
            }
            let weight = Interval::point(p.lower)
                .mul(Interval::point(mass[j]))?
                .lower;
            if weight <= 0.0 {
                continue;
            }
            if depth[i] == usize::MAX {
                depth[i] = d;
                queue.push_back(i);
            }
            mass[i] = Interval::point(mass[i])
                .add(Interval::point(weight))?
                .lower
                .max(mass[i]);
        }
    }
    let d = depth.into_iter().max().unwrap_or(usize::MAX);
    if d == usize::MAX {
        return Ok(None);
    }
    // Conditional survival contracts by at least p in each D-step block,
    // hence E[tau] <= D/p. Rewards are signed conditional one-step means;
    // this bounds their cumulative expectation, not realized path losses.
    let p = mass.into_iter().fold(1.0, f64::min);
    let steps = crate::risk::integer_interval(d as i128);
    let unit = Interval {
        lower: reward.iter().map(|r| r.lower).fold(0.0, f64::min),
        upper: reward.iter().map(|r| r.upper).fold(0.0, f64::max),
    };
    let Ok(value) = unit
        .mul(steps)
        .and_then(|r| r.div_positive(Interval::point(p)))
    else {
        // A very small path probability may give no representable bound;
        // the independent substochastic iteration remains available.
        return Ok(None);
    };
    Ok(Some(
        fixed
            .iter()
            .map(|v| {
                if v.is_some() {
                    Interval::point(0.0)
                } else {
                    value
                }
            })
            .collect(),
    ))
}
