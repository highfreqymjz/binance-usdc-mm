//! Cash and execution notional on a closed, plan-local marked chain.
//! Rows are the same aggregates as the production event reducer. All times
//! are seconds. A required missing successor is never treated as settlement.
pub use super::value::reward_moments::{RewardMoments as Cash, RewardRow as Row};
use super::{
    interval::Interval as I,
    inventory::{SolverWork, allocation_refused, reserve_solver_items},
    value::{
        PoissonTails,
        reward_moments::{RewardEdge, poisson_weight},
    },
};
use crate::Result;

fn z() -> I {
    I::point(0.0)
}
fn one() -> I {
    I::point(1.0)
}
fn mag(x: I) -> f64 {
    x.upper.abs().max(x.lower.abs())
}
fn band(radius: f64) -> Result<I> {
    I::new(-radius, radius)
}
fn empty_cash() -> Cash {
    Cash {
        mean: z(),
        second: z(),
    }
}

fn buffer<T: Clone>(n: usize, value: T, work: &mut dyn SolverWork) -> Result<Vec<T>> {
    work.charge(n)?;
    reserve_solver_items::<T>(work, n)?;
    let mut out = Vec::new();
    out.try_reserve_exact(n)
        .map_err(|_| allocation_refused(work, "local kernel allocation refused"))?;
    out.resize(n, value);
    Ok(out)
}

impl Row {
    pub fn new(flow: I) -> Self {
        Self {
            price: None,
            flow,
            marks: Vec::new(),
        }
    }

    /// Append one real mark. Same-successor marks keep their own second
    /// moments. Maker notional excludes Taker trades, fees and public prints.
    pub fn mark(
        &mut self,
        target: usize,
        rate: f64,
        cash: I,
        maker: I,
        work: &mut dyn SolverWork,
    ) -> Result<()> {
        maker.validate()?;
        if maker.lower < 0.0 {
            return Err("negative Maker execution".into());
        }
        work.charge(1 + self.marks.len().checked_ilog2().unwrap_or(0) as usize)?;
        let slot = self.marks.binary_search_by_key(&target, |edge| edge.target);
        let mut edge = match slot {
            Ok(i) => self.marks[i],
            Err(_) => RewardEdge::new(target),
        };
        edge.absorb(rate, cash)?;
        edge.maker = edge.maker.add(maker.scale(rate)?)?;
        let i = match slot {
            Ok(i) => {
                self.marks[i] = edge;
                return Ok(());
            }
            Err(i) => i,
        };
        work.charge(self.marks.len() - i)?;
        if self.marks.len() == self.marks.capacity() {
            let more = self.marks.len().max(1);
            reserve_solver_items::<RewardEdge>(
                work,
                self.marks.len().checked_add(more).ok_or("edge overflow")?,
            )?;
            self.marks
                .try_reserve_exact(more)
                .map_err(|_| allocation_refused(work, "local mark allocation refused"))?;
        }
        self.marks.insert(i, edge);
        Ok(())
    }

    fn rate(&self, n: usize, work: &mut dyn SolverWork) -> Result<I> {
        work.charge(self.marks.len().saturating_add(1))?;
        self.flow.validate()?;
        let mut rate = z();
        for e in &self.marks {
            e.validate(n)?;
            rate = rate.add(I::point(e.rate))?;
        }
        Ok(rate)
    }
}

/// Unnormalised forward measures conditional on the destination.
#[derive(Clone, Copy, Debug)]
pub struct Mass {
    pub probability: I,
    pub first: I,
    pub second: I,
    pub maker: I,
}
impl Mass {
    fn zero() -> Self {
        Self {
            probability: z(),
            first: z(),
            second: z(),
            maker: z(),
        }
    }
    fn add(&mut self, src: Self, p: I, first: I, second: I, maker: I) -> Result<()> {
        self.probability = self.probability.add(src.probability.mul(p)?)?;
        self.first = self
            .first
            .add(src.first.mul(p)?)?
            .add(src.probability.mul(first)?)?;
        self.second = self
            .second
            .add(src.second.mul(p)?)?
            .add(src.first.mul(first)?.scale(2.0)?)?
            .add(src.probability.mul(second)?)?;
        self.maker = self
            .maker
            .add(src.maker.mul(p)?)?
            .add(src.probability.mul(maker)?)?;
        Ok(())
    }
}

/// Absolute allowances on omitted first moment, second moment and volume.
/// These are numerical tolerances, not strategy thresholds.
#[derive(Clone, Copy)]
pub struct Precision {
    pub cash: f64,
    pub square: f64,
    pub notional: f64,
}
impl Precision {
    fn check(self) -> Result<()> {
        if [self.cash, self.square, self.notional]
            .iter()
            .all(|x| x.is_finite() && *x > 0.0)
        {
            Ok(())
        } else {
            Err("invalid local kernel precision".into())
        }
    }
}

#[derive(Debug)]
pub struct Price {
    pub cash: Cash,
    /// During the common observation window only.
    pub maker: I,
    pub mass: I,
    pub steps: u64,
    pub omitted_probability: f64,
}

/// A single homogeneous calendar segment. Stream (row, mass, initial cash)
/// from the staged law. Caller supplies a certified conditional continuation
/// for each row (including any settlement at the right boundary).
pub fn price(
    rows: &[Row],
    roots: impl IntoIterator<Item = (usize, f64, I)>,
    seconds: f64,
    end: &[Cash],
    precision: Precision,
    work: &mut dyn SolverWork,
) -> Result<Price> {
    price_observed(rows, roots, seconds, end, precision, work, |_, _, _| {})
}

pub(super) fn price_observed(
    rows: &[Row],
    roots: impl IntoIterator<Item = (usize, f64, I)>,
    seconds: f64,
    end: &[Cash],
    precision: Precision,
    work: &mut dyn SolverWork,
    mut observe: impl FnMut(usize, &Mass, f64),
) -> Result<Price> {
    precision.check()?;
    let n = rows.len();
    if n == 0 || n != end.len() || !seconds.is_finite() || seconds < 0.0 {
        return Err("invalid local calendar segment".into());
    }
    let mut current = buffer(n, Mass::zero(), work)?;
    let mut next = buffer(n, Mass::zero(), work)?;
    let mut active = buffer(n, 0usize, work)?;
    let mut pending = buffer(n, 0usize, work)?;
    let mut seen = buffer(n, false, work)?;
    active.clear();
    pending.clear();
    let mut rates = buffer(n, z(), work)?;
    let (mut max_rate, mut jump2, mut flow, mut volume, mut terminal) =
        (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for (i, row) in rows.iter().enumerate() {
        rates[i] = row.rate(n, work)?;
        max_rate = max_rate.max(rates[i].upper);
        flow = flow.max(mag(row.flow));
        jump2 = jump2.max(I::sum(row.marks.iter().map(|e| e.second))?.upper);
        volume = volume.max(I::sum(row.marks.iter().map(|e| e.maker))?.upper);
        end[i].validate()?;
        terminal = terminal.max(end[i].second.upper);
    }
    let mut initial = 0.0_f64;
    let mut total = z();
    for (id, p, c) in roots {
        work.charge(1)?;
        if id >= n || !p.is_finite() || p < 0.0 {
            return Err("invalid local root".into());
        }
        c.validate()?;
        if p == 0.0 {
            continue;
        }
        if !seen[id] {
            seen[id] = true;
            active.push(id);
        }
        let atom = Mass {
            probability: one(),
            first: c,
            second: c.square()?,
            maker: z(),
        };
        current[id].add(atom, I::point(p), z(), z(), z())?;
        total = total.add(I::point(p))?;
        initial = initial.max(mag(c));
    }
    // A relative-weight input must first be normalised by the caller;
    // missing evidence is never redistributed.
    if !total.contains(1.0) {
        return Err("Unknown: incomplete root mass".into());
    }
    let mut result = Mass::zero();
    if max_rate == 0.0 || seconds == 0.0 {
        for (i, src) in current.into_iter().enumerate() {
            observe(i, &src, 1.0);
            let c = end[i].shifted(rows[i].flow.scale(seconds)?)?;
            result.add(src, one(), c.mean, c.second, z())?;
        }
        return finish(result, 0, 0.0);
    }
    // Choose the Poisson mean first. Dividing by h outwards encloses
    // exactly the same uniformizing clock, even if rate*h rounded.
    let x = I::point(max_rate).scale(seconds)?.upper;
    if !x.is_finite() || x <= 0.0 {
        return Err("Unknown: uniform clock out of range".into());
    }
    let lambda = I::point(x).div_positive(I::point(seconds))?;
    let tails = PoissonTails::admitted(x, work)?;
    let a = I::point(initial).add(I::point(terminal).sqrt()?)?;
    let b = I::point(jump2)
        .div_positive(lambda)?
        .sqrt()?
        .add(I::point(flow).div_positive(lambda)?)?;
    let v = I::point(volume).div_positive(lambda)?;
    let survival = |k: u64| -> Result<I> {
        let t = tails.at(k);
        I::point(t.survival)
            .add(band(t.survival_error)?)?
            .probability()
    };
    for k in 0..=work.remaining() as u64 {
        work.charge(active.len())?;
        let weight = poisson_weight(&tails, k)?;
        for &i in &active {
            let (src, c) = (&current[i], &end[i]);
            observe(i, src, weight.midpoint());
            // The cash cross term is conditional on this exact endpoint.
            result.add(
                *src,
                weight,
                c.mean.mul(weight)?,
                c.second.mul(weight)?,
                z(),
            )?;
        }
        // Given k ticks, absolute first and second moments are bounded
        // by A+kB and (A+kB)^2, including continuous flow cross terms.
        // N 1[N>k] and N(N-1) 1[N>k] reduce to shifted Poisson tails.
        let p = survival(k)?;
        let m1 = if k == 0 { one() } else { survival(k - 1)? }.scale(x)?;
        let m2 = if k < 2 { one() } else { survival(k - 2)? }
            .scale(x)?
            .scale(x)?
            .add(m1)?;
        let er = a.mul(p)?.add(b.mul(m1)?)?.upper;
        let es = a
            .square()?
            .mul(p)?
            .add(a.mul(b)?.scale(2.0)?.mul(m1)?)?
            .add(b.square()?.mul(m2)?)?
            .upper;
        let ev = v.mul(m1)?.upper;
        if er <= precision.cash && es <= precision.square && ev <= precision.notional {
            result.probability = result.probability.add(p)?;
            result.first = result.first.add(band(er)?)?;
            result.second = result.second.add(band(es)?)?;
            result.maker = result.maker.add(I::new(0.0, ev)?)?;
            return finish(result, k, p.upper);
        }
        if k > 2 && survival(k - 2)?.upper <= f64::from_bits(8) {
            return Err("Unknown: tail below numerical resolution".into());
        }
        for &i in &active {
            seen[i] = false;
        }
        for i in active.drain(..) {
            let src = std::mem::replace(&mut current[i], Mass::zero());
            let row = &rows[i];
            work.charge(row.marks.len())?;
            let idle = one().sub(rates[i].div_positive(lambda)?)?.probability()?;
            if !seen[i] {
                seen[i] = true;
                pending.push(i);
            }
            next[i].add(src, idle, row.flow.div_positive(lambda)?, z(), z())?;
            for e in &row.marks {
                if !seen[e.target] {
                    seen[e.target] = true;
                    pending.push(e.target);
                }
                next[e.target].add(
                    src,
                    I::point(e.rate).div_positive(lambda)?,
                    e.first.div_positive(lambda)?,
                    e.second.div_positive(lambda)?,
                    e.maker.div_positive(lambda)?,
                )?;
            }
        }
        std::mem::swap(&mut active, &mut pending);
        std::mem::swap(&mut current, &mut next);
    }
    Err("Unknown: Poisson tail unresolved".into())
}

fn finish(result: Mass, steps: u64, omitted_probability: f64) -> Result<Price> {
    if !result.probability.contains(1.0) {
        return Err("Unknown: local mass not conserved".into());
    }
    let cash = Cash {
        mean: result.first,
        second: result.second.max(z()),
    };
    cash.validate()?;
    Ok(Price {
        cash,
        maker: result.maker.max(z()),
        mass: result.probability,
        steps,
        omitted_probability,
    })
}

/// One transient row with fixed successors. Real self marks accrue
/// until the first departure. Conditional on no departure by t, a fresh
/// continuation has the same law, independent of past self marks.
struct Exit {
    rate: I,
    drift: I,
    limit: Cash,
    open: I,
    maker: I,
}

fn exit(i: usize, row: &Row, ends: &[Cash], indicator: Option<&[f64]>) -> Result<Exit> {
    let (mut rate, mut drift, mut mean, mut second) = (z(), row.flow, row.flow, z());
    let (mut open, mut maker) = (z(), z());
    for e in &row.marks {
        mean = mean.add(e.first)?;
        second = second.add(e.second)?;
        maker = maker.add(e.maker)?;
        if e.target == i {
            drift = drift.add(e.first)?;
        } else {
            let c = ends[e.target];
            rate = rate.add(I::point(e.rate))?;
            mean = mean.add(c.mean.scale(e.rate)?)?;
            second = second
                .add(e.first.mul(c.mean)?.scale(2.)?)?
                .add(c.second.scale(e.rate)?)?;
            if let Some(g) = indicator {
                open = open.add(I::point(g[e.target]).scale(e.rate)?)?;
            }
        }
    }
    let mean = mean.div_positive(rate)?;
    let second = second
        .add(drift.mul(mean)?.scale(2.)?)?
        .div_positive(rate)?
        .max(z());
    Ok(Exit {
        rate,
        drift,
        limit: Cash { mean, second },
        open: open.div_positive(rate)?,
        maker: maker.div_positive(rate)?,
    })
}

/// Exact finite-calendar solution, including S(t) times the *actual*
/// terminal responsibility. The embedded fixed point is algebra only.
/// No assumption of trading permission or constant rates beyond t.
pub(crate) fn one_exit(
    i: usize,
    row: &Row,
    ends: &[Cash],
    indicator: Option<&[f64]>,
    t: I,
) -> Result<(Cash, SideColumns)> {
    let end = ends[i];
    let g = I::point(indicator.map_or(0., |x| x[i]));
    if t.upper == 0. || row.marks.is_empty() {
        return Ok((end, [g, z()]));
    }
    let x = exit(i, row, ends, indicator)?;
    let stay = z().sub(x.rate.mul(t)?)?.exp()?.probability()?;
    let leave = one().sub(stay)?.probability()?;
    let mean = end.mean.mul(stay)?.add(x.limit.mean.mul(leave)?)?;
    let cross = end
        .mean
        .sub(x.limit.mean)?
        .mul(x.drift)?
        .mul(t)?
        .mul(stay)?
        .scale(2.)?;
    let second = end
        .second
        .mul(stay)?
        .add(x.limit.second.mul(leave)?)?
        .add(cross)?
        .max(z());
    let open = g.mul(stay)?.add(x.open.mul(leave)?)?.probability()?;
    Ok((Cash { mean, second }, [open, x.maker.mul(leave)?.max(z())]))
}

/// Homogeneous suffix only. Settled rows require independent evidence of
/// closure. A row without events is insufficient evidence by itself.
pub fn continuation(
    rows: &[Row],
    settled: &[bool],
    precision: Precision,
    work: &mut dyn SolverWork,
) -> Result<Vec<Cash>> {
    solve_tail(rows, settled, precision, None, work)
}

// For a finite terminal cut, the stationary solution is only a proposal.
// With P the transient event kernel and v=sum_{j<k} P^j 1, 1<=v<=k,
// Qv <= -min(rate)*(1-||P^k||)/k v. Hence the killed semigroup has
// infinity norm <= k exp(-min(rate)*t/gain). Duhamel's formula bounds
// the second-moment correction by survival*(d2 + 2*t*||B||*d1).
// This retains the actual closeout at the cut, including its cross term.
struct FiniteCut<'a> {
    time: I,
    end: &'a [Option<Cash>],
}

fn solve_tail(
    rows: &[Row], settled: &[bool], precision: Precision, cut: Option<FiniteCut<'_>>,
    work: &mut dyn SolverWork,
) -> Result<Vec<Cash>> {
    precision.check()?;
    let n = rows.len();
    if n == 0 || n != settled.len() {
        return Err("invalid continuation shape".into());
    }
    let mut rates = buffer(n, z(), work)?;
    let mut live = buffer(n, z(), work)?;
    let mut survival = buffer(n, z(), work)?;
    let mut current = buffer(n, empty_cash(), work)?;
    let mut next = buffer(n, empty_cash(), work)?;
    let mut beta = 0f64;
    let mut coupling = 0f64;
    let mut slowest = f64::INFINITY;
    for (i, row) in rows.iter().enumerate() {
        work.charge(row.marks.len().saturating_add(1))?;
        row.flow.validate()?;
        if settled[i] {
            if !row.marks.is_empty() || mag(row.flow) > 0.0 {
                return Err("invalid settlement".into());
            }
            if let Some(cut) = &cut {
                current[i] = cut.end[i].ok_or("missing exit value")?;
                current[i].validate()?;
                next[i] = current[i];
            }
            continue;
        }
        // The jump chain observes changes of state. Self prints pay
        // drift and quadratic variation, but do not delay absorption.
        let mut rate = z();
        let mut cost = I::point(mag(row.flow));
        for e in &row.marks {
            e.validate(n)?;
            if e.target != i { rate = rate.add(I::point(e.rate))?; }
            cost = cost.add(I::point(mag(e.first)))?;
        }
        if rate.lower <= 0.0 {
            return Err("Unknown: dead end before settlement".into());
        }
        rates[i] = rate;
        live[i] = one();
        beta = beta.max(cost.div_positive(rate)?.upper);
        coupling = coupling.max(cost.upper);
        slowest = slowest.min(rate.lower);
    }
    if cut.is_none() && rows
        .iter()
        .enumerate()
        .all(|(i, r)| r.marks.iter().all(|e| e.target == i || settled[e.target]))
    {
        for (i, row) in rows.iter().enumerate() {
            if settled[i] {
                continue;
            }
            work.charge(row.marks.len() + 1)?;
            if row.marks.iter().all(|e| e.target == i) {
                return Err("Unknown: absorption unproved".into());
            }
            let c = exit(i, row, &current, None)?.limit;
            c.validate()?;
            current[i] = c;
        }
        return Ok(current);
    }
    // ||(Id-P)^-1||∞ <= k/(1-||P^k||∞). The transient matrix
    // omits self transitions, retaining their cash in the forcing.
    let mut gain = None;
    for k in 1..=n {
        work.charge(n)?;
        let mut alpha = 0f64;
        for (i, row) in rows.iter().enumerate() {
            if settled[i] {
                continue;
            }
            work.charge(row.marks.len())?;
            let mut p = z();
            for e in &row.marks {
                if e.target != i { p = p.add(live[e.target].scale(e.rate)?)?; }
            }
            survival[i] = p.div_positive(rates[i])?.probability()?;
            alpha = alpha.max(survival[i].upper);
        }
        if alpha < 1.0 {
            gain = Some((k, I::from_integer(k as i128).div_positive(one().sub(I::point(alpha))?)?));
            break;
        }
        std::mem::swap(&mut live, &mut survival);
    }
    let (k, g) = gain.ok_or("Unknown: absorption unproved")?;
    let correction = if let Some(cut) = cut {
        let survival = cut.time.scale(-slowest)?.div_positive(g)?.exp()?.mul(I::from_integer(k as i128))?;
        // ||m|| <= g beta. Bound the square with its own forcing term.
        let fixed = current.iter().fold([0.0_f64; 2], |v, c| {
            [v[0].max(mag(c.mean)), v[1].max(mag(c.second))]
        });
        let mean = g.scale(beta)?.add(I::point(fixed[0]))?;
        let mut square = 0f64;
        let mut terminal = [0f64; 2];
        for (i, row) in rows.iter().enumerate() {
            if settled[i] { continue; }
            work.charge(1 + row.marks.len())?;
            let end = cut.end[i].ok_or("Unknown: missing terminal")?;
            terminal[0] = terminal[0].max(mag(end.mean));
            terminal[1] = terminal[1].max(mag(end.second));
            let mut force = z();
            for edge in &row.marks { force = force.add(I::point(mag(edge.second)))?; }
            square = square.max(force.div_positive(rates[i])?.upper);
        }
        let d1 = mean.add(I::point(terminal[0]))?;
        let d2 = g.mul(I::point(square).add(mean.scale(beta)?.scale(2.)?)?)?
            .add(I::point(fixed[1]))?.add(I::point(terminal[1]))?;
        let first = survival.mul(d1)?.upper;
        let second = survival.mul(d2.add(cut.time.scale(coupling)?.mul(d1)?.scale(2.)?)?)?.upper;
        if first >= precision.cash || second >= precision.square {
            return Err("Unknown: terminal correction requires calendar propagation".into());
        }
        [first, second]
    } else { [0., 0.] };
    loop {
        work.charge(n)?;
        let (mut r1, mut r2, mut changed) = (0f64, 0f64, false);
        for (i, row) in rows.iter().enumerate() {
            if settled[i] {
                continue;
            }
            work.charge(row.marks.len())?;
            let c = exit(i, row, &current, None)?.limit;
            // A certified exit can be a wide interval. Its physical width
            // is not iteration error. Bound the distance of both endpoints
            // from the previous interval using directed rounding.
            let moved = |x: I, y: I| -> Result<f64> {
                Ok(mag(I::point(x.lower).sub(I::point(y.lower))?)
                    .max(mag(I::point(x.upper).sub(I::point(y.upper))?)))
            };
            r1 = r1.max(moved(c.mean, current[i].mean)?);
            r2 = r2.max(moved(c.second, current[i].second)?);
            changed |= current[i] != c;
            next[i] = c;
        }
        let residual = g.scale(r1)?;
        let e1 = residual.add(I::point(correction[0]))?;
        let e2 = g.mul(I::point(r2).add(residual.scale(beta)?.scale(2.0)?)?)?.add(I::point(correction[1]))?;
        if e1.upper <= precision.cash && e2.upper <= precision.square {
            for (c, closed) in current.iter_mut().zip(settled) {
                if *closed {
                    continue;
                }
                c.mean = c.mean.add(band(e1.upper)?)?;
                c.second = c.second.add(band(e2.upper)?)?.max(z());
                c.validate()?;
            }
            return Ok(current);
        }
        if !changed {
            return Err("Unknown: continuation residual unresolved".into());
        }
        std::mem::swap(&mut current, &mut next);
    }
}

/// A fixed row is a proved settlement or a certified first-exit
/// interval covering every remaining time. A zero rate proves neither.
pub(super) fn finite_tail(
    rows: &[Row], settled: &[bool], time: I, end: &[Option<Cash>], tolerance: Cash,
    work: &mut dyn SolverWork,
) -> Result<Option<Vec<Option<Cash>>>> {
    if rows.len() != end.len() || settled.len() != end.len() || !settled.contains(&true)
        || !settled.contains(&false) || end.iter().any(Option::is_none)
    { return Ok(None); }
    let precision = Precision { cash: tolerance.mean.lower, square: tolerance.second.lower, notional: f64::MAX };
    // For a short segment the transient expansion already has a small
    // clock. Avoid paying for an absorption proof on that path.
    for (i, (row, &done)) in rows.iter().zip(settled).enumerate() {
        if done { continue; }
        work.charge(row.marks.len().saturating_add(1))?;
        if time.upper * row.marks.iter().filter(|e| e.target != i).map(|e| e.rate).sum::<f64>() <= 1. { return Ok(None); }
    }
    let output_base = work.admitted();
    let mut output = buffer(rows.len(), None, work)?;
    let before = work.refusals();
    let base = work.admitted();
    let result = solve_tail(rows, settled, precision, Some(FiniteCut { time, end }), work);
    let current = match result {
        Ok(current) => current,
        Err(error) => {
            drop(output);
            work.release_scratch(work.admitted().saturating_sub(output_base));
            if work.refused_since(before) { return Err(error); }
            return Ok(None);
        }
    };
    for (slot, cash) in output.iter_mut().zip(current) { *slot = Some(cash); }
    work.release_scratch(work.admitted().saturating_sub(base));
    Ok(Some(output))
}

// Same physical suffix. For x=(C+a)/wa, y=(C+b)/wb,
// x-y=(a-b)/wa + (C+b)(1/wa-1/wb). The L2 norm of the
// second term also bounds its absolute mean. Integrate |u'-1| <= |x|
// along the secant and apply Cauchy-Schwarz. No independence assumed.
pub(crate) fn paired_seconds(a: I, b: I, delta: I, wa: I, wb: I) -> Result<I> {
    let d = delta.div_positive(wa)?;
    let left = a.max(z()).sqrt()?;
    let right = b.max(z()).sqrt()?;
    let scale = left.div_positive(wa)?.add(right.div_positive(wb)?)?;
    let mismatch = wa.sub(wb)?.div_positive(wa)?.div_positive(wb)?;
    let drift = right.scale(mag(mismatch))?.upper;
    let norm = I::point(mag(d)).add(I::point(drift))?;
    let radius = scale.mul(norm)?.scale(0.5)?.add(I::point(drift))?.upper;
    let bound = d.add(band(radius)?)?;
    if drift > 0.0 { return Ok(bound); }
    Ok(if d.lower >= 0.0 {
        bound.max(z())
    } else if d.upper <= 0.0 {
        bound.min(z())
    } else {
        bound
    })
}

/// Dual of Mass::add. Multiple decision roots read the same conditional
/// suffix, so publication advances the two cash columns once per row.
/// Side columns carry unresolved probability and own maker notional.
/// Real self events are folded into the diagonal reward, never discarded.
pub(crate) type SideColumns = [I; 2];

#[derive(Clone, Copy)]
pub(crate) struct DualRow {
    pub idle: I,
    pub drift: I,
    pub diagonal: I,
    pub square: I,
    pub maker: I,
    pub fixed_indicator: I,
}

impl DualRow {
    // An absorbing target retains its terminal cash and indicator for
    // every Poisson step. Include its cross term before scaling by 1/Lambda.
    pub fn fold(&mut self, edge: &RewardEdge, p: I, value: Cash, indicator: I) -> Result<()> {
        self.drift = self.drift.add(p.mul(value.mean)?)?;
        self.square = self.square.add(value.second.scale(edge.rate)?)?
            .add(edge.first.mul(value.mean)?.scale(2.0)?)?;
        self.fixed_indicator = self.fixed_indicator.add(p.mul(indicator)?)?;
        Ok(())
    }

    pub fn step(
        self,
        i: usize,
        current: &[Cash],
        inverse: I,
        mut side: Option<(&[SideColumns], &mut SideColumns)>,
        dynamic: &[(&RewardEdge, I)],
    ) -> Result<Cash> {
        let here = current[i];
        let mut m = here.mean.mul(self.idle)?.add(self.drift)?;
        let mut s = here.second.mul(self.idle)?;
        let mut cross = self.diagonal.mul(here.mean)?;
        if let Some((x, y)) = &mut side {
            y[0] = x[i][0].mul(self.idle)?.add(self.fixed_indicator)?;
            y[1] = x[i][1].mul(self.idle)?.add(self.maker)?;
        }
        for &(e, p) in dynamic {
            let c = current[e.target];
            m = m.weighted(p, c.mean)?;
            s = s.weighted(p, c.second)?;
            cross = cross.add(e.first.mul(c.mean)?)?;
            if let Some((x, y)) = &mut side {
                for j in 0..2 {
                    y[j] = y[j].weighted(p, x[e.target][j])?;
                }
            }
        }
        let second = s.add(self.square.add(cross.scale(2.0)?)?.mul(inverse)?)?;
        Ok(Cash { mean: m, second })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const EPS: Precision = Precision {
        cash: 1e-11,
        square: 1e-10,
        notional: 1e-9,
    };
    fn check(i: I, x: f64) {
        assert!(i.contains(x) && i.upper - i.lower < 1e-7, "{i:?} vs {x}");
    }
    #[test]
    fn poisson_self_marks_flow_and_volume() {
        let mut work = 100000usize;
        let mut r = Row::new(I::point(-1.0));
        r.mark(0, 2., I::point(3.), I::point(100.), &mut work)
            .unwrap();
        let p = price(&[r], [(0, 1., z())], 1., &[empty_cash()], EPS, &mut work).unwrap();
        check(p.cash.mean, 5.);
        check(p.cash.second, 43.);
        check(p.maker, 200.);
        check(p.mass, 1.);
    }
    #[test]
    fn opposing_marks_preserve_dispersion_and_own_volume() {
        let mut work = 100_000usize;
        let mut r = Row::new(z());
        r.mark(1, 1., one(), I::point(100.), &mut work).unwrap();
        r.mark(1, 1., I::point(-1.), z(), &mut work).unwrap();
        assert_eq!(r.marks.len(), 1);
        let p = price(
            &[r, Row::new(z())],
            [(0, 0.5, one()), (0, 0.5, I::point(-1.))],
            1.,
            &[empty_cash(), Cash::deterministic(one()).unwrap()],
            EPS,
            &mut work,
        )
        .unwrap();
        let hit = 1. - (-2f64).exp();
        check(p.cash.mean, hit);
        check(p.cash.second, 1. + 2. * hit);
        check(p.maker, 50. * hit);
    }

    #[test]
    fn flow_until_first_jump_preserves_zero_probability_derivative_terms() {
        let mut work = 100_000usize;
        let mut r = Row::new(one());
        r.mark(1, 1., z(), z(), &mut work).unwrap();
        // min(Exp(1), 1) has moments 1-1/e and 2-4/e.
        let p = price(
            &[r, Row::new(z())],
            [(0, 1., z())],
            1.,
            &[empty_cash(); 2],
            EPS,
            &mut work,
        )
        .unwrap();
        check(p.cash.mean, 1. - (-1f64).exp());
        check(p.cash.second, 2. - 4. * (-1f64).exp());
    }

    #[test]
    fn six_state_joint_service_funding_and_geometric_exit() {
        let mut work = 1000000usize;
        let mut tail = [Row::new(z()), Row::new(z()), Row::new(z())];
        for (i, p) in [0.86, 0.65].into_iter().enumerate() {
            tail[i].mark(i, 0.6, z(), z(), &mut work).unwrap();
            tail[i]
                .mark(2, 0.4 * p, I::point(0.5), z(), &mut work)
                .unwrap();
            tail[i]
                .mark(2, 0.4 * (1. - p), I::point(-2.8), z(), &mut work)
                .unwrap();
        }
        let c = continuation(&tail, &[false, false, true], EPS, &mut work).unwrap();
        for (i, m, s) in [(0, 0.038, 1.3126), (1, -0.655, 2.9065)] {
            check(c[i].mean, m);
            check(c[i].second, s);
        }
        for h in [0.01, 0.1, 1., 10., 100.] {
            let p = price(&tail, [(0, 1., z())], h, &c, EPS, &mut work).unwrap();
            check(p.cash.mean, 0.038);
            check(p.cash.second, 1.3126);
        }
        let mut end = [empty_cash(); 6];
        end[3] = c[0].shifted(I::point(-0.01)).unwrap();
        end[4] = c[1].shifted(I::point(0.01)).unwrap();
        for mask in 0..4 {
            let mut rows: [Row; 6] = std::array::from_fn(|_| Row::new(z()));
            rows[0].mark(1, 3.6, z(), z(), &mut work).unwrap();
            rows[0].mark(2, 0.4, z(), z(), &mut work).unwrap();
            let (mut m, mut s, mut v) = (0., 0., 0.);
            for (kind, p) in [0.1, 0.4, 0.3, 0.2].into_iter().enumerate() {
                let fill = kind & mask;
                let legs = fill.count_ones() as f64;
                rows[1]
                    .mark(
                        2 + fill,
                        2. * p,
                        I::point(0.5 * legs),
                        I::point(100. * legs),
                        &mut work,
                    )
                    .unwrap();
                let shift = [0., 0.49, 0.51, 1.][fill];
                let mean = [0., 0.038, -0.655, 0.][fill];
                m += p * (shift + mean);
                s += p * (shift * shift + 2. * shift * mean + [0., 1.3126, 2.9065, 0.][fill]);
                v += p * 100. * legs;
            }
            let q = 0.9 * (1. - (-2f64).exp()).powi(2);
            let out = price(&rows, [(0, 1., z())], 1., &end, EPS, &mut work).unwrap();
            check(out.cash.mean, m * q);
            check(out.cash.second, s * q);
            check(out.maker, v * q);
        }
    }
    #[test]
    fn holding_time_and_non_absorption() {
        let mut work = 10000usize;
        let mut rows = [Row::new(one()), Row::new(z())];
        assert!(continuation(&rows, &[false, true], EPS, &mut work).is_err());
        rows[0].mark(0, 1., z(), z(), &mut work).unwrap();
        assert!(continuation(&rows, &[false, true], EPS, &mut work).is_err());
        rows[0].mark(1, 2., one(), z(), &mut work).unwrap();
        let c = continuation(&rows, &[false, true], EPS, &mut work).unwrap();
        check(c[0].mean, 1.5);
        check(c[0].second, 2.5);
        assert!(price(&rows, [(0, 0.9, z())], 1., &c, EPS, &mut work).is_err());
        assert!(price(&rows, [(0, 1., z())], 1., &c, EPS, &mut 0usize).is_err());
    }
    #[test]
    fn inventory_tail_requires_absorption_and_covers_the_finite_horizon() {
        let mut work = usize::MAX;
        let mut rows = [Row::new(z()), Row::new(z())];
        let end = [Some(empty_cash()), Some(empty_cash())];
        let tolerance = Cash { mean: I::point(EPS.cash), second: I::point(EPS.square) };
        let time = I::point(100.);
        assert!(finite_tail(&rows, &[false, true], time, &end, tolerance, &mut work).unwrap().is_none());
        rows[0].mark(1, 1., one(), z(), &mut work).unwrap();
        let result = finite_tail(&rows, &[false, true], time, &end, tolerance, &mut work).unwrap().unwrap();
        let p = -(-time.lower).exp_m1();
        check(result[0].unwrap().mean, p);
        check(result[0].unwrap().second, p);
        assert!(finite_tail(&rows, &[false, true], time, &[None, end[1]], tolerance, &mut work).unwrap().is_none());
    }

    #[test]
    fn certified_exit_keeps_cash_width_and_self_mark_variance() {
        let mut rows = [Row::new(z()), Row::new(z())];
        let mut work = 10_000usize;
        rows[0].mark(0, 2., one(), z(), &mut work).unwrap();
        rows[0].mark(1, 1., z(), z(), &mut work).unwrap();
        let boundary = Cash { mean: I::new(1.,2.).unwrap(), second: I::new(1.,4.).unwrap() };
        let tol = Cash { mean: I::point(EPS.cash), second: I::point(EPS.square) };
        let end = [Some(empty_cash()), Some(boundary)];
        let v = finite_tail(&rows, &[false,true], I::point(100.), &end, tol, &mut work).unwrap().unwrap();
        let c = v[0].unwrap();
        // Geometric number of payments before exit: E N=2, E N²=10.
        assert!(c.mean.contains(3.) && c.mean.contains(4.) && c.mean.width() < 1.000001);
        assert!(c.second.contains(15.) && c.second.contains(22.) && c.second.width() < 7.000001);
        assert_eq!(v[1], Some(boundary));
        assert!(finite_tail(&rows, &[false,true], I::point(0.5), &end, tol, &mut work).unwrap().is_none());
    }

    #[test]
    fn common_suffix_preserves_tiny_advantage() {
        let b = Cash {
            mean: z(),
            second: I::point(100.),
        };
        let d = I::point(0.001);
        let a = b.shifted(d).unwrap();
        let w = I::point(1000.);
        assert!(
            a.utility(w)
                .unwrap()
                .sub(b.utility(w).unwrap())
                .unwrap()
                .lower
                < 0.
        );
        let pair = paired_seconds(a.second, b.second, d, w, w).unwrap();
        let u = |x: f64| if x > 0. { x.ln_1p() } else { x - x * x / 2. };
        assert!(
            pair.lower > 0.
                && pair.contains((u(0.010001) - u(0.01) + u(-0.009999) - u(-0.01)) / 2.)
        );
    }
}
