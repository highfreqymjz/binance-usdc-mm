//! Local translation of a frozen, already priced segment. Only the sparse
//! reward action is shared. No approximate comparison or interpolation
//! across unexamined prices enters the certificate.
use super::reward_moments::{RewardEdge, RewardMoments, RewardRow};
use crate::{Result, control::{interval::Interval, inventory::{SolverWork, reserve_solver_items}}};
use std::hash::{Hash, Hasher};

// The constant coefficients a0, b0 live in the ordinary moment buffers.
// o is the bid displacement in integer price atoms, not ticks or money.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Slopes {
    a1: Interval,
    b1: Interval,
    b2: Interval,
}

impl Slopes {
    fn zero() -> Self {
        let zero = Interval::point(0.0);
        Self { a1: zero, b1: zero, b2: zero }
    }

    fn read(self, base: RewardMoments, o: Interval) -> Result<RewardMoments> {
        Ok(RewardMoments {
            mean: base.mean.add(o.mul(self.a1)?)?,
            second: base.second.add(o.mul(self.b1.add(o.mul(self.b2)?)?)?)?,
        })
    }
}

struct Family {
    source: usize,
    example: usize,
    // One certified slope per aggregate edge, including real self marks.
    cash: Vec<Interval>,
    flow: Interval,
    varying: bool,
    current: Slopes,
    next: Slopes,
}

pub(super) struct PriceQuotient {
    // For each row, its family or usize::MAX. The representative is the
    // first member. All absolute targets remain addressable in current.
    index: Vec<usize>,
    families: Vec<Family>,
}

fn displacement(base: &RewardRow, row: &RewardRow) -> Option<i128> {
    let (Some([bid, ask]), q) = base.price? else { return None };
    let (Some([b, a]), lots) = row.price? else { return None };
    let d = i128::from(b) - i128::from(bid);
    (lots == q && i128::from(a) - i128::from(ask) == d).then_some(d)
}

fn secant(x: Interval, y: Interval, d: i128) -> Option<Interval> {
    let delta = if d > 0 { y.sub(x) } else { x.sub(y) }.ok()?;
    delta.div_positive(Interval::from_integer(d.abs())).ok()
}

/// Discrete support only. If D,S agree, use them unchanged (including
/// arbitrary mixtures). Otherwise every mark must carry the same cash
/// enclosure on its respective edge. This certifies D(o)=D+Rc₁o and
/// S(o)=S+2Dc₁o+Rc₁²o² without assuming a deterministic mixed mark.
fn cash_slope(a: &RewardEdge, b: &RewardEdge, d: i128) -> Option<Interval> {
    if a.first == b.first && a.second == b.second { return Some(Interval::point(0.0)); }
    secant(a.common_cash?, b.common_cash?, d)
}

impl PriceQuotient {
    pub(super) fn build(
        rows: &[RewardRow], terminal: &[RewardMoments], indicator: Option<&[f64]>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        use crate::control::inventory::{vec_heap, with_workspace};
        with_workspace(work, |result: &Self| {
            result.families.iter().fold(vec_heap(&result.index).saturating_add(vec_heap(&result.families)),
                |bytes, family| bytes.saturating_add(vec_heap(&family.cash)))
        }, |work| Self::build_inner(rows, terminal, indicator, work))
    }

    fn build_inner(
        rows: &[RewardRow], terminal: &[RewardMoments], indicator: Option<&[f64]>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let n = rows.len();
        reserve_solver_items::<(usize, usize, (u64, usize))>(work, n)?;
        let mut index = vec![usize::MAX; n];
        let mut families = Vec::<Family>::new();
        // At most one anchor per input row. Keep the complete hash in
        // each link so bucket collisions cannot hide another anchor.
        let mut heads = vec![usize::MAX; n];
        let mut candidates = vec![(0u64, usize::MAX); n];
        for (i, row) in rows.iter().enumerate() {
            let Some((Some([bid, ask]), lots)) = row.price else { continue };
            work.charge(1 + row.marks.len())?;
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            (i128::from(ask) - i128::from(bid), lots, indicator.map(|g| g[i].to_bits())).hash(&mut hash);
            for e in &row.marks {
                (e.rate.to_bits(), e.rate_bounds.lower.to_bits(), e.rate_bounds.upper.to_bits(), e.target == i, e.common_cash.is_some()).hash(&mut hash);
            }
            let hash = hash.finish();
            let head = &mut heads[hash as usize % n];
            let mut source = *head;
            while source != usize::MAX && candidates[source].0 != hash {
                work.charge(1)?;
                source = candidates[source].1;
            }
            if source == usize::MAX {
                candidates[i] = (hash, *head);
                *head = i;
                continue;
            }
            let base = &rows[source];
            let Some(d) = displacement(base, row).filter(|&d| d != 0) else { continue };
            if base.marks.len() != row.marks.len()
                || indicator.is_some_and(|g| g[source] != g[i]) { continue; }
            let flow = if base.flow == row.flow { Interval::point(0.0) } else {
                let Some(g) = secant(base.flow, row.flow, d) else { continue };
                g
            };
            let id = index[source];
            // Every actual anchor, including interior fee, margin, Mark,
            // filter and Funding breakpoints, has already been evaluated.
            // Edges either reset to one absolute target or move with o.
            let compatible = base.marks.iter().zip(&row.marks).enumerate().all(|(k, (a, b))| {
                if a.rate != b.rate || a.rate_bounds != b.rate_bounds || (indicator.is_some() && a.maker != b.maker) || (a.target == source) != (b.target == i) { return false; }
                if a.target != b.target && displacement(&rows[a.target], &rows[b.target]) != Some(d) { return false; }
                let Some(slope) = cash_slope(a, b, d) else { return false };
                if id == usize::MAX { return true; }
                let other = &rows[families[id].example].marks[k];
                (a.target == b.target) == (a.target == other.target) && families[id].cash[k] == slope
            });
            if !compatible { continue; }
            let end = terminal[source];
            // Discrete terminal polynomial. The residual b1 is
            // measured from the actual second moment (including the
            // Funding cross term), never inferred from the mean alone.
            // Every further member must reproduce all three slopes.
            let initial = if terminal[i] == end {
                Slopes::zero()
            } else {
                let Some(a1) = secant(end.mean, terminal[i].mean, d) else { continue };
                let Some(second) = secant(end.second, terminal[i].second, d) else { continue };
                let Ok(b2) = a1.square() else { continue };
                let Ok(b1) = b2.mul(Interval::from_integer(d)).and_then(|v| second.sub(v)) else { continue };
                Slopes { a1, b1, b2 }
            };
            if id == usize::MAX {
                crate::control::inventory::reserve_push(work, &mut families, "price family allocation failed")?;
                reserve_solver_items::<Interval>(work, base.marks.len())?;
                let mut cash = Vec::with_capacity(base.marks.len());
                for (a, b) in base.marks.iter().zip(&row.marks) {
                    cash.push(cash_slope(a, b, d).ok_or("lost affine cash certificate")?);
                }
                index[source] = families.len();
                families.push(Family { source, example: i, cash, flow, varying: false, current: initial, next: Slopes::zero() });
            } else if families[id].current != initial || families[id].flow != flow { continue; }
            index[i] = index[source];
        }
        let scratch = crate::control::inventory::vec_heap(&candidates)
            .saturating_add(crate::control::inventory::vec_heap(&heads));
        drop((candidates, heads));
        work.release_scratch(scratch);
        // Reverse dependencies compute the closed subset in one pass
        // over member edges plus one visit per invalidated dependency.
        let count = families.len();
        reserve_solver_items::<(Vec<usize>, usize, bool)>(work, count)?;
        let mut parents = vec![Vec::new(); count];
        let mut broken = vec![false; count];
        let mut pending = Vec::with_capacity(count);
        for (i, &id) in index.iter().enumerate() {
            if id == usize::MAX || families[id].source == i || broken[id] { continue; }
            let base = &rows[families[id].source];
            work.charge(1 + base.marks.len())?;
            for (a, b) in base.marks.iter().zip(&rows[i].marks) {
                if a.target == b.target { continue; }
                let dep = index[a.target];
                if dep == usize::MAX || dep != index[b.target] {
                    broken[id] = true;
                    pending.push(id);
                    break;
                }
                if dep != id && parents[dep].last() != Some(&id) {
                    let list = &mut parents[dep];
                    crate::control::inventory::reserve_push(work, list, "price dependency allocation failed")?;
                    list.push(id);
                }
            }
        }
        while let Some(id) = pending.pop() {
            work.charge(parents[id].len().saturating_add(1))?;
            for &parent in &parents[id] {
                if !std::mem::replace(&mut broken[parent], true) { pending.push(parent); }
            }
        }
        // A family with constant terminal and cash stays constant in
        // price unless a translated successor can introduce a slope.
        for (id, family) in families.iter_mut().enumerate() {
            if !broken[id] && (family.flow != Interval::point(0.0) || family.current != Slopes::zero() ||
                family.cash.iter().any(|&s| s != Interval::point(0.0)))
            {
                family.varying = true;
                pending.push(id);
            }
        }
        while let Some(id) = pending.pop() {
            work.charge(parents[id].len().saturating_add(1))?;
            for &parent in &parents[id] {
                if !broken[parent] && !std::mem::replace(&mut families[parent].varying, true) {
                    pending.push(parent);
                }
            }
        }
        // Renumber only the surviving families. A rejected proposal costs
        // no edge scan or coefficient storage in the Poisson loop.
        pending.resize(count, usize::MAX);
        let mut kept = 0;
        for id in 0..count {
            if !broken[id] { pending[id] = kept; kept += 1; }
        }
        for id in &mut index {
            if *id != usize::MAX { *id = pending[*id]; }
        }
        let mut rejected = broken.into_iter();
        families.retain(|_| rejected.next() == Some(false));
        Ok(Self { index, families })
    }

    pub(super) fn source(&self, i: usize) -> usize {
        self.families.get(self.index[i]).map_or(i, |family| family.source)
    }

    pub(super) fn accumulator(&self, work: &mut dyn SolverWork) -> Result<Vec<Slopes>> {
        let n = self.families.iter().filter(|f| f.varying).count();
        reserve_solver_items::<Slopes>(work, n)?;
        Ok(vec![Slopes::zero(); n])
    }

    pub(super) fn accumulate(&self, sums: &mut [Slopes], weight: Interval) -> Result<()> {
        for (sum, family) in sums.iter_mut().zip(self.families.iter().filter(|f| f.varying)) {
            let t = family.current;
            sum.a1 = sum.a1.add(t.a1.mul(weight)?)?;
            sum.b1 = sum.b1.add(t.b1.mul(weight)?)?;
            sum.b2 = sum.b2.add(t.b2.mul(weight)?)?;
        }
        Ok(())
    }

    /// Restore only after summing a node. Absolute tail errors are added
    /// afterwards, so they are never multiplied by an anchor displacement.
    pub(super) fn restore(&mut self, rows: &[RewardRow], sums: &[Slopes], values: &mut [RewardMoments]) -> Result<()> {
        if self.families.is_empty() { return Ok(()); }
        for (sum, family) in sums.iter().zip(self.families.iter_mut().filter(|f| f.varying)) {
            // next is scratch until the following advance.
            family.next = *sum;
        }
        for i in 0..rows.len() {
            let source = self.source(i);
            if source == i { continue; }
            let family = &self.families[self.index[i]];
            values[i] = if family.varying {
                let d = displacement(&rows[source], &rows[i]).ok_or("invalid price family")?;
                family.next.read(values[source], Interval::from_integer(d))?
            } else { values[source] };
        }
        Ok(())
    }

    /// Propagate the three nonconstant coefficients alongside the two
    /// ordinary constant terms. For a moving successor j its argument is
    /// o+d. The constant terms have already read j at d. Only b1 needs
    /// the derivative correction 2d b2. A reset reads j at a fixed price.
    pub(super) fn advance(
        &mut self, rows: &[RewardRow], current: &[RewardMoments], next: &mut [RewardMoments],
        uniform: Interval, work: &mut dyn SolverWork,
    ) -> Result<()> {
        if self.families.is_empty() { return Ok(()); }
        let zero = Interval::point(0.0);
        for id in 0..self.families.len() {
            let family = &self.families[id];
            if !family.varying { continue; }
            let i = family.source;
            work.charge(1 + rows[i].marks.len())?;
            let own = family.current;
            let mut out = Slopes::zero();
            let mut exit = zero;
            for ((a, b), &c) in rows[i].marks.iter().zip(&rows[family.example].marks).zip(&family.cash) {
                let r = a.rate_bounds;
                let mut t = Slopes::zero();
                if a.target != b.target {
                    let dest = &self.families[self.index[a.target]];
                    let d = displacement(&rows[dest.source], &rows[a.target]).ok_or("invalid lifted destination")?;
                    t = dest.current;
                    t.b1 = t.b1.add(t.b2.mul(Interval::from_integer(d))?.scale(2.0)?)?;
                }
                // At a true self jump only the transport cancels. Even
                // when target family == source family a moved anchor
                // retains its full transport and the 2d b₂ correction.
                if a.target != i {
                    exit = exit.add(r)?;
                    out.a1 = out.a1.add(r.mul(t.a1)?)?;
                    out.b1 = out.b1.add(r.mul(t.b1)?)?;
                    out.b2 = out.b2.add(r.mul(t.b2)?)?;
                }
                out.a1 = out.a1.add(r.mul(c)?)?;
                out.b1 = out.b1.add(a.first.mul(t.a1.add(c)?)?
                    .add(r.mul(c)?.mul(current[a.target].mean)?)?.scale(2.0)?)?;
                out.b2 = out.b2.add(r.mul(c.mul(t.a1)?.scale(2.0)?.add(c.square()?)?)?)?;
            }
            out.a1 = out.a1.add(family.flow)?;
            out.b1 = out.b1.add(rows[i].flow.mul(own.a1)?
                .add(family.flow.mul(current[i].mean)?)?.scale(2.0)?)?;
            out.b2 = out.b2.add(family.flow.mul(own.a1)?.scale(2.0)?)?;
            let idle = Interval::point(1.0).sub(exit.div_positive(uniform)?)?.max(zero);
            let step = |x: Interval, y: Interval| x.mul(idle)?.add(y.div_positive(uniform)?);
            self.families[id].next = Slopes {
                a1: step(own.a1, out.a1)?, b1: step(own.b1, out.b1)?, b2: step(own.b2, out.b2)?,
            };
        }
        for family in &mut self.families { family.current = family.next; }
        for i in 0..rows.len() {
            let source = self.source(i);
            if source == i { continue; }
            if !self.families[self.index[i]].varying { next[i] = next[source]; continue; }
            let d = displacement(&rows[source], &rows[i]).ok_or("invalid price family")?;
            next[i] = self.families[self.index[i]].current.read(next[source], Interval::from_integer(d))?;
        }
        Ok(())
    }
}
