//! Partial identification for flat openings. Each origin has one unit
//! of kernel mass, even if its FIFO minimum is missing.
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
        if e.inventory != 0
            || self.initial != 0.
            || self.rows.len() != self.fees.len()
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
            Interval::point(x).add(Interval::point(y))?.exp()
        });
        for ((row, w), fees) in self.rows.iter().zip(&self.fees) {
            let mut caps = [0i64; 2];
            let mut missing = false;
            for s in 0..2 {
                let Some(leg) = a[s].new else { continue };
                if !self.b.same_anchor(&row.start, s, leg.k) || leg.n <= 0 || leg.n > (1i64 << 53) {
                    return Err("Unknown: missing opening price".into());
                }
                let l = &row.leg[s][leg.k];
                let entry = l.entries[0].conditional(a[s].visible);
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
                    let cash =
                        row.value(fills, a, e, fees, self.service, 0., 1., self.deadline, None)?;
                    let u = Interval::point(utility(cash.anchor.net, e.wealth))
                        .add(Interval::point(cash.du))?;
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
                } else {
                    for q in lo[0] - hi[1]..=hi[0] - lo[1] {
                        let low = lo[1].max(lo[0] - q);
                        let high = hi[1].min(hi[0] - q);
                        for ask in [low, high] {
                            let fills = [0, 1].map(|s| {
                                let n = (if s == 0 { ask + q } else { ask }) as f64;
                                a[s].new.map_or((0., 0., 0.), |leg| {
                                    (
                                        n,
                                        n * (row.start.px(s, leg.k) as f64 - row.start.mid()),
                                        n * leg.fee,
                                    )
                                })
                            });
                            observe(fills)?;
                            if low == high {
                                break;
                            }
                        }
                    }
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
            reserved = reserved
                .max(capital_lots(0., sizes) * (row.h as f64 + 2. * row.release_ns as f64) * 1e-9);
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
            gain: bound.lower,
            arithmetic: Some(bound),
            reserved_lot_seconds: reserved,
            unobserved_service: [true; 2],
            ..Score::default()
        })
    }
}
