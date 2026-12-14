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

// A different physical index is harmless. No implicit assumptions about
// the direction of the price move or the ordering of the marked edges.
fn same_row(row: &RewardRow, old: &RewardRow, map: &[usize]) -> bool {
    row.price == old.price && row.flow == old.flow && row.marks.len() == old.marks.len()
        && row.marks.iter().all(|e| {
            let to = map[e.target];
            old.marks.binary_search_by_key(&to, |x| x.target).ok().is_some_and(|k| {
                let v = &old.marks[k];
                e.rate == v.rate && e.first == v.first && e.second == v.second
                    && e.maker == v.maker && e.common_cash == v.common_cash
            })
        })
}

// Remove every changing dynamic component. Fixed exits are inputs. A
// shared stationary leaf never connects two otherwise independent solves.
fn partition(rows: &[RewardRow], old: &[RewardRow], map: &[usize], terminal: &[Option<Cash>],
    before: &[Option<Cash>], parent: &mut [usize], reuse: &mut [bool]) -> usize {
    let fixed = |r: &RewardRow| r.marks.is_empty() && r.flow == Interval::point(0.);
    for (i, row) in rows.iter().enumerate() {
        for edge in &row.marks {
            if fixed(&rows[edge.target]) { continue; }
            let a = super::residual::root(parent, i);
            let b = super::residual::root(parent, edge.target);
            parent[a.max(b)] = a.min(b);
        }
    }
    for i in 0..rows.len() {
        parent[i] = super::residual::root(parent, i);
    }
    let equal = |i: usize| before.get(map[i]).is_some_and(|t| t.is_some() && *t == terminal[i]);
    for (i, row) in rows.iter().enumerate() {
        let root = parent[i];
        if !reuse[root] { continue; }
        if fixed(row) || !equal(i) || !same_row(row, &old[map[i]], map)
            || row.marks.iter().any(|e| fixed(&rows[e.target])
                && (!equal(e.target) || !fixed(&old[map[e.target]])))
        { reuse[root] = false; }
    }
    parent.iter().filter(|&&p| reuse[p]).count()
}

pub(super) fn solve(
    prior: Option<&PriorRows>, physical: impl Fn(usize) -> ModelState,
    rows: &JointRows, end: &[Option<Cash>], time: [Interval; 3], tolerance: Cash,
    indicator: &[f64], stages: &mut ReleaseStages, work: &mut dyn SolverWork,
) -> Result<Output> {
    let clock = &time[..if time[1] == time[2] { 2 } else { 3 }];
    let cold = |stages: &mut ReleaseStages, work: &mut dyn SolverWork| {
        uniformize_grid_with(rows, end, clock, tolerance, Default::default(), Some(indicator), stages, work)
    };
    let Some(old) = prior else { return cold(stages, work) };
    let Some(data) = old.carry.as_ref().filter(|c| c.time == time &&
        c.nodes.iter().all(|node| node.poisson.within(tolerance))) else { return cold(stages, work) };
    let marked = rows.reward_rows()?;
    let n = marked.len();
    let cost = n.saturating_mul(3).saturating_add(rows.column.len().saturating_mul(2));
    let bytes = n.saturating_mul(std::mem::size_of::<(usize, usize, bool)>());
    if cost >= work.remaining() || work.memory_left().is_some_and(|left| left <= bytes as u64) {
        return cold(stages, work);
    }
    work.reserve(bytes)?;
    work.charge(cost)?;
    let map: Vec<usize> = (0..n).map(|i| {
        let state = physical(i);
        old.representatives.index(&state).filter(|&j| old.representatives.nodes[j].state() == state)
            .unwrap_or(usize::MAX)
    }).collect();
    let mut parent: Vec<_> = (0..n).collect();
    let mut reuse = vec![true; n];
    let count = partition(marked, old.rows.reward_rows()?, &map, end, &data.terminal, &mut parent, &mut reuse);
    if count == 0 { return cold(stages, work); }

    // Current physical identity also fixes the unresolved indicator. All
    // time nodes are recalculated at the reader's wealth after scattering.
    reserve_solver_items::<(usize, Option<Cash>, f64)>(work, n-count)?;
    let fresh: Vec<_> = (0..n).filter(|&i| !reuse[parent[i]]).collect();
    reserve_solver_items::<(Option<SideColumns>, [Option<Cash>; 2])>(work, n)?;
    let mut cols = vec![None; n];
    let mut grid: Vec<_> = data.nodes.iter().rev().map(|node| (vec![None; n], node.poisson)).collect();
    for i in 0..n {
        if !reuse[parent[i]] { continue; }
        let j = map[i];
        cols[i] = data.sides[j];
        for (node, (column, _)) in data.nodes.iter().rev().zip(&mut grid) {
            column[i] = node.moments[j];
        }
    }
    if fresh.iter().all(|&i| marked[i].marks.is_empty() && marked[i].flow == Interval::point(0.0)) {
        for i in fresh {
            for (column, _) in &mut grid { column[i] = end[i]; }
            cols[i] = Some([Interval::point(indicator[i]), Interval::point(0.0)]);
        }
    } else {
        let operator = rows.restrict(&fresh, work)?;
        let terminal: Vec<_> = fresh.iter().map(|&i| end[i]).collect();
        let g: Vec<_> = fresh.iter().map(|&i| indicator[i]).collect();
        let (local, side) = uniformize_grid_with(&operator, &terminal, clock, tolerance,
            Default::default(), Some(&g), stages, work)?;
        for ((column, bound), (values, error)) in grid.iter_mut().zip(local) {
            *bound = bound.hull(error);
            for (i, &j) in fresh.iter().enumerate() { column[j] = values[i]; }
        }
        let local = side.ok_or("missing incremental volume")?;
        for (i, &j) in fresh.iter().enumerate() { cols[j] = local[i]; }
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
                    // Each solve may leave its own certified Poisson tail.
                    let meet = |x: Interval, y: Interval, t: Interval| -> Result<bool> {
                        let e = Interval::new(-t.upper, t.upper)?;
                        Ok(overlaps(x.add(e)?, y.add(e)?))
                    };
                    assert!(meet(x.mean, y.mean, tolerance.mean)?);
                    assert!(meet(x.second, y.second, tolerance.second)?);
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
    fn one_changed_edge_invalidates_its_component_but_not_a_shared_exit() {
        let z = Interval::point(0.0);
        let mut rows: Vec<_> = (0..5).map(|_| RewardRow { price: None, flow: z, marks: vec![] }).collect();
        for (i, j) in [(0, 1), (1, 4), (2, 3), (3, 4)] {
            let mut mark = RewardEdge::new(j);
            mark.absorb(1.0, z).unwrap();
            rows[i].marks.push(mark);
        }
        let map = [2, 3, 0, 1, 4];
        let now = [Some(Cash::deterministic(z).unwrap()); 5];
        let mut old = rows.clone();
        let check = |prior: &[RewardRow], before: &[Option<Cash>]| {
            partition(&rows, prior, &map, &now, before, &mut [0, 1, 2, 3, 4], &mut [true; 5])
        };
        assert_eq!(check(&old, &now), 4);
        old[3].marks[0].maker = Interval::point(1.0);
        assert_eq!(check(&old, &now), 2);
        let mut changed = now;
        changed[4] = Some(Cash::deterministic(Interval::point(1.0)).unwrap());
        assert_eq!(check(&old, &changed), 0);
    }
}
