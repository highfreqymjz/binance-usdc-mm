//! Old columns propose a chord, never a value or a qualification.
//! On normalized time z in [0,1] its defect d - T F(x0 + z d) is affine.
//! The stochastic semigroup contracts the infinity norm. With zero initial
//! error the first and indicator errors are at most z R1 and z Rg. The
//! second error is at most z R2 + z² T ||B|| R1 (integrate 2 B e1).
use super::*;
use crate::control::value::reward_moments::{
    PoissonMomentError, RewardMoments, RewardRow, uniformize_grid_with,
};

type Columns = [Interval; 4];
type Grid = Vec<(Vec<Option<RewardMoments>>, PoissonMomentError)>;

pub(super) fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn defect(i: usize, row: &RewardRow, start: &[Columns], delta: &[Columns], t: Interval)
    -> Result<[f64; 5]>
{
    let mag = |x: Interval| x.lower.abs().max(x.upper.abs());
    let mut bounds = [0.0_f64; 5];
    for end in [false, true] {
        let at = |j: usize| -> Result<Columns> {
            let mut x = start[j];
            if end {
                for k in 0..4 { x[k] = x[k].add(delta[j][k])?; }
            }
            Ok(x)
        };
        let x = at(i)?;
        let mut f = [row.flow, row.flow.mul(x[0])?.scale(2.0)?, Interval::point(0.0), Interval::point(0.0)];
        let mut coupling = Interval::point(mag(row.flow));
        for edge in &row.marks {
            let y = at(edge.target)?;
            if edge.target != i {
                for k in 0..4 {
                    f[k] = f[k].add(y[k].sub(x[k])?.mul(edge.rate_bounds)?)?;
                }
            }
            f[0] = f[0].add(edge.first)?;
            f[1] = f[1].add(edge.first.mul(y[0])?.scale(2.0)?)?.add(edge.second)?;
            f[3] = f[3].add(edge.maker)?;
            coupling = coupling.add(Interval::point(mag(edge.first)))?;
        }
        for k in 0..4 {
            bounds[k] = bounds[k].max(mag(delta[i][k].sub(t.mul(f[k])?)?));
        }
        bounds[4] = t.mul(coupling)?.upper;
    }
    Ok(bounds)
}

/// Partition by current dependencies, including cash-only marks. Re-solve
/// only rejected components. No row number survives a change of cut.
pub(super) fn propagate(
    old: Option<&ReleasedTable>, physical: impl Fn(usize) -> ModelState, rows: &JointRows,
    terminal: &[Option<RewardMoments>], times: &[Interval], tolerance: RewardMoments,
    inherited: PoissonMomentError, indicator: &[f64], stages: &mut ReleaseStages,
    work: &mut dyn SolverWork,
) -> Result<(Grid, Option<Vec<Option<crate::control::local::SideColumns>>>)> {
    crate::control::inventory::with_workspace(work, crate::control::value::reward_moments::grid_bytes, |work| {
        inner(old, physical, rows, terminal, times, tolerance, inherited, indicator, stages, work)
    })
}

fn inner(
    old: Option<&ReleasedTable>, physical: impl Fn(usize) -> ModelState, rows: &JointRows,
    terminal: &[Option<RewardMoments>], times: &[Interval], tolerance: RewardMoments,
    inherited: PoissonMomentError, indicator: &[f64], stages: &mut ReleaseStages,
    work: &mut dyn SolverWork,
) -> Result<(Grid, Option<Vec<Option<crate::control::local::SideColumns>>>)> {
    let full = |stages: &mut ReleaseStages, work: &mut dyn SolverWork|
        uniformize_grid_with(rows, terminal, times, tolerance, inherited, Some(indicator), stages, work);
    let Some(table) = old else { return full(stages, work) };
    let t = *times.last().ok_or("empty moment grid")?;
    let Some(piece) = table.pieces.iter().min_by(|a,b| {
        let gap = |p: &ReleasedPiece| ((p.end_ns - p.start_ns) as f64 / 1e9 - t.midpoint()).abs();
        gap(a).total_cmp(&gap(b))
    }) else { return full(stages, work) };
    let prior = &piece.moments;
    let Some(last) = prior.nodes.last() else { return full(stages, work) };
    let marked = rows.reward_rows()?;
    let n = marked.len();
    let edges = marked.iter().fold(0usize, |v,r| v.saturating_add(r.marks.len()));
    let cost = n.saturating_add(edges).saturating_mul(3);
    let bytes = n.saturating_mul(std::mem::size_of::<(usize, Columns, Columns, [f64;5], bool)>());
    if cost >= work.remaining() || work.memory_left().is_some_and(|m| m <= bytes as u64) {
        return full(stages, work);
    }
    work.reserve(bytes)?;
    work.charge(cost)?;
    // Exact stationary leaves are fixed inputs. Two candidates sharing
    // the same settled leaf need not pass or fail together. Keep leaves
    // in the restricted operator so every fresh projection stays closed.
    let fixed = |j: usize| terminal[j].is_some() && marked[j].marks.is_empty()
        && marked[j].flow == Interval::point(0.0);
    let mut parent: Vec<_> = (0..n).collect();
    for (i,row) in marked.iter().enumerate() {
        for edge in &row.marks {
            if fixed(edge.target) { continue; }
            let a = root(&mut parent, i);
            let b = root(&mut parent, edge.target);
            parent[a.max(b)] = a.min(b);
        }
    }
    for i in 0..n {
        let id = root(&mut parent, i);
        parent[i] = id;
    }
    let zero = Interval::point(0.0);
    let mut start = vec![[zero;4]; n];
    let mut delta = vec![[zero;4]; n];
    let mut matched = vec![false; n];
    let mut bounds = vec![[0.0_f64;5]; n];
    for i in 0..n {
        let Some(m) = terminal[i] else { bounds[parent[i]][0] = f64::INFINITY; continue };
        start[i] = [m.mean, m.second, Interval::point(indicator[i]), zero];
        if fixed(i) { continue; }
        let Some(j) = table.project(&physical(i)).and_then(|j| prior.rows[j]) else { continue };
        let (Some(end), Some(g)) = (last.moments[j], prior.unresolved[j]) else { continue };
        let maker = prior.maker_floor.get(j).copied().unwrap_or(0.);
        let target = [end.mean, end.second, g, Interval::point(maker)];
        delta[i] = std::array::from_fn(|k| Interval::point(target[k].midpoint() - start[i][k].midpoint()));
        matched[parent[i]] = true;
    }
    for (i,row) in marked.iter().enumerate() {
        let b = &mut bounds[parent[i]];
        if !matched[parent[i]] || !b[0].is_finite() { continue; }
        match defect(i, row, &start, &delta, t) {
            Ok(r) => {
                for k in 0..5 { b[k] = b[k].max(r[k]); }
                // Maxima can only rise. The final second-moment coupling
                // adds a nonnegative term. Recompute this component, but
                // keep testing the disconnected components for reuse.
                if b[0] > tolerance.mean.lower || b[1] > tolerance.second.lower {
                    matched[parent[i]] = false;
                }
            }
            Err(_) => b[0] = f64::INFINITY,
        }
    }
    for i in 0..n {
        if parent[i] != i { continue; }
        let b = &mut bounds[i];
        if !matched[i] || !b[0].is_finite() { matched[i] = false; continue; }
        b[1] = Interval::point(b[0]).scale(b[4]).and_then(|x| x.add(Interval::point(b[1])))
            .map_or(f64::INFINITY, |x| x.upper);
        matched[i] = b[0] <= tolerance.mean.lower && b[1] <= tolerance.second.lower;
    }
    let count = parent.iter().filter(|&&j| matched[j]).count();
    if count == 0 { return full(stages, work); }
    reserve_solver_items::<(usize, Option<RewardMoments>, f64)>(work, n-count)?;
    let fresh: Vec<_> = (0..n).filter(|&i| !matched[parent[i]]).collect();
    let mut grid = Vec::with_capacity(times.len());
    reserve_solver_items::<Option<crate::control::local::SideColumns>>(work, n)?;
    let mut unresolved = vec![None; n];
    for &time in times {
        reserve_solver_items::<Option<RewardMoments>>(work, n)?;
        work.charge(n)?;
        let mut column = vec![None; n];
        let z = time.div_positive(t)?.clamp(0.0, 1.0)?;
        for i in 0..n {
            if !matched[parent[i]] { continue; }
            let b = bounds[parent[i]];
            let read = |k: usize| start[i][k].add(z.mul(delta[i][k].add(Interval::new(-b[k], b[k])?)?)?);
            let m = RewardMoments { mean: read(0)?, second: read(1)?.max(zero) };
            if m.validate().is_err() { return full(stages, work); }
            column[i] = Some(m);
            // The volume column has its own defect; its width never gates cash.
            unresolved[i] = Some([read(2)?.clamp(0.0, 1.0)?, read(3)?.max(zero)]);
        }
        grid.push((column, inherited));
    }
    if fresh.iter().all(|&i| fixed(i)) {
        for &i in &fresh {
            for (column, _) in &mut grid { column[i] = terminal[i]; }
            unresolved[i] = Some([Interval::point(indicator[i]), zero]);
        }
    } else {
        let operator = rows.restrict(&fresh, work)?;
        let end: Vec<_> = fresh.iter().map(|&i| terminal[i]).collect();
        let g: Vec<_> = fresh.iter().map(|&i| indicator[i]).collect();
        let (local, pending) = uniformize_grid_with(&operator, &end, times, tolerance, inherited, Some(&g), stages, work)?;
        for ((global, tail), (part, error)) in grid.iter_mut().zip(local) {
            *tail = error;
            for (j,&i) in fresh.iter().enumerate() { global[i] = part[j]; }
        }
        let pending = pending.ok_or("missing local unresolved column")?;
        for (j,&i) in fresh.iter().enumerate() { unresolved[i] = pending[j]; }
    }
    stages.residual_rows = stages.residual_rows.saturating_add(count);
    Ok((grid, Some(unresolved)))
}
