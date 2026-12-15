//! The immediately preceding homogeneous release, in physical coordinates.
//! No published decisions, wealth or account permissions are cached here.
use super::*;
use crate::control::kernel::generator::PriorRows;
use crate::control::local::{Cash, SideColumns};
use crate::control::value::reward_moments::{PoissonMomentError, RewardRow, uniformize_grid_with};

type Column = Vec<Option<Cash>>;
type Output = (Vec<(Column, PoissonMomentError)>, Option<Vec<Option<SideColumns>>>);

#[derive(Clone, Debug)]
pub(crate) struct Carry {
    pub(super) time: [Interval; 3],
    pub(super) terminal: Column,
    pub(super) sides: Vec<Option<SideColumns>>,
    pub(super) nodes: [MomentNode; 2],
}

impl Carry {
    pub(crate) fn heap_bytes(&self) -> u64 {
        // Moment vectors are already charged to the delivered table.
        vec_heap(&self.terminal).saturating_add(vec_heap(&self.sides))
    }
}

fn fixed(row: &RewardRow) -> bool {
    row.marks.is_empty() && row.flow == Interval::point(0.)
}

// Fixed leaves are data, not links between independent dynamic components.
// Link members by component in linear space without a vector per state.
fn components(rows: &[RewardRow], parent: &mut [usize], link: &mut [usize]) {
    for (i, row) in rows.iter().enumerate() {
        for e in &row.marks {
            if fixed(&rows[e.target]) {
                continue;
            }
            let a = super::residual::root(parent, i);
            let b = super::residual::root(parent, e.target);
            parent[a.max(b)] = a.min(b);
        }
    }
    for i in 0..rows.len() {
        let root = super::residual::root(parent, i);
        parent[i] = root;
        if i != root {
            link[i] = link[root];
            link[root] = i;
        }
    }
}

// Bounds for an operator change over normalized time [0,1]. A row
// number only proposes a correspondence. Every edge, its units of cash,
// both terminal moments and the open-order observation must be checked.
#[derive(Clone, Copy, Default)]
struct Change {
    terminal: [f64; 2],
    end_delta: [f64; 2],
    norm: [f64; 3], // integrated |B|, |S|, maker
    diff: [f64; 4], // integrated |dQ|, |dB|, |dS|, |dMaker|
}

fn mag(x: Interval) -> f64 {
    x.lower.abs().max(x.upper.abs())
}

impl Change {
    fn endpoint(&mut self, x: Cash, y: Cash) -> Result<()> {
        for (i, (a, b)) in [(x.mean, y.mean), (x.second, y.second)].into_iter().enumerate() {
            self.terminal[i] = self.terminal[i].max(mag(b));
            // The stored enclosure already covers all old terminal values.
            let outward = Interval::point(a.upper)
                .sub(Interval::point(b.upper))?
                .upper
                .max(Interval::point(b.lower).sub(Interval::point(a.lower))?.upper);
            self.end_delta[i] = self.end_delta[i].max(outward);
        }
        Ok(())
    }

    fn row(
        &mut self,
        i: usize,
        row: &RewardRow,
        old: &RewardRow,
        t: Interval,
        dt: Interval,
        map: &[usize],
    ) -> Result<bool> {
        if row.marks.len() != old.marks.len() {
            return Ok(false);
        }
        let p = Interval::point;
        let mut norm = [p(0.); 4];
        let mut diff = [p(0.); 4];
        let mut add = |j: usize, a: Interval, b: Interval| -> Result<()> {
            norm[j] = norm[j].add(p(mag(a).max(mag(b))))?;
            if a != b {
                diff[j] = diff[j].add(p(mag(a.sub(b)?)))?;
            }
            Ok(())
        };
        add(1, row.flow, old.flow)?;
        for a in &row.marks {
            let Ok(k) = old.marks.binary_search_by_key(&map[a.target], |e| e.target) else {
                return Ok(false);
            };
            let b = &old.marks[k];
            if a.target != i {
                add(0, p(a.rate), p(b.rate))?;
            }
            add(1, a.first, b.first)?;
            add(2, a.second, b.second)?;
            add(3, a.maker, b.maker)?;
        }
        for k in 0..4 {
            let delta = diff[k].mul(t)?.add(norm[k].mul(dt)?)?;
            // An off-diagonal rate also changes the holding diagonal.
            self.diff[k] = self.diff[k].max(if k == 0 { delta.scale(2.)?.upper } else { delta.upper });
            if k > 0 {
                self.norm[k - 1] = self.norm[k - 1].max(norm[k].mul(t)?.upper);
            }
        }
        Ok(true)
    }

    fn bounds(self) -> Result<[f64; 4]> {
        let [b, s, v] = self.norm.map(Interval::point);
        let [dq, db, ds, dv] = self.diff.map(Interval::point);
        let [a, z] = self.terminal.map(Interval::point);
        let [da, dz] = self.end_delta.map(Interval::point);
        // Variation of constants. Use contraction for Q, never exp(||Q||).
        let first = a.add(b)?;
        let second = z.add(s)?.add(b.mul(first)?.scale(2.)?)?;
        let e = da.add(dq.mul(first)?)?.add(db)?;
        let h = dz
            .add(dq.mul(second)?)?
            .add(ds)?
            .add(db.mul(first)?.add(b.mul(e)?)?.scale(2.)?)?;
        Ok([e.upper, h.upper, dq.upper, dv.add(dq.mul(v)?)?.upper])
    }
}

fn changed(
    root: usize,
    link: &[usize],
    rows: &[RewardRow],
    before: &[RewardRow],
    end: &[Option<Cash>],
    prior: &[Option<Cash>],
    same_indicator: impl Fn(usize, usize) -> bool,
    t: Interval,
    dt: Interval,
    map: &[usize],
) -> Option<[f64; 4]> {
    let mut d = Change::default();
    let mut i = root;
    while i < rows.len() {
        let j = map[i];
        let prev = before.get(j)?;
        if !same_indicator(i, j) || !d.row(i, &rows[i], prev, t, dt, map).ok()? {
            return None;
        }
        d.endpoint(end[i]?, prior[j]?).ok()?;
        for edge in &rows[i].marks {
            let k = edge.target;
            if !fixed(&rows[k]) {
                continue;
            }
            let m = map[k];
            if !fixed(before.get(m)?) || !same_indicator(k, m) {
                return None;
            }
            d.endpoint(end[k]?, prior[m]?).ok()?;
        }
        i = link[i];
    }
    d.bounds().ok()
}

pub(super) fn open(state: &ModelState) -> f64 {
    f64::from((0..2).any(|side| {
        state.core.orders[side].is_some()
            || state.core.pending[side].is_some()
            || state.core.deferred[side].is_some()
            || state.core.unreported[side].is_some()
    }))
}

pub(super) fn solve(
    prior: Option<&PriorRows>,
    contract: &crate::contracts::Contract,
    physical: impl Fn(usize) -> ModelState,
    rows: &JointRows,
    end: &[Option<Cash>],
    time: [Interval; 3],
    tolerance: Cash,
    indicator: &[f64],
    stages: &mut ReleaseStages,
    work: &mut dyn SolverWork,
) -> Result<Output> {
    let clock = &time[..if time[1] == time[2] { 2 } else { 3 }];
    let full = |target, stages: &mut ReleaseStages, work: &mut dyn SolverWork| {
        uniformize_grid_with(
            rows,
            end,
            clock,
            target,
            Default::default(),
            Some(indicator),
            stages,
            work,
        )
    };
    let cold = |stages: &mut ReleaseStages, work: &mut dyn SolverWork| full(tolerance, stages, work);
    let Some(old) = prior else { return cold(stages, work) };
    let Some(data) = old
        .carry
        .as_ref()
        .filter(|c| c.nodes.iter().all(|node| node.poisson.within(tolerance)))
    else {
        return cold(stages, work);
    };
    let marked = rows.reward_rows()?;
    let n = marked.len();
    let cost = n.saturating_add(rows.column.len()).saturating_mul(5);
    let bytes = n.saturating_mul(std::mem::size_of::<(usize, usize, usize, bool, Option<[f64; 4]>)>());
    if cost >= work.remaining() || work.memory_left().is_some_and(|left| left <= bytes as u64) {
        return cold(stages, work);
    }
    work.reserve(bytes)?;
    work.charge(cost)?;
    let shift = (n == data.terminal.len() && n != 0)
        .then(|| {
            let current = physical(0).core.economic_bbo_atoms?;
            let prior = old.representatives.nodes[0].state().core.economic_bbo_atoms?;
            let tick_atoms = contract.units().tick;
            let ticks = prior[0].checked_sub(current[0])?.checked_div(tick_atoms)?;
            (ticks != 0).then_some(crate::control::kernel::joint_fill::PriceShift { ticks, tick_atoms })
        })
        .flatten();
    let mut map: Vec<usize> = (0..n)
        .map(|i| {
            let mut state = physical(i);
            if let Some(dx) = shift {
                let Ok(core) = dx.state(state.core, contract) else {
                    return usize::MAX;
                };
                state.core = core;
            }
            old.representatives
                .index(&state)
                .filter(|&j| old.representatives.nodes[j].state() == state)
                .unwrap_or(usize::MAX)
        })
        .collect();
    if n == data.terminal.len() {
        // The changed-law comparison needs a bijection, even if a move
        // in the book has changed every absolute physical key.
        let mut seen = vec![false; n];
        for &j in &map {
            if j != usize::MAX {
                if seen[j] {
                    return cold(stages, work);
                }
                seen[j] = true;
            }
        }
        let mut free = (0..n).filter(|&i| !seen[i]);
        for j in &mut map {
            if *j == usize::MAX {
                *j = free.next().ok_or("invalid row permutation")?;
            }
        }
    }
    let mut parent: Vec<_> = (0..n).collect();
    let mut link = vec![n; n];
    components(marked, &mut parent, &mut link);
    let before = old.rows.reward_rows()?;
    let mut dt = 0.0_f64;
    for (a, b) in time.into_iter().zip(data.time) {
        if a != b {
            dt = dt.max(mag(a.sub(b)?));
        }
    }
    let t = Interval::point(time[0].upper.max(data.time[0].upper));
    let dt = Interval::point(dt);
    let mut reuse = vec![None; n];
    let mut maximum = [0.0_f64; 4];
    let mut count = 0;
    let mut solve_target = tolerance;
    for i in 0..n {
        if fixed(&marked[i]) {
            continue;
        }
        stages.compared_rows += 1;
        let root = parent[i];
        if i == root {
            let same = |u: usize, v: usize| indicator[u] == open(&old.representatives.nodes[v].state());
            reuse[i] = changed(root, &link, marked, before, end, &data.terminal, same, t, dt, &map).filter(|&e| {
                let ok = data
                    .nodes
                    .iter()
                    .all(|node| node.poisson.with_change(e).is_ok_and(|error| error.within(tolerance)));
                // A small measured perturbation can fail only because
                // the preceding quadrature used the remaining budget.
                // On recomputation leave this much headroom for the
                // next change. Never increase either error target.
                if !ok && e[0] < tolerance.mean.lower && e[1] < tolerance.second.lower {
                    for (cap, original, used) in [
                        (&mut solve_target.mean, tolerance.mean, e[0]),
                        (&mut solve_target.second, tolerance.second, e[1]),
                    ] {
                        let left = (original.lower - used).next_down();
                        if used > 0. && left > 0. {
                            *cap = cap.min(Interval::point(left));
                        }
                    }
                }
                ok
            });
        }
        if let Some(e) = reuse[root] {
            for k in 0..4 {
                maximum[k] = maximum[k].max(e[k]);
            }
            if e != [0.; 4] {
                stages.changed_rows += 1;
            }
            count += 1;
        }
    }
    stages.reserved_for_change = solve_target != tolerance;
    if count == 0 {
        return full(solve_target, stages, work);
    }
    let zero = Interval::point(0.);
    // Reuse the component lists as a support mask. Don't project leaves
    // belonging only to already certified components into the fresh solve.
    link.fill(0);
    for (i, row) in marked.iter().enumerate() {
        if fixed(row) || reuse[parent[i]].is_some() {
            continue;
        }
        link[i] = 1;
        for edge in &row.marks {
            link[edge.target] = 1;
        }
    }
    let size = link.iter().sum();
    reserve_solver_items::<(usize, Option<Cash>, f64)>(work, size)?;
    let mut fresh = Vec::with_capacity(size);
    fresh.extend((0..n).filter(|&i| link[i] != 0));
    reserve_solver_items::<(Option<SideColumns>, [Option<Cash>; 2])>(work, n)?;
    let mut cols = vec![None; n];
    let mut grid: Vec<_> = data
        .nodes
        .iter()
        .rev()
        .map(|node| (vec![None; n], node.poisson))
        .collect();
    for (_, err) in &mut grid {
        *err = err.with_change(maximum)?;
    }
    for i in 0..n {
        if fixed(&marked[i]) && link[i] == 0 {
            for (column, _) in &mut grid {
                column[i] = end[i];
            }
            cols[i] = Some([Interval::point(indicator[i]), zero]);
            continue;
        }
        let Some(e) = reuse[parent[i]] else {
            continue;
        };
        let band = |k: usize| Interval::new(-e[k], e[k]);
        let j = map[i];
        if let Some([g, v]) = data.sides[j] {
            cols[i] = Some([g.add(band(2)?)?.probability()?, v.add(band(3)?)?.max(zero)]);
        }
        for (node, (column, _)) in data.nodes.iter().rev().zip(&mut grid) {
            if let Some(x) = node.moments[j] {
                column[i] = Some(Cash {
                    mean: x.mean.add(band(0)?)?,
                    second: x.second.add(band(1)?)?.max(zero),
                });
            }
        }
    }
    if !fresh.is_empty() {
        let operator = rows.restrict(&fresh, work)?;
        let terminal: Vec<_> = fresh.iter().map(|&i| end[i]).collect();
        let g: Vec<_> = fresh.iter().map(|&i| indicator[i]).collect();
        let (local, side) = uniformize_grid_with(
            &operator,
            &terminal,
            clock,
            solve_target,
            Default::default(),
            Some(&g),
            stages,
            work,
        )?;
        for ((column, bound), (values, error)) in grid.iter_mut().zip(local) {
            *bound = bound.hull(error);
            for (i, &j) in fresh.iter().enumerate() {
                column[j] = values[i];
            }
        }
        let local = side.ok_or("missing incremental volume")?;
        for (i, &j) in fresh.iter().enumerate() {
            cols[j] = local[i];
        }
    }
    // In debug fixtures independently propagate the *same* operator.
    // Changing the search prefix would compare different problems.
    #[cfg(all(debug_assertions, feature = "test-fixtures"))]
    {
        let mut units = usize::MAX;
        let (reference, side) = cold(&mut ReleaseStages::default(), &mut units)?;
        let overlaps = |a: Interval, b: Interval| a.lower <= b.upper && b.lower <= a.upper;
        for ((values, _), (check, _)) in grid.iter().zip(reference) {
            for (&v, c) in values.iter().zip(check) {
                assert_eq!(v.is_some(), c.is_some());
                if let (Some(x), Some(y)) = (v, c) {
                    // Both columns already include the Poisson remainder.
                    assert!(overlaps(x.mean, y.mean));
                    assert!(overlaps(x.second, y.second));
                }
            }
        }
        for (&v, c) in cols.iter().zip(side.unwrap()) {
            assert_eq!(v.is_some(), c.is_some());
            if let (Some(x), Some(y)) = (v, c) {
                assert!(overlaps(x[0], y[0]) && overlaps(x[1], y[1]));
            }
        }
    }
    stages.residual_rows += count;
    Ok((grid, Some(cols)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::value::reward_moments::RewardEdge;

    #[test]
    fn changed_rate_bound_covers_exact_poisson_response() {
        let z = Interval::point(0.);
        let mut row = RewardRow {
            price: None,
            flow: z,
            marks: vec![],
        };
        let mut mark = RewardEdge::new(1);
        mark.absorb(1., Interval::point(2.)).unwrap();
        mark.maker = Interval::point(100.);
        row.marks.push(mark);
        let mut new = row.clone();
        new.marks[0].absorb(0.01, Interval::point(2.)).unwrap();
        new.marks[0].maker = Interval::point(101.);
        let mut d = Change::default();
        assert!(d.row(0, &new, &row, Interval::point(1.), z, &[0, 1]).unwrap());
        let e = d.bounds().unwrap();
        let delta = (-1_f64).exp() - (-1.01_f64).exp();
        for (bound, scale) in e.into_iter().zip([2., 4., 1., 100.]) {
            assert!(bound >= scale * delta);
        }
    }

    #[test]
    fn one_changed_edge_perturbs_its_component_but_not_a_shared_exit() {
        let z = Interval::point(0.0);
        let mut rows: Vec<_> = (0..5)
            .map(|_| RewardRow {
                price: None,
                flow: z,
                marks: vec![],
            })
            .collect();
        for (i, j) in [(0, 1), (1, 4), (2, 3), (3, 4)] {
            let mut mark = RewardEdge::new(j);
            mark.absorb(1.0, z).unwrap();
            rows[i].marks.push(mark);
        }
        let map = [2, 3, 0, 1, 4];
        let now = [Some(Cash::deterministic(z).unwrap()); 5];
        let mut old = rows.clone();
        let check = |prior: &[RewardRow], before: &[Option<Cash>]| {
            let mut link = [5; 5];
            components(&rows, &mut [0, 1, 2, 3, 4], &mut link);
            [0, 2]
                .into_iter()
                .filter(|&i| {
                    changed(
                        i,
                        &link,
                        &rows,
                        prior,
                        &now,
                        before,
                        |_, _| true,
                        Interval::point(1.),
                        z,
                        &map,
                    ) == Some([0.; 4])
                })
                .count()
                * 2
        };
        assert_eq!(check(&old, &now), 4);
        old[3].marks[0].maker = Interval::point(1.0);
        assert_eq!(check(&old, &now), 2);
        let mut changed = now;
        changed[4] = Some(Cash::deterministic(Interval::point(1.0)).unwrap());
        assert_eq!(check(&old, &changed), 0);
    }
}
