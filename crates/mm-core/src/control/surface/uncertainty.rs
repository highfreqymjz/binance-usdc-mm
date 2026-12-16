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
    fn mean(self) -> crate::Result<Interval> {
        let support = self.support.ok_or("Unknown: empty execution class")?;
        if self.tilted.lower <= 0. {
            return Ok(support);
        }
        self.utility
            .div_positive(self.tilted)?
            .clamp(support.lower, support.upper)
    }
}

fn terminal_unit(
    row: &Sample,
    fees: &Fees,
    e: Economics,
    s: usize,
    max: f64,
    renew: bool,
    work: &mut dyn SolverWork,
) -> crate::Result<Interval> {
    let side = -sign(s) as f64;
    let last = fees.exit[1 - s].partition_point(|p| p.lots < max);
    let depth = fees.exit[1 - s]
        .get(..=last)
        .ok_or("Unknown: terminal depth")?;
    work.charge(depth.len())?;
    let movement = Interval::point(row.last.mid() - row.end.mid())
        .scale(side)?
        .scale(e.tick)?;
    let mut sweep = Interval::point(depth[0].marginal);
    for level in depth {
        sweep = sweep.hull(Interval::point(level.marginal));
    }
    let mut route = movement.sub(sweep)?;
    if renew {
        if let Some(next) = fees.renewal.as_ref().filter(|v| !v.ineligible[s]) {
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
}

// Post may survive H without a fill. Unknown FIFO rank affects only the
// service obtained. Include every out in [0,capacity], even an overfill
// past flat. Bound the residual separately on either side of zero.
pub(super) fn carry_cash_hull(
    row: &Sample,
    fees: &Fees,
    e: Economics,
    s: usize,
    leg: Leg,
    work: &mut dyn SolverWork,
) -> crate::Result<Interval> {
    let tail = row.leg[s][leg.k].tail;
    if tail.carry_gap_at.is_some() || e.inventory.unsigned_abs() > 1u64 << 53 {
        return Err("Unknown: missing release depth".into());
    }
    let qty = (e.inventory as f64).abs();
    let max = tail.carry.fill(0.).min(leg.n as f64);
    let side = -sign(s) as f64;
    let hold = Interval::point(row.end.mid() - row.start.mid())
        .scale(e.inventory as f64)?
        .scale(e.tick)?;
    let maker = Interval::point(row.start.px(s, leg.k) as f64 - row.end.mid())
        .scale(side)?
        .scale(e.tick)?
        .sub(Interval::point(leg.fee))?;
    let residual = terminal_unit(row, fees, e, s, qty, true, work)?;
    let before_flat = |out: f64| hold.add(maker.scale(out)?)?.add(residual.scale(qty - out)?);
    let mut range = before_flat(0.)?.hull(before_flat(max.min(qty))?);
    if max > qty {
        let over = terminal_unit(row, fees, e, 1 - s, max - qty, false, work)?;
        range = range.hull(hold.add(maker.scale(max)?)?.add(over.scale(max - qty)?)?);
    }
    Ok(range)
}

// A positive opening fill cannot carry an old order into release. Each
// remaining lot either exits at H's reverse limit, sweeps at T, or is
// covered by the renewal. Bound the cash of each route before taking
// expectations. This also covers arbitrary dependence between services.
fn opening_cash_hull(
    row: &Sample,
    fees: &Fees,
    actions: [Action; 2],
    e: Economics,
    lo: [i64; 2],
    hi: [i64; 2],
    work: &mut dyn SolverWork,
) -> crate::Result<Interval> {
    let inventory = e.inventory as i128;
    let low = inventory + lo[0] as i128 - hi[1] as i128;
    let high = inventory + hi[0] as i128 - lo[1] as i128;
    if low < -(1i128 << 53) || high > 1i128 << 53 {
        return Err("Unknown: inventory precision".into());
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
            let (floor, cap) = fees.fresh_limits[s];
            let legal = min.max(1).max(floor as i128) <= max.min(cap as i128);
            route = terminal_unit(
                row,
                fees,
                e,
                s,
                max as f64,
                legal && row.release[s].queue.is_some(),
                work,
            )?;
            if legal {
                let release = &row.release[s];
                if release.queue.is_none() && !release.identified() {
                    return Err("Unknown: reverse queue coverage".into());
                }
                if release.queue.is_some() {
                    if release.gap_at.is_some() || fees.reverse_unpriced[s] {
                        return Err("Unknown: incomplete reverse evidence".into());
                    }
                    let maker = Interval::point(row.end.price[s] as f64 - row.end.mid())
                        .scale(side)?
                        .scale(e.tick)?
                        .sub(Interval::point(fees.maker[s]))?;
                    route = route.hull(maker);
                }
            }
        }
        // Piecewise affine for each extreme per-lot route. Vertices of
        // the clipped fill rectangle are at a box edge or the flat line.
        let hold = Interval::point(row.end.mid() - row.start.mid())
            .scale(side)?
            .scale(e.tick)?;
        let unit = hold.add(route)?;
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
                work.charge(1)?;
                let mut value = unit.scale(q.abs() as f64)?;
                for (j, n) in [ask + delta, ask].into_iter().enumerate() {
                    if let Some(leg) = actions[j].new {
                        let edge =
                            (row.start.mid() - row.start.px(j, leg.k) as f64) * sign(j) as f64;
                        value = value.add(
                            Interval::point(edge)
                                .scale(e.tick)?
                                .sub(Interval::point(leg.fee))?
                                .scale(n as f64)?,
                        )?;
                    }
                }
                cash = Some(cash.map_or(value, |v| v.hull(value)));
            }
        }
    }
    cash.ok_or_else(|| "Unknown: empty opening cash".into())
}

pub(super) fn paired_gain(
    cash: Interval,
    common: Value,
    initial: f64,
    wealth: f64,
) -> crate::Result<Interval> {
    let gain = |net| utility_gain(net, common.anchor.net, initial, wealth);
    Interval::new(gain(cash.lower).next_down(), gain(cash.upper).next_up())?
        .sub(Interval::point(common.du))
}

// A positive pending fill precludes inheriting a fresh opening order.
// Hold the sibling's observed execution fixed, with its actual mixed
// prices and fees. At fixed total, every old/new split is inside the
// cash hull of the two pure prices, even when those endpoints overfill
// one individual generation.
pub(super) fn pending_positive(
    row: &Sample,
    fees: &Fees,
    e: Economics,
    s: usize,
    old: Leg,
    replacement: Option<Leg>,
    hold: i64,
    sibling: (f64, f64, f64),
    work: &mut dyn SolverWork,
) -> crate::Result<Interval> {
    if !(sibling.0 >= 0. && sibling.0 <= (1u64 << 53) as f64 && sibling.0.fract() == 0.) {
        return Err("Unknown: pending sibling lot precision".into());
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
            fees,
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
    range
        .add(
            Interval::point(sibling.1)
                .scale(sign(s) as f64)?
                .scale(e.tick)?,
        )?
        .sub(Interval::point(sibling.2))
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
        work: &mut dyn SolverWork,
    ) -> crate::Result<Score> {
        if self.rows.len() != self.fees.len()
            || actions
                .iter()
                .any(|a| a.old.is_some() || a.termination || a.change != a.new.is_some())
        {
            return Err("Unknown: non-opening missing FIFO".into());
        }
        let a = [0, 1].map(|s| actions[s].bind_depth(&self.b, s));
        let zero = Interval::point(0.);
        let mut classes = [Class {
            mass: zero,
            tilted: zero,
            utility: zero,
            support: None,
        }; 4];
        let mut normalizer = zero;
        let mut reserved = 0_f64;
        let sizes = a.map(|v| v.new.map_or(0., |l| l.n as f64));
        let scale = [0, 1, 2, 3].map(|g| {
            let x = if g & 1 != 0 { shift[0] } else { 0. };
            let y = if g & 2 != 0 { shift[1] } else { 0. };
            let z = if g == 3 { self.pair_shift(a) } else { 0. };
            Interval::point(x)
                .add(Interval::point(y))?
                .add(Interval::point(z))?
                .exp()
        });
        for ((row, w), fees) in self.rows.iter().zip(&self.fees) {
            let mut caps = [0i64; 2];
            let mut missing = false;
            let mut unresolved_exit = None;
            let common = fees.metered(work, || {
                row.inventory_value(e, fees, self.service, self.initial, self.deadline)
            })?;
            for s in 0..2 {
                let Some(leg) = a[s].new else { continue };
                if !self.b.same_anchor(&row.start, s, leg.k) || leg.n <= 0 || leg.n > (1i64 << 53) {
                    return Err("Unknown: missing opening price".into());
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
                    return Err("Unknown: invalid service support".into());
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
                let lo = include.map(i64::from);
                let hi = [0, 1].map(|s| if include[s] { caps[s] } else { 0 });
                if lo[0] > hi[0] || lo[1] > hi[1] {
                    continue;
                }
                let mut utility_range: Option<Interval> = None;
                let mut log_range: Option<Interval> = None;
                let mut observe = |fills: Fills| -> crate::Result<()> {
                    work.charge(1)?;
                    let gain = |cash: Value| {
                        Interval::point(cash.gain_over(common, self.initial, e.wealth))
                    };
                    let mut u = if g == 0 && unresolved_exit.is_some() {
                        // No placement leaves exactly the inventory baseline.
                        Interval::point(0.)
                    } else {
                        gain(fees.metered(work, || {
                            row.value(
                                fills,
                                a,
                                e,
                                fees,
                                self.service,
                                self.initial,
                                1.,
                                self.deadline,
                                None,
                            )
                        })?)
                    };
                    if g == 0
                        && let Some((s, leg)) = unresolved_exit
                    {
                        let cash = carry_cash_hull(row, fees, e, s, leg, work)?;
                        u = u.hull(gain_hull(cash)?);
                    }
                    let log = Interval::point(fills[0].0)
                        .scale(tilt[0])?
                        .add(Interval::point(fills[1].0).scale(tilt[1])?)?
                        .scale(row.end.mid() - row.start.mid())?;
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
                        a[s].new.map_or((0., 0., 0.), |leg| {
                            (
                                n,
                                n * (row.start.px(s, leg.k) as f64 - row.start.mid()),
                                n * leg.fee,
                            )
                        })
                    }))?;
                } else {
                    let cash = opening_cash_hull(row, fees, a, e, lo, hi, work)?;
                    utility_range = Some(gain_hull(cash)?);
                    let lots = |s: usize| Interval::new(lo[s] as f64, hi[s] as f64);
                    log_range = Some(
                        lots(0)?
                            .scale(tilt[0])?
                            .add(lots(1)?.scale(tilt[1])?)?
                            .scale(row.end.mid() - row.start.mid())?,
                    );
                }
                let u = utility_range.ok_or("Unknown: missing utility support")?;
                let density = log_range.ok_or("Unknown: missing tilt support")?.exp()?;
                let mass = if missing {
                    Interval::new(0., *w)?
                } else {
                    Interval::point(*w)
                };
                let d = density.mul(mass)?;
                let class = &mut classes[g];
                class.mass = class.mass.add(mass)?;
                class.tilted = class.tilted.add(d)?;
                class.utility = class.utility.weighted(d, u)?;
                class.support = Some(class.support.map_or(u, |v| v.hull(u)));
                let factor = scale[g].clone()?;
                row_scale = Some(row_scale.map_or(factor, |v| v.hull(factor)));
            }
            normalizer = normalizer.add(row_scale.ok_or("Unknown: path class")?.scale(*w)?)?;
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
            sum = sum.add(class.mass.mul(scale[g].clone()?)?.mul(class.mean()?)?)?;
        }
        let bound = sum.div_positive(normalizer)?;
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
            fee: 0.25,
        }); 2];
        let mut fees = Fees {
            fresh_limits: [(2, 7); 2],
            renewal_limits: [(1, 8); 2],
            ..Fees::default()
        };
        let mut next = Renewal {
            post_probability: Some(0.6),
            ..Renewal::default()
        };
        for s in 0..2 {
            fees.push(s, 2, 1., 0.);
            fees.push(s, 3, 3., 0.);
            fees.push(s, 20, 2., 0.);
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
        fees.renewal = Some(next);
        for inventory in -4..=4 {
            let e = Economics {
                inventory,
                wealth: 100.,
                tick: 1.,
            };
            for (lo, hi) in [([1, 0], [8, 0]), ([0, 1], [0, 8]), ([1, 1], [8, 7])] {
                let mut work = 100;
                let hull = opening_cash_hull(&row, &fees, actions, e, lo, hi, &mut work).unwrap();
                for bid in lo[0]..=hi[0] {
                    for ask in lo[1]..=hi[1] {
                        let fills = [
                            (bid as f64, -(bid as f64), 0.25 * bid as f64),
                            (ask as f64, ask as f64, 0.25 * ask as f64),
                        ];
                        let exit = row.exit_order(fills, actions, e, &fees).unwrap();
                        for out in 0..=exit.capacity() as usize {
                            let cash = row
                                .settle(fills, exit, e, &fees, None, (out as f64, 0.), 0.)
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
        let mut fees = Fees::default();
        fees.push(0, 10, 1., 0.);
        fees.push(1, 10, 3., 0.);
        let leg = Leg {
            k: 0,
            n: 8,
            fee: 0.25,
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
            let bound = carry_cash_hull(&row, &fees, e, s, leg, &mut work).unwrap();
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
                    fee: leg.fee,
                };
                for out in 0..=exit.capacity() as usize {
                    let cash = row
                        .settle(
                            [(0., 0., 0.); 2],
                            exit,
                            e,
                            &fees,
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
                carry_cash_hull(&row, &fees, e, s, leg, &mut 2).unwrap()
            );
        }
    }

    #[test]
    fn opening_work_scales_with_depth_not_lots() {
        let row = super::super::tests::sample();
        let mut fees = Fees::default();
        for s in 0..2 {
            fees.push(s, 1_000_000, 1., 0.);
        }
        let e = Economics {
            inventory: 0,
            wealth: 100.,
            tick: 1.,
        };
        let evaluate = |n, work: &mut usize| {
            let actions = [Action::post(Leg { k: 0, n, fee: 0. }); 2];
            opening_cash_hull(&row, &fees, actions, e, [1; 2], [n; 2], work)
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

#[test]
fn mixed_pending_prices_and_fees_are_inside_the_hull() {
    let mut row = super::tests::sample();
    row.end.price = [98, 100];
    row.last.price = [103, 105];
    let old = Leg {
        k: 0,
        n: 8,
        fee: 0.25,
    };
    let new = Leg {
        k: 1,
        n: 8,
        fee: 0.5,
    };
    let mut fees = Fees::default();
    fees.push(0, 20, 1., 0.);
    fees.push(1, 20, 2., 0.);
    for s in 0..2 {
        for inventory in -3..=3 {
            let e = Economics {
                inventory,
                wealth: 100.,
                tick: 1.,
            };
            let sibling = (3., 3. * sign(s) as f64, 0.75);
            let bound =
                pending_positive(&row, &fees, e, s, old, Some(new), 8, sibling, &mut 100).unwrap();
            for n in 1..=8 {
                for first in 0..=n {
                    let offset = |leg: Leg| row.start.px(s, leg.k) as f64 - row.start.mid();
                    let mut fills = [sibling; 2];
                    fills[s] = (
                        n as f64,
                        first as f64 * offset(old) + (n - first) as f64 * offset(new),
                        first as f64 * old.fee + (n - first) as f64 * new.fee,
                    );
                    let cash = row.cash(fills, e, &fees, None).unwrap();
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
