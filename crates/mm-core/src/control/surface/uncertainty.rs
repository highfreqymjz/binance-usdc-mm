//! Each origin retains its kernel weight even with missing FIFO minima.
//! Existing inventory is paired with its own no-order release law.
use super::*;
use crate::control::inventory::SolverWork;

#[derive(Clone, Copy)]
struct Class {
    mass: Interval,
    tilted: Interval,
    utility: Interval,
    support: Option<Interval>,
}

impl Class {
    fn mean(self) -> Result<Interval, &'static str> {
        let support = self.support.ok_or("Unknown: empty execution class")?;
        if self.tilted.lower <= 0. {
            return Ok(support);
        }
        arith(|| {
            self.utility
                .div_positive(self.tilted)?
                .clamp(support.lower, support.upper)
        })
    }
}

// Every refusal of a bounded valuation keeps its own static reason, so
// the decision log names the evidence which is still missing. Interval
// arithmetic fails only on overflow or a nonfinite operand.
fn arith<T>(eval: impl FnOnce() -> crate::Result<T>) -> Result<T, &'static str> {
    eval().map_err(|_| "Unknown: bounded utility arithmetic")
}

fn span(value: crate::Result<Interval>) -> Result<Interval, &'static str> {
    arith(|| value)
}

// The work meter refuses in its own words. Report the valuation budget
// literal, which no branch cache stores as a structural refusal.
fn charge(work: &mut dyn SolverWork, amount: usize) -> Result<(), &'static str> {
    work.charge(amount).map_err(|_| "Unknown: release work budget")
}

fn terminal_unit(
    row: &Sample,
    depth: &PathDepth,
    e: Economics,
    s: usize,
    max: f64,
    renew: bool,
    work: &mut dyn SolverWork,
) -> Result<Interval, &'static str> {
    let side = -sign(s) as f64;
    let last = depth.exit[1 - s].partition_point(|p| p.lots < max);
    let levels = depth.exit[1 - s]
        .get(..=last)
        .ok_or("Unknown: terminal depth")?;
    charge(work, levels.len())?;
    arith(|| {
        let movement = Interval::point(row.last.mid() - row.end.mid())
            .scale(side)?
            .scale(e.tick)?;
        let mut sweep = Interval::point(levels[0].marginal);
        for level in levels {
            sweep = sweep.hull(Interval::point(level.marginal));
        }
        let mut route = movement.sub(sweep)?;
        if renew {
            if let Some(next) = depth.renewal.as_ref().filter(|v| !v.ineligible[s]) {
                let renewed = Interval::point(row.last.price[s] as f64 - row.last.mid())
                    .scale(side)?
                    .scale(e.tick)?;
                let loss = Interval::point(next.mark_loss[s]).scale(e.tick)?;
                route = route
                    .hull(movement.add(renewed)?)
                    .hull(movement.sub(sweep)?.sub(loss)?);
            }
        }
        Ok(route)
    })
}

// Post may survive H without a fill. Unknown FIFO rank affects only the
// service obtained. Include every out in [0,capacity], even an overfill
// past flat. Bound the residual separately on either side of zero.
// The capacity is the complete trade tape at rank zero, and each lot
// takes one of these routes whatever the queue was. A level which loses
// depth coverage during release hides only rank evidence, so it needs no
// refusal: live, `Unknown: missing release depth` removed 511 candidates
// in one minute while the reducing side rested a third of the time.
pub(super) fn carry_cash_hull(
    row: &Sample,
    depth: &PathDepth,
    e: Economics,
    s: usize,
    leg: Leg,
    work: &mut dyn SolverWork,
) -> Result<Interval, &'static str> {
    let tail = row.leg[s][leg.k].tail;
    if e.inventory.unsigned_abs() > 1u64 << 53 {
        return Err("Unknown: inventory precision");
    }
    let qty = (e.inventory as f64).abs();
    let max = tail.carry.fill(0.).min(leg.n as f64);
    let side = -sign(s) as f64;
    let residual = terminal_unit(row, depth, e, s, qty, true, work)?;
    let over = if max > qty {
        Some(terminal_unit(row, depth, e, 1 - s, max - qty, false, work)?)
    } else {
        None
    };
    arith(|| {
        let hold = Interval::point(row.end.mid() - row.start.mid())
            .scale(e.inventory as f64)?
            .scale(e.tick)?;
        let maker = Interval::point(row.start.px(s, leg.k) as f64 - row.end.mid())
            .scale(side)?
            .scale(e.tick)?;
        let before_flat = |out: f64| hold.add(maker.scale(out)?)?.add(residual.scale(qty - out)?);
        let mut range = before_flat(0.)?.hull(before_flat(max.min(qty))?);
        if let Some(over) = over {
            range = range.hull(hold.add(maker.scale(max)?)?.add(over.scale(max - qty)?)?);
        }
        Ok(range)
    })
}

// A positive opening fill cannot carry an old order into release. Each
// remaining lot either exits at H's reverse limit, sweeps at T, or is
// covered by the renewal. Bound the cash of each route before taking
// expectations. This also covers arbitrary dependence between services.
fn opening_cash_hull(
    row: &Sample,
    depth: &PathDepth,
    actions: [Action; 2],
    e: Economics,
    lo: [i64; 2],
    hi: [i64; 2],
    work: &mut dyn SolverWork,
) -> Result<Interval, &'static str> {
    let inventory = e.inventory as i128;
    let low = inventory + lo[0] as i128 - hi[1] as i128;
    let high = inventory + hi[0] as i128 - lo[1] as i128;
    if low < -(1i128 << 53) || high > 1i128 << 53 {
        return Err("Unknown: inventory precision");
    }
    let mut cash: Option<Interval> = None;
    for s in 0..2 {
        let (min, max) = if s == 0 { (-high, -low) } else { (low, high) };
        if max < 0 {
            continue;
        }
        let side = if s == 0 { -1. } else { 1. };
        let mut route = Interval::point(0.);
        if max > 0 {
            let (floor, cap) = depth.fresh_limits[s];
            let legal = min.max(1).max(floor as i128) <= max.min(cap as i128);
            // The reverse Post rests whenever its queue was seen or prints
            // followed behind an unseen one. Each lot then takes one of
            // these routes at any rank and under any missing depth low,
            // so neither needs a refusal here.
            let release = &row.release[s];
            let resting = legal && (release.queue.is_some() || !release.identified());
            route = terminal_unit(row, depth, e, s, max as f64, resting, work)?;
            if resting {
                if depth.reverse_unpriced[s] {
                    return Err("Unknown: invalid terminal price");
                }
                let maker = arith(|| {
                    Interval::point(row.end.price[s] as f64 - row.end.mid())
                        .scale(side)?
                        .scale(e.tick)
                })?;
                route = route.hull(maker);
            }
        }
        // Piecewise affine for each extreme per-lot route. Vertices of
        // the clipped fill rectangle are at a box edge or the flat line.
        let unit = arith(|| {
            Interval::point(row.end.mid() - row.start.mid())
                .scale(side)?
                .scale(e.tick)?
                .add(route)
        })?;
        for q in [
            low,
            high,
            0,
            inventory + lo[0] as i128 - lo[1] as i128,
            inventory + hi[0] as i128 - hi[1] as i128,
        ] {
            if q < low || q > high || (s == 0 && q > 0) || (s == 1 && q < 0) {
                continue;
            }
            let delta = q - inventory;
            let lower = (lo[1] as i128).max(lo[0] as i128 - delta);
            let upper = (hi[1] as i128).min(hi[0] as i128 - delta);
            for ask in [lower, upper] {
                charge(work, 1)?;
                let value = arith(|| {
                    let mut value = unit.scale(q.abs() as f64)?;
                    for (j, n) in [ask + delta, ask].into_iter().enumerate() {
                        // Each side fills at one price: its new Post, or
                        // the order already resting there.
                        if let Some(leg) = actions[j].new.or(actions[j].old.map(|(leg, _)| leg)) {
                            let edge =
                                (row.start.mid() - row.start.px(j, leg.k) as f64) * sign(j) as f64;
                            value = value.add(
                                Interval::point(edge)
                                    .scale(e.tick)?
                                    .scale(n as f64)?,
                            )?;
                        }
                    }
                    Ok(value)
                })?;
                cash = Some(cash.map_or(value, |v| v.hull(value)));
            }
        }
    }
    cash.ok_or("Unknown: empty opening cash")
}

pub(super) fn paired_gain(
    cash: Interval,
    common: Value,
    initial: f64,
    wealth: f64,
) -> Result<Interval, &'static str> {
    let gain = |net| utility_gain(net, common.anchor.net, initial, wealth);
    let [least, most] = common.du_span();
    Interval::new(gain(cash.lower).next_down(), gain(cash.upper).next_up())
        .and_then(|gain| gain.sub(Interval::new(least, most)?))
        .map_err(|_| "Unknown: nonfinite paired utility")
}

// A positive pending fill precludes inheriting a fresh opening order.
// Hold the sibling's observed execution fixed, with its actual mixed
// prices. At fixed total, every old/new split is inside the
// cash hull of the two pure prices, even when those endpoints overfill
// one individual generation.
pub(super) fn pending_positive(
    row: &Sample,
    depth: &PathDepth,
    e: Economics,
    s: usize,
    old: Leg,
    replacement: Option<Leg>,
    hold: i64,
    sibling: (f64, f64),
    work: &mut dyn SolverWork,
) -> Result<Interval, &'static str> {
    if !(sibling.0 >= 0. && sibling.0 <= (1u64 << 53) as f64 && sibling.0.fract() == 0.) {
        return Err("Unknown: pending sibling lot precision");
    }
    let inventory = e
        .inventory
        .checked_sub(sign(s) * sibling.0 as i64)
        .ok_or("Unknown: pending inventory overflow")?;
    let mut lo = [0; 2];
    let mut hi = [0; 2];
    lo[s] = 1;
    hi[s] = hold;
    let mut endpoint = |leg| {
        let mut actions = [Action::default(); 2];
        actions[s] = Action::post(leg);
        opening_cash_hull(
            row,
            depth,
            actions,
            Economics { inventory, ..e },
            lo,
            hi,
            work,
        )
    };
    let mut range = endpoint(old)?;
    if let Some(leg) = replacement {
        range = range.hull(endpoint(leg)?);
    }
    arith(|| {
        range.add(
            Interval::point(sibling.1)
                .scale(sign(s) as f64)?
                .scale(e.tick)?,
        )
    })
}

// U'(x) for the paired utility at cash x, enclosed.
fn marginal_utility(x: f64, wealth: f64) -> crate::Result<Interval> {
    let w = Interval::point(wealth);
    if x < 0. {
        w.sub(Interval::point(x))?.div_positive(w.mul(w)?)
    } else {
        Interval::point(1.).div_positive(w.add(Interval::point(x))?)
    }
}

// A function known at both ends of a segment of `len` unit steps, whose
// change over one step lies in [lo, hi]. With one sign it is monotone and
// its range is the two ends. With both signs it lies above the falling
// line from the left end and the rising line into the right end, and
// below the mirrored pair. At any one point t the smaller (larger) of
// the two lines bounds the function on both sides of t, so rounding of
// the crossing point cannot break the enclosure.
fn segment_range(a: f64, b: f64, len: f64, [lo, hi]: [f64; 2]) -> Result<Interval, &'static str> {
    let mut range = span(Interval::new(a.min(b), a.max(b)))?;
    if len > 0. && lo < 0. && hi > 0. {
        let line = |end: f64, steps: Interval, slope: f64| {
            span(steps.mul(Interval::point(slope)).and_then(|v| v.add(Interval::point(end))))
        };
        let at = |t: f64| if t.is_finite() { t.clamp(0., len) } else { 0. };
        let width = hi - lo;
        let t = Interval::point(at((a - b + len * hi) / width));
        let back = span(t.sub(Interval::point(len)))?;
        range.lower = range.lower.min(line(a, t, lo)?.lower).min(line(b, back, hi)?.lower);
        let t = Interval::point(at((b - a - len * lo) / width));
        let back = span(t.sub(Interval::point(len)))?;
        range.upper = range.upper.max(line(a, t, hi)?.upper).max(line(b, back, lo)?.upper);
    }
    Ok(range)
}

impl Sample {
    /// Enclosure of `Value::du` over every admissible rank of a fresh
    /// reverse order whose queue the path did not observe. `behind` is the
    /// value at the last admissible rank. None when no rank changes any
    /// outcome, so that value is exact.
    ///
    /// The rank moves each service node along one chain: fewer lots filled
    /// in the first release, then, with none filled, a longer residual
    /// queue into renewal. The node law, the weights of the renewal mixture
    /// and the zero-fill sweep anchor do not depend on the rank. A node
    /// therefore contributes U at a state between its states at the first
    /// and at the last rank. Along the chain every realised cash is
    /// piecewise linear in the state, so the utility of the path changes
    /// per lot by a marginal utility times one of a few per-lot cash
    /// differences. The pieces are split where an order appears or
    /// disappears: the legal renewal quantity and the first filled lot.
    pub(super) fn open_release(
        &self,
        position: FilledPosition,
        exit: ExitOrder,
        e: Economics,
        depth: &PathDepth,
        service: [[f64; 2]; 2],
        initial: f64,
        behind: Value,
    ) -> Result<Option<[f64; 2]>, &'static str> {
        const REFUSED: &str = "Unknown: reverse queue coverage";
        let Some(last) = exit.open else { return Ok(None) };
        let q = position.inventory;
        let s = usize::from(q > 0.);
        let side = q.signum();
        let ExitOrder { prints, posted, price, rank: first, .. } = exit;
        // Lots are integers. Every state on the chain is then an integer
        // and the pieces below have exact ends.
        let whole = |v: f64| v >= 0. && v.fract() == 0.;
        if exit.carry.is_some()
            || !(posted > 0. && last >= first)
            || ![posted, prints.at, prints.through, first].into_iter().all(whole)
            || prints.rank_cap.is_some_and(|v| !whole(v))
            || (last.is_finite() && !whole(last))
        {
            return Err(REFUSED);
        }
        let front = self.residual(ExitOrder { open: None, ..exit }, q, depth);
        let back = self.residual(ExitOrder { rank: last, open: None, ..exit }, q, depth);
        // One node law for every rank. A rank which needs no service
        // sends every node to its zero-service state under this law too.
        let l = self.release[s];
        let reached = prints.at + prints.through;
        let mu = if reached > 0. {
            if l.volume[0] < reached || !l.volume[0].is_finite() {
                return Err("Unknown: inconsistent reverse volume");
            }
            service[0][s] * (reached / l.volume[0])
        } else {
            0.
        };
        if !mu.is_finite() || mu < 0. {
            return Err("Unknown: reverse service moment");
        }
        let nodes = if mu == 0. { ServiceNodes::default() } else { depth.service_nodes(0, s, mu)? };

        // Per-lot cash of each route, in wealth units.
        let ladder = &depth.exit[1 - s];
        let deepest = ladder.partition_point(|p| p.lots < posted);
        let levels = ladder.get(..=deepest).ok_or("Unknown: terminal depth")?;
        depth.evaluated_nodes.set(depth.evaluated_nodes.get() + levels.len());
        let mut sweep = Interval::point(levels[0].marginal);
        for level in levels {
            sweep = sweep.hull(Interval::point(level.marginal));
        }
        let ticks = |v: f64| span(Interval::point(v * side).scale(e.tick));
        let maker = ticks(price as f64 - self.end.mid())?;
        let drift = ticks(self.last.mid() - self.end.mid())?;
        let next = depth.renewal.as_ref().filter(|next| !next.ineligible[s]);
        // One more lot filled at H instead of swept at T.
        let swept = span(maker.sub(drift).and_then(|v| v.add(sweep)))?;
        let mut cash = maker.hull(span(drift.sub(sweep))?);
        let mut renewed = swept;
        let mut residual = [0.; 2];
        let mut repost = None;
        if let Some(next) = next {
            let fill = ticks(self.last.price[s] as f64 - self.last.mid())?;
            let loss = span(Interval::point(next.mark_loss[s]).scale(e.tick))?;
            cash = cash
                .hull(span(drift.add(fill))?)
                .hull(span(drift.sub(sweep).and_then(|v| v.sub(loss)))?);
            // A surviving order one rank further back loses at most one
            // renewal fill: the limit price instead of the sweep and the
            // mark loss of a live lot.
            let lost = span(fill.add(loss).and_then(|v| v.add(sweep)))?;
            residual = [-lost.upper.max(0.), (-lost.lower).max(0.)];
            if let Some(accept) = next.post_probability {
                if !(accept <= 1.) {
                    return Err(REFUSED);
                }
                let (min, max) = depth.renewal_limits[s];
                let (low, high) = ((min as f64).max(1.), (max as f64).min(posted - 1.));
                if accept > 0. && next.entry[s].is_some() && low <= high {
                    // A reposted remainder is swept, swept with the mark
                    // loss, or filled at T's touch.
                    renewed = swept.hull(span(swept.add(loss))?);
                    let entry = next.entry[s].unwrap_or_default() as f64;
                    if next.fresh[s].carry.fill(entry) > 0. && next.volume[s] > 0. && next.expected[s] != 0. {
                        renewed = renewed.hull(span(maker.sub(drift).and_then(|v| v.sub(fill)))?);
                    }
                    // Filled lots at which the remainder is reposted.
                    repost = Some((posted - high, posted - low));
                }
            }
        }
        let hold = self.hold_cash(position, e);
        let cash = span(cash.scale(posted).and_then(|v| v.add(Interval::point(hold.gross)))
            .and_then(|v| v.add(Interval::point(initial))))?;
        let steep = span(marginal_utility(cash.lower, e.wealth))?.upper;
        let flat = span(marginal_utility(cash.upper, e.wealth))?.lower;
        let utility_rate = |cash: Interval| -> Result<[f64; 2], &'static str> {
            let scaled = |v: f64, slope: f64| span(Interval::point(v).mul(Interval::point(slope)));
            Ok([
                scaled(cash.lower, if cash.lower < 0. { steep } else { flat })?.lower,
                scaled(cash.upper, if cash.upper < 0. { flat } else { steep })?.upper,
            ])
        };
        let plain = utility_rate(swept)?;
        let renewed = utility_rate(renewed)?;
        let residual = [
            span(Interval::point(residual[0]).mul(Interval::point(steep)))?.lower,
            span(Interval::point(residual[1]).mul(Interval::point(steep)))?.upper,
        ];

        let anchor = behind.anchor.net;
        let mut magnitude = behind.du.abs();
        let mut state = |filled: f64, rank: f64| -> Result<f64, &'static str> {
            let cash = self.settle(hold, exit, e, depth, None, (filled, rank), initial)?;
            let value = utility_gain(cash.net, anchor, initial, e.wealth) + cash.renewal_gain;
            if !value.is_finite() {
                return Err("Unknown: nonfinite paired utility");
            }
            magnitude = magnitude.max(value.abs());
            Ok(value)
        };
        let mut moved = false;
        let mut prior = None::<([f64; 3], Interval)>;
        let mut node = |lots: f64| -> Result<Interval, &'static str> {
            let (most, _) = front.project(lots);
            let (least, queue) = back.project(lots);
            if !(least <= most && [most, least, queue].into_iter().all(whole)) {
                return Err(REFUSED);
            }
            if let Some((key, range)) = prior && key == [most, least, queue] {
                return Ok(range);
            }
            moved |= most != least || queue > 0.;
            let mut range = None::<Interval>;
            let mut join = |piece: Interval| range = Some(range.map_or(piece, |v| v.hull(piece)));
            if most >= 1. {
                let low = least.max(1.);
                let pieces = match repost {
                    Some((start, end)) => [
                        (low, most.min(start - 1.), plain),
                        (low.max(start), most.min(end), renewed),
                        (low.max(end + 1.), most, plain),
                    ],
                    None => [(low, most, plain), (1., 0., plain), (1., 0., plain)],
                };
                for (from, to, rate) in pieces {
                    if from > to { continue; }
                    let a = state(from, 0.)?;
                    let b = if to > from { state(to, 0.)? } else { a };
                    join(segment_range(a, b, to - from, rate)?);
                }
            }
            if least == 0. {
                // No lot filled. The surviving order renews behind any
                // queue from none (a hidden depth low) to the residual of
                // the last rank.
                let a = state(0., 0.)?;
                let b = if queue > 0. { state(0., queue)? } else { a };
                join(segment_range(a, b, queue, residual)?);
            }
            let range = range.ok_or(REFUSED)?;
            prior = Some(([most, least, queue], range));
            Ok(range)
        };
        let mut total = Interval::point(0.);
        let mut mass = Interval::point(0.);
        for &(lots, p) in &nodes.0 {
            if p == 0. { break; }
            let p = Interval::point(p);
            total = span(total.weighted(p, node(lots)?))?;
            mass = span(mass.add(p))?;
        }
        let zero = node(0.)?;
        total = span(Interval::point(1.).sub(mass).and_then(|rest| rest.mul(zero))
            .and_then(|v| total.add(v)))?;
        if !moved {
            return Ok(None);
        }
        // The exact value at one rank is a rounded sum of at most eleven
        // node terms of a few operations each, on utilities and on cash
        // over wealth no larger than this magnitude.
        let wealth_scale = steep * (cash.lower.abs().max(cash.upper.abs()) + initial.abs());
        let rounding = 64. * f64::EPSILON * (magnitude + wealth_scale);
        let lower = (total.lower - rounding).min(behind.du);
        let upper = (total.upper + rounding).max(behind.du);
        if !(lower.is_finite() && upper.is_finite()) {
            return Err("Unknown: nonfinite paired utility");
        }
        Ok(Some([lower, upper]))
    }
}

impl Query {
    pub(in crate::control) fn bounded_post(&self, actions: [Action; 2]) -> bool {
        actions.iter().enumerate().any(|(s, a)| {
            a.new
                .is_some_and(|leg| self.incomplete[s].get() & (1u64 << leg.k) != 0)
        })
    }

    pub(in crate::control) fn opening_interval(
        &self,
        actions: [Action; 2],
        e: Economics,
        tilt: [f64; 2],
        shift: [f64; 2],
        // The Keep law of this FIFO pair, as in tilted_metered. Required
        // when a side already rests.
        baseline: Option<&[KeepValue]>,
        work: &mut dyn SolverWork,
    ) -> Result<Score, &'static str> {
        // Each side is a fresh Post, or an order which stays or is
        // cancelled at its own rank. An amendment splits one side's fills
        // over two prices and two arrivals and keeps the refusal.
        if self.rows.len() != self.depth.len()
            || actions.iter().any(|a| {
                a.termination || a.amend_trace || a.cancel_trace
                    || if a.old.is_some() { a.new.is_some() } else { a.change != a.new.is_some() }
            })
        {
            return Err("Unknown: non-opening missing FIFO");
        }
        if actions.iter().enumerate().any(|(s, a)| {
            a.old.is_some_and(|(leg, _)| leg.k >= self.b.anchors(s) || leg.n <= 0 || leg.n > (1i64 << 53))
        }) {
            return Err("Unknown: invalid valuation inputs");
        }
        let resting = actions.iter().any(|a| a.old.is_some());
        let a = [0, 1].map(|s| {
            let mut bound = actions[s].bind_depth(&self.b, s);
            bound.cancel_ns = self.b.cancel;
            bound
        });
        let zero = Interval::point(0.);
        let mut classes = [Class {
            mass: zero,
            tilted: zero,
            utility: zero,
            support: None,
        }; 4];
        let mut normalizer = zero;
        let mut reserved = 0_f64;
        let sizes = [0, 1].map(|s| {
            a[s].new.map_or(0, |l| l.n)
                .max(a[s].old.map_or(0, |(l, _)| l.n))
                .max(self.pending_amend_remaining[s]) as f64
        });
        // Only an installed Post carries the placement correction.
        let shift = [0, 1].map(|s| if a[s].new.is_some() { shift[s] } else { 0. });
        let scale = [0, 1, 2, 3].map(|g| {
            let x = if g & 1 != 0 { shift[0] } else { 0. };
            let y = if g & 2 != 0 { shift[1] } else { 0. };
            let z = if g == 3 { self.pair_shift(a) } else { 0. };
            arith(|| {
                Interval::point(x)
                    .add(Interval::point(y))?
                    .add(Interval::point(z))?
                    .exp()
            })
        });
        for ((row, w), depth) in self.rows.iter().zip(&self.depth) {
            let mut caps = [0i64; 2];
            // Lots each side has certainly filled by H on this path.
            let mut floors = [0i64; 2];
            let mut missing = false;
            let mut unresolved_exit = None;
            let common = depth.metered(work, || {
                row.inventory_value(e, depth, self.service, self.initial, self.deadline)
            })?;
            for s in 0..2 {
                let Some((leg, _)) = a[s].old else { continue };
                // The same conditions under which calibrated() reads the
                // resting order's own fills at its rank.
                let level = &row.leg[s][leg.k];
                if !self.b.same_anchor(&row.start, s, leg.k)
                    || level.outside && level.total.fill(0.) > 0.
                    || a[s].change && row.cancellation(level, a[s].cancel_ns).is_none()
                {
                    return Err("Unknown: entry queue coverage");
                }
                let (lots, _) = a[s].filled(row, s);
                if !(lots >= 0. && lots <= leg.n as f64 && lots.fract() == 0.) {
                    return Err("Unknown: invalid service support");
                }
                caps[s] = lots as i64;
                // A protective stop after the other side's first fill can
                // cut this service short at any earlier lot.
                floors[s] = if self.protection_ns.is_some_and(|ns| ns < row.h) { 0 } else { caps[s] };
            }
            for s in 0..2 {
                let Some(leg) = a[s].new else { continue };
                if !self.b.same_anchor(&row.start, s, leg.k) || leg.n <= 0 || leg.n > (1i64 << 53) {
                    return Err("Unknown: missing opening price");
                }
                let l = &row.leg[s][leg.k];
                let entry = l.entries[0].conditional(a[s].visible);
                if entry.outside && reduces_inventory(s, e.inventory) {
                    unresolved_exit = Some((s, leg));
                    missing = true;
                }
                missing |= !entry.identified(l.total, false);
                let all = (l.total.at - entry.before.at) + (l.total.through - entry.before.through);
                if !all.is_finite() || all < 0. {
                    return Err("Unknown: invalid service support");
                }
                caps[s] = leg.n.min(all.ceil() as i64);
            }
            let exact = if missing {
                None
            } else {
                Some(row.protected_fills(a, row.fills(a), self.protection_ns)?)
            };
            let mut row_scale: Option<Interval> = None;
            let gain_hull = |cash| paired_gain(cash, common, self.initial, e.wealth);
            // At fixed signed inventory the exit law is fixed. Entry cash
            // and log tilt are affine in matched lots. Monotonic utility
            // thus needs at most two endpoints per class, never a lot grid.
            for g in 0..4 {
                let include = [g & 1 != 0, g & 2 != 0];
                let lo = [0, 1].map(|s| if include[s] { floors[s].max(1) } else { 0 });
                let hi = [0, 1].map(|s| if include[s] { caps[s] } else { 0 });
                // A certain fill excludes the classes without it.
                if (0..2).any(|s| lo[s] > hi[s] || !include[s] && floors[s] > 0) {
                    continue;
                }
                let mut utility_range: Option<Interval> = None;
                let mut log_range: Option<Interval> = None;
                let mut observe = |fills: Fills| -> Result<(), &'static str> {
                    charge(work, 1)?;
                    let gain = |cash: Value| utility_span(cash.gain_span(common, self.initial, e.wealth));
                    let mut u = if g == 0 && unresolved_exit.is_some() {
                        // No placement leaves exactly the inventory baseline.
                        Interval::point(0.)
                    } else {
                        gain(depth.metered(work, || {
                            row.value(
                                fills,
                                a,
                                e,
                                depth,
                                self.service,
                                self.initial,
                                1.,
                                self.deadline,
                                None,
                            )
                        })?)?
                    };
                    if g == 0
                        && let Some((s, leg)) = unresolved_exit
                    {
                        let cash = carry_cash_hull(row, depth, e, s, leg, work)?;
                        u = u.hull(gain_hull(cash)?);
                    }
                    let log = arith(|| {
                        Interval::point(fills[0].0)
                            .scale(tilt[0])?
                            .add(Interval::point(fills[1].0).scale(tilt[1])?)?
                            .scale(row.end.mid() - row.start.mid())
                    })?;
                    utility_range = Some(utility_range.map_or(u, |v| v.hull(u)));
                    log_range = Some(log_range.map_or(log, |v| v.hull(log)));
                    Ok(())
                };
                if let Some(fills) = exact {
                    if fills.map(|f| f.0 > 0.) != include {
                        continue;
                    }
                    observe(fills)?;
                } else if lo == hi {
                    observe([0, 1].map(|s| {
                        let n = lo[s] as f64;
                        a[s].new.or(a[s].old.map(|(leg, _)| leg)).map_or((0., 0.), |leg| {
                            (
                                n,
                                n * (row.start.px(s, leg.k) as f64 - row.start.mid()),
                            )
                        })
                    }))?;
                } else {
                    let cash = opening_cash_hull(row, depth, a, e, lo, hi, work)?;
                    utility_range = Some(gain_hull(cash)?);
                    let lots = |s: usize| Interval::new(lo[s] as f64, hi[s] as f64);
                    log_range = Some(arith(|| {
                        lots(0)?
                            .scale(tilt[0])?
                            .add(lots(1)?.scale(tilt[1])?)?
                            .scale(row.end.mid() - row.start.mid())
                    })?);
                }
                let u = utility_range.ok_or("Unknown: missing utility support")?;
                let log = log_range.ok_or("Unknown: missing tilt support")?;
                let class = &mut classes[g];
                arith(|| {
                    let mass = if missing {
                        Interval::new(0., *w)?
                    } else {
                        Interval::point(*w)
                    };
                    let d = log.exp()?.mul(mass)?;
                    class.mass = class.mass.add(mass)?;
                    class.tilted = class.tilted.add(d)?;
                    class.utility = class.utility.weighted(d, u)?;
                    Ok(())
                })?;
                class.support = Some(class.support.map_or(u, |v| v.hull(u)));
                let factor = scale[g].clone()?;
                row_scale = Some(row_scale.map_or(factor, |v| v.hull(factor)));
            }
            let row_scale = row_scale.ok_or("Unknown: path class")?;
            normalizer = arith(|| normalizer.add(row_scale.scale(*w)?))?;
            reserved = reserved.max(
                capital_lots(e.inventory as f64, sizes)
                    * (row.h as f64 + 2. * row.release_ns as f64)
                    * 1e-9,
            );
        }
        let mut sum = zero;
        for (g, class) in classes.into_iter().enumerate() {
            if class.support.is_none() {
                continue;
            }
            let (factor, mean) = (scale[g].clone()?, class.mean()?);
            sum = arith(|| sum.add(class.mass.mul(factor)?.mul(mean)?))?;
        }
        let mut bound = arith(|| sum.div_positive(normalizer))?;
        if resting {
            // The sum above is Σ w_A (U_A − U_B) under the candidate's
            // law. Keep has no missing entry: its own law and values are
            // exact at this FIFO pair. w_A(A−B) − w_K(K−B) is the paired
            // difference tilted_metered integrates.
            let cache = baseline
                .filter(|cache| cache.len() == self.rows.len())
                .ok_or("Unknown: missing Keep measure")?;
            {
                let mut data = self.calibration.try_borrow_mut().map_err(|_| "Unknown: nested calibration")?;
                self.keep_law(a, e, tilt, cache, &mut data, work)?;
            }
            let mut keep = zero;
            for ((cell, (row, _)), depth) in cache.iter().zip(&self.rows).zip(&self.depth) {
                let (k, weight) = (*cell.get().ok_or("Unknown: missing Keep measure")?)?;
                let common = depth.metered(work, || {
                    row.inventory_value(e, depth, self.service, self.initial, self.deadline)
                })?;
                let gain = utility_span(k.gain_span(common, self.initial, e.wealth))?;
                keep = span(keep.weighted(Interval::point(weight), gain))?;
            }
            bound = span(bound.sub(keep))?;
        }
        Ok(Score {
            bounded: true,
            gain: bound.lower,
            arithmetic: Some(bound),
            reserved_lot_seconds: reserved,
            unobserved_service: [true; 2],
            ..Score::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_hull_encloses_exhaustive_cross_zero_release_and_renewal() {
        let mut row = super::super::tests::sample();
        let actions = [Action::post(Leg {
            k: 0,
            n: 8,
        }); 2];
        let mut depth = PathDepth {
            fresh_limits: [(2, 7); 2],
            renewal_limits: [(1, 8); 2],
            ..PathDepth::default()
        };
        let mut next = Renewal {
            post_probability: Some(0.6),
            ..Renewal::default()
        };
        for s in 0..2 {
            depth.push(s, 2, 1.);
            depth.push(s, 3, 3.);
            depth.push(s, 20, 2.);
            row.release[s].queue = Some(0);
            row.release[s].late.at = 2.;
            row.release[s].volume = [2.; 2];
            next.entry[s] = Some(0);
            next.mark_loss[s] = 4.;
            next.volume[s] = 1.;
            next.expected[s] = 1.;
            let price = row.last.price[s];
            next.fresh[s].record_carry(4, s, price, price, 1., true);
        }
        depth.renewal = Some(next);
        for inventory in -4..=4 {
            let e = Economics {
                inventory,
                wealth: 100.,
                tick: 1.,
            };
            for (lo, hi) in [([1, 0], [8, 0]), ([0, 1], [0, 8]), ([1, 1], [8, 7])] {
                let mut work = 100;
                let hull = opening_cash_hull(&row, &depth, actions, e, lo, hi, &mut work).unwrap();
                for bid in lo[0]..=hi[0] {
                    for ask in lo[1]..=hi[1] {
                        let fills = [
                            (bid as f64, -(bid as f64)),
                            (ask as f64, ask as f64),
                        ];
                        let position = FilledPosition::new(fills, e);
                        let exit = row.exit_order(position, actions, e, &depth).unwrap();
                        for out in 0..=exit.capacity() as usize {
                            let cash = row
                                .settle(row.hold_cash(position, e), exit, e, &depth, None, (out as f64, 0.), 0.)
                                .unwrap();
                            assert!(hull.contains(cash.net) && hull.contains(cash.expected_net));
                            let value = utility(cash.net, e.wealth) + cash.renewal_gain;
                            assert!(
                                utility(hull.lower, e.wealth) <= value
                                    && value <= utility(hull.upper, e.wealth)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn missing_rank_covers_both_sides_of_flat_without_rank_scan() {
        let mut row = super::super::tests::sample();
        let mut depth = PathDepth::default();
        depth.push(0, 10, 1.);
        depth.push(1, 10, 3.);
        let leg = Leg {
            k: 0,
            n: 8,
        };
        row.end.price = [101, 103];
        row.last.price = [97, 99];
        for s in 0..2 {
            let e = Economics {
                inventory: -sign(s) * 3,
                wealth: 100.,
                tick: 1.,
            };
            row.leg[s][0].tail.carry.at = 8.;
            let mut work = 2;
            let bound = carry_cash_hull(&row, &depth, e, s, leg, &mut work).unwrap();
            assert_eq!(work, 0);
            for rank in 0..=9 {
                let rank = rank as f64;
                let exit = ExitOrder {
                    retain_partial: false,
                    carry: Some((leg, 8., rank)),
                    prints: row.leg[s][0].tail.carry,
                    rank,
                    posted: 8.,
                    price: row.start.px(s, 0),
                    open: None,
                };
                for out in 0..=exit.capacity() as usize {
                    let cash = row
                        .settle(
                            row.hold_cash(FilledPosition::new([(0., 0.); 2], e), e),
                            exit,
                            e,
                            &depth,
                            None,
                            (out as f64, 0.),
                            0.,
                        )
                        .unwrap();
                    assert!(bound.contains(cash.net));
                }
            }
            row.leg[s][0].tail.carry.at = 1e9;
            assert_eq!(
                bound,
                carry_cash_hull(&row, &depth, e, s, leg, &mut 2).unwrap()
            );
        }
    }

    #[test]
    fn opening_work_scales_with_depth_not_lots() {
        let row = super::super::tests::sample();
        let mut depth = PathDepth::default();
        for s in 0..2 {
            depth.push(s, 1_000_000, 1.);
        }
        let e = Economics {
            inventory: 0,
            wealth: 100.,
            tick: 1.,
        };
        let evaluate = |n, work: &mut usize| {
            let actions = [Action::post(Leg { k: 0, n }); 2];
            opening_cash_hull(&row, &depth, actions, e, [1; 2], [n; 2], work)
        };
        let mut small = 100;
        let mut large = 100;
        evaluate(2, &mut small).unwrap();
        evaluate(1_000_000, &mut large).unwrap();
        assert_eq!(small, large);
        assert!(evaluate(1_000_001, &mut large).is_ok());
        assert!(evaluate(1_000_002, &mut large).is_err());
        assert!(evaluate(2, &mut 0).is_err());
    }
}

// Complete the missing evidence in every way: the level's size at
// arrival, a depth low hidden in an uncovered frame (a lower rank cap) and
// a low hidden after the last print (the pending minimum inherited into
// renewal). The exact utility of each completion must lie in the span.
#[test]
fn open_reverse_rank_encloses_every_rank_cap_and_hidden_low() {
    let base = super::tests::sample();
    let service = [[3.; 2]; 2];
    // T's touch, renewal mark loss in ticks and minimum renewal lots:
    // an unchanged touch with residual-rank renewal, a favourable and an
    // adverse move, and a mark gain which makes a renewal fill a loss.
    let paths = [([99, 101], 1., 1), ([100, 102], -3., 3), ([98, 100], 4., 2), ([99, 101], -3., 1)];
    for s in 0..2 {
        for (last, loss, min) in paths {
            for (through, gap) in [(0., None), (1., None), (0., Some(1.))] {
                let mut row = base.clone();
                row.last.price = last;
                let mut depth = PathDepth {
                    fresh_limits: [(1, i64::MAX); 2],
                    renewal_limits: [(min, 6); 2],
                    ..PathDepth::default()
                };
                for side in 0..2 {
                    depth.push(side, 2, 1.);
                    depth.push(side, 3, 3.);
                    depth.push(side, 20, 2.);
                }
                let release = &mut row.release[s];
                release.late.at = 5.;
                release.late.through = through;
                release.volume = [7.; 2];
                // Unseen at arrival, or seen at six lots and lost after one.
                release.queue = gap.map(|_| 6);
                release.gap_at = Some(gap.unwrap_or(0.));
                let mut next = Renewal { post_probability: Some(0.6), ..Renewal::default() };
                next.entry[s] = Some(1);
                next.mark_loss[s] = loss;
                next.volume[s] = 4.;
                next.expected[s] = 2.;
                let touch = row.last.price[s];
                next.fresh[s].record_carry(4, s, touch, touch, 3., true);
                next.tails[s].record_carry(4, s, touch, touch, 3., true);
                depth.renewal = Some(next);
                for lots in [1, 2, 4, 7] {
                    let e = Economics {
                        inventory: -sign(s) * lots,
                        wealth: 100.,
                        tick: 1.,
                    };
                    let price = |row: &Sample| {
                        row.value([(0., 0.); 2], [Action::default(); 2], e, &depth, service, 0., 1., None, None)
                    };
                    let open = price(&row).unwrap();
                    assert!(price(&row).and_then(Value::exact).is_err() || open.open.is_none());
                    let [lower, upper] = open.du_span();
                    let ranks = if gap.is_some() { 6..=6 } else { 0..=9 };
                    for rank in ranks {
                        for cap in [None, Some(1.), Some(2.), Some(4.), Some(6.)] {
                            // A low after g lots cannot cap below g.
                            if cap.zip(gap).is_some_and(|(cap, g)| cap < g) { continue; }
                            for pending in [None, Some(0), Some(1)] {
                                let mut done = row.clone();
                                let release = &mut done.release[s];
                                release.queue = Some(rank);
                                release.gap_at = None;
                                release.late.rank_cap = cap;
                                release.pending = DepthMinimum(pending);
                                let exact = price(&done).unwrap();
                                assert!(exact.open.is_none());
                                assert_eq!(exact.anchor.net, open.anchor.net);
                                assert!(
                                    lower <= exact.du && exact.du <= upper,
                                    "side {s} lots {lots} rank {rank} cap {cap:?} low {pending:?}: {} outside [{lower}, {upper}]",
                                    exact.du,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
fn release_fixture(row: &mut Sample, s: usize, last: [i64; 2], loss: f64, min: i64) -> PathDepth {
    row.last.price = last;
    let mut depth = PathDepth {
        fresh_limits: [(1, i64::MAX); 2],
        renewal_limits: [(min, 6); 2],
        ..PathDepth::default()
    };
    for side in 0..2 {
        depth.push(side, 2, 1.);
        depth.push(side, 3, 3.);
        depth.push(side, 20, 2.);
    }
    let mut next = Renewal { post_probability: Some(0.6), ..Renewal::default() };
    next.entry[s] = Some(1);
    next.mark_loss[s] = loss;
    next.volume[s] = 4.;
    next.expected[s] = 2.;
    let touch = row.last.price[s];
    next.fresh[s].record_carry(4, s, touch, touch, 3., true);
    next.tails[s].record_carry(4, s, touch, touch, 3., true);
    depth.renewal = Some(next);
    depth
}

// T's touch, renewal mark loss in ticks and minimum renewal lots: an
// unchanged touch with residual-rank renewal, one-tick moves either way,
// a mark gain which makes a renewal fill a loss, and three-tick moves
// either way, where a lot filled at H is better or worse than the sweep
// depending on the ladder level it would have reached, with and without a
// legal renewal quantity.
#[cfg(test)]
const RELEASE_PATHS: [([i64; 2], f64, i64); 8] = [
    ([99, 101], 1., 1), ([100, 102], -3., 3), ([98, 100], 4., 2), ([99, 101], -3., 1),
    ([102, 104], 1., 1), ([96, 98], 1., 1), ([102, 104], 1., 7), ([96, 98], 1., 7),
];

// A reducing Post survives H and its level loses depth coverage during
// release. Whatever the queue was, at any rank cap and residual renewal
// rank, each service it can receive leaves cash inside the hull.
#[test]
fn carried_post_hull_needs_no_release_depth() {
    let base = super::tests::sample();
    for s in 0..2 {
        for (last, loss, min) in RELEASE_PATHS {
            for lots in [3, 8, 11] {
                let mut row = base.clone();
                let depth = release_fixture(&mut row, s, last, loss, min);
                let leg = Leg { k: 0, n: 8 };
                let e = Economics {
                    inventory: -sign(s) * lots,
                    wealth: 100.,
                    tick: 1.,
                };
                let tail = &mut row.leg[s][0].tail;
                tail.carry.at = 6.;
                tail.carry.through = 1.;
                tail.carry_gap_at = Some(2.);
                let mut work = usize::MAX;
                let bound = carry_cash_hull(&row, &depth, e, s, leg, &mut work).unwrap();
                let position = FilledPosition::new([(0., 0.); 2], e);
                for rank in 0..=9 {
                    for cap in [None, Some(2.), Some(4.)] {
                        let mut prints = row.leg[s][0].tail.carry;
                        prints.rank_cap = cap;
                        let rank = rank as f64;
                        let exit = ExitOrder {
                            retain_partial: 8. <= lots as f64,
                            carry: Some((leg, 8., rank)),
                            prints,
                            rank,
                            posted: 8.,
                            price: row.start.px(s, 0),
                            open: None,
                        };
                        for out in 0..=exit.capacity() as usize {
                            for queue in [0., 1., 3.] {
                                let cash = row
                                    .settle(row.hold_cash(position, e), exit, e, &depth, None, (out as f64, queue), 0.)
                                    .unwrap();
                                assert!(bound.contains(cash.net) && bound.contains(cash.expected_net));
                                let value = utility(cash.net, e.wealth) + cash.renewal_gain;
                                assert!(
                                    utility(bound.lower, e.wealth) <= value && value <= utility(bound.upper, e.wealth),
                                    "side {s} lots {lots} rank {rank} cap {cap:?} out {out} queue {queue}",
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

// A long position posts a bid. On the path where it fills, candidate and
// Keep release different quantities behind the same unseen ask queue. On
// the other path they are the same order. Every pair of ranks on the
// two paths must give a gain inside the published interval.
#[test]
fn unseen_reverse_queue_bounds_the_paired_gain_over_keep() {
    let mut row = super::tests::sample();
    row.last.levels[0] = std::sync::Arc::new(vec![(99, 2), (98, 10)]);
    let release = &mut row.release[1];
    release.queue = None;
    release.gap_at = Some(0.);
    release.late.at = 2.;
    release.volume = [3.; 2];
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    next.leg[0][0].total = Print::default();
    let e = Economics {
        inventory: 2,
        wealth: 100.,
        tick: 1.,
    };
    let actions = [Action::post(Leg { k: 0, n: 2 }), Action::default()];
    let price = |row: &Sample, next: &Sample| {
        let mut q = super::tests::query(row, next);
        q.service[0][1] = 2.;
        let cache = [KeepValue::new(), KeepValue::new()];
        let mut work = usize::MAX;
        q.tilted_metered(actions, e, [0.; 2], [0.; 2], Some(&cache), &mut work).unwrap()
    };
    let bound = price(&row, &next);
    assert!(bound.bounded);
    let interval = bound.arithmetic.unwrap();
    assert_eq!(bound.gain, interval.lower);
    for first in 0..=4 {
        for second in 0..=4 {
            let mut done = [row.clone(), next.clone()];
            for (path, rank) in done.iter_mut().zip([first, second]) {
                path.release[1].queue = Some(rank);
                path.release[1].gap_at = None;
            }
            let exact = price(&done[0], &done[1]);
            assert!(!exact.bounded);
            assert!(interval.contains(exact.gain), "ranks {first}, {second}: {} outside {interval:?}", exact.gain);
        }
    }
    // With no fill on either path the candidate and Keep are one order
    // at every rank: the unseen queue cannot move the comparison.
    let mut idle = row.clone();
    idle.leg[0][0].total = Print::default();
    let same = price(&idle, &next);
    assert!(!same.bounded);
    assert_eq!(same.gain, 0.);
}

// An ask rests at each of its own ranks while a bid is posted behind a
// level the path did not observe. Complete that entry at every rank: the
// exact paired gain over Keep, with the placement and pair corrections
// moving the candidate's law away from Keep's, must lie in the interval.
#[test]
fn missing_entry_beside_a_resting_order_encloses_every_entry_rank() {
    let leg = Leg { k: 0, n: 2 };
    let e = Economics {
        inventory: 0,
        wealth: 100.,
        tick: 1.,
    };
    let mut row = super::tests::sample();
    row.leg[1][0].total.at = 4.;
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    let entry = &mut row.leg[0][0].entries[0];
    entry.outside = true;
    entry.queue = None;
    for cancel in [false, true] {
        for resting in [0, 3, 5] {
            let actions = [
                Action::post(leg),
                Action { old: Some((leg, resting)), change: cancel, ..Action::default() },
            ];
            for shift in [0., 0.25] {
                for pair in [-1., 0., 1.] {
                    let query = |row: &Sample| {
                        let mut q = super::tests::query(row, &next);
                        q.association[3] = pair;
                        q
                    };
                    let q = query(&row);
                    let mut audit = crate::control::select::ServiceEvidence::default();
                    let mut book = q.b.clone();
                    book.resting[1] = true;
                    let covered = Query { b: book, ..query(&row) };
                    assert!(covered.service_profile(0, leg, leg.n, e, covered.fair_ticks()[1], &mut audit).is_some());
                    let cache = [KeepValue::new(), KeepValue::new()];
                    let mut work = usize::MAX;
                    let bound = q
                        .opening_interval(actions, e, [0.; 2], [shift, 0.], Some(&cache), &mut work)
                        .unwrap();
                    let interval = bound.arithmetic.unwrap();
                    assert!(bound.bounded && bound.gain == interval.lower);
                    for rank in [0, 1, 2, 3, 5] {
                        let mut done = row.clone();
                        let entry = &mut done.leg[0][0].entries[0];
                        entry.outside = false;
                        entry.queue = Some(rank);
                        let cache = [KeepValue::new(), KeepValue::new()];
                        let exact = query(&done)
                            .tilted_metered(actions, e, [0.; 2], [shift, 0.], Some(&cache), &mut work)
                            .unwrap();
                        assert!(
                            interval.contains(exact.gain),
                            "cancel {cancel} resting {resting} shift {shift} pair {pair} rank {rank}: {} outside {interval:?}",
                            exact.gain,
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn mixed_pending_prices_are_inside_the_hull() {
    let mut row = super::tests::sample();
    row.end.price = [98, 100];
    row.last.price = [103, 105];
    let old = Leg {
        k: 0,
        n: 8,
    };
    let new = Leg {
        k: 1,
        n: 8,
    };
    let mut depth = PathDepth::default();
    depth.push(0, 20, 1.);
    depth.push(1, 20, 2.);
    for s in 0..2 {
        for inventory in -3..=3 {
            let e = Economics {
                inventory,
                wealth: 100.,
                tick: 1.,
            };
            let sibling = (3., 3. * sign(s) as f64);
            let bound =
                pending_positive(&row, &depth, e, s, old, Some(new), 8, sibling, &mut 100).unwrap();
            for n in 1..=8 {
                for first in 0..=n {
                    let offset = |leg: Leg| row.start.px(s, leg.k) as f64 - row.start.mid();
                    let mut fills = [sibling; 2];
                    fills[s] = (
                        n as f64,
                        first as f64 * offset(old) + (n - first) as f64 * offset(new),
                    );
                    let cash = row.cash(fills, e, &depth, None).unwrap();
                    assert!(bound.contains(cash.net));
                }
            }
        }
    }
}

#[test]
fn release_budget_refusal_is_not_a_cached_keep_failure() {
    let row = super::tests::sample();
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    let q = super::tests::query(&row, &next);
    let e = Economics {
        inventory: 1,
        wealth: 100.,
        tick: 1.,
    };
    let cache = [KeepValue::new(), KeepValue::new()];
    let eval = |work: &mut usize| {
        q.tilted_metered(
            [Action::default(); 2],
            e,
            [0.; 2],
            [0.; 2],
            Some(&cache),
            work,
        )
    };
    assert_eq!(eval(&mut 0).unwrap_err(), "Unknown: release work budget");
    assert!(cache[0].get().is_none());
    assert_eq!(eval(&mut 100).unwrap().gain, 0.);
    assert!(cache[0].get().is_some());
}
