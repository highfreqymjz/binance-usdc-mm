//! Certified Maker completion, conditional on the actual outstanding
//! lots. The economic cut is not a cancel, IOC or report event.
use super::{ConditionRow, Interval, ModelState, PhaseLaw, ProductionLaw, Result, SolverWork};
use crate::control::model::ServiceCondition;
use crate::control::publication::ReleaseInputs;
use crate::control::value::PoissonTails;
use std::sync::OnceLock;

#[derive(Clone, Copy, Default)]
pub(super) struct Service {
    rate: [f64; 2],
    batch: [u64; 2],
    post: Option<(f64, f64)>,
}

/// A lower bound on the answer hazard and the conditional applied
/// fraction at any age. A phase advance is never an answer.
fn post_floor(law: &PhaseLaw) -> Option<(f64, f64)> {
    if law.immediate != [0.; 3] || law.phases.is_empty() {
        return None;
    }
    let mut slow = f64::INFINITY;
    let mut share = 1.0_f64;
    for phase in &law.phases {
        let yes = Interval::point(phase.answer[0]);
        let all = yes
            .add(Interval::point(phase.answer[1]))
            .ok()?
            .add(Interval::point(phase.answer[2]))
            .ok()?;
        if all.lower <= 0. || yes.lower <= 0. {
            return None;
        }
        slow = slow.min(all.lower);
        share = share.min(yes.div_positive(all).ok()?.lower);
    }
    Some((slow, share))
}

/// One immutable release, one guaranteed interval T_g - T. Index by
/// bottleneck (buy service, sell service, Post). No per-order time grid.
#[derive(Default)]
pub(super) struct Completion {
    law: OnceLock<Service>,
    clocks: [OnceLock<(f64, PoissonTails)>; 3],
}

impl Completion {
    fn probability(
        &self,
        service: Service,
        counts: [u64; 3],
        duration: Interval,
        work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let (post, share) = service.post.unwrap_or((0., 0.));
        let rates = [service.rate[0], service.rate[1], post];
        let Some(index) = (0..3)
            .filter(|&i| counts[i] > 0)
            .min_by(|&i, &j| rates[i].total_cmp(&rates[j]))
        else {
            return Ok(0.);
        };
        let Some(n) = counts.iter().try_fold(0_u64, |sum, &k| sum.checked_add(k)) else {
            return Ok(0.);
        };
        let mean = duration.scale(rates[index])?.lower;
        if mean <= 0. {
            return Ok(0.);
        }
        let slot = &self.clocks[index];
        let (stored, table) = match slot.get() {
            Some(pair) => pair,
            None => {
                let table = PoissonTails::admitted(mean, work)?;
                slot.get_or_init(|| (mean, table))
            }
        };
        if *stored != mean {
            return Ok(0.);
        }
        let tail = table.at(n - 1);
        let mut p = Interval::point(tail.survival).sub(Interval::point(tail.survival_error))?;
        for _ in 0..counts[2] {
            p = p.scale(share)?;
        }
        Ok(p.lower.max(0.))
    }
}

impl ProductionLaw<'_> {
    /// A guaranteed service subclock, even after any Hawkes transition.
    /// Only count transitions with complete, deterministic FIFO service
    /// on every resolved mark. The full marked operator retains all others.
    fn service_floor(&self, work: &mut dyn SolverWork) -> Result<Service> {
        let mut floor = Service {
            rate: [f64::INFINITY; 2],
            batch: [u64::MAX; 2],
            post: self.phases[0].as_ref().ok().and_then(post_floor),
        };
        for (leaf, row) in self.condition.iter().enumerate() {
            let ConditionRow::Built { trades, .. } = row else {
                continue;
            };
            work.charge(trades.len() + 1)?;
            let mut rates = [Interval::point(0.); 2];
            for (i, t) in trades.iter().enumerate() {
                if t.rate <= 0. || t.quantity.1.is_none() {
                    continue;
                }
                let side = match self.aggressor.get(t.channel) {
                    Some(-1) => 0,
                    Some(1) => 1,
                    _ => continue,
                };
                let before = work.refusals();
                let resolved = match self.resolve(leaf, i, t, work) {
                    Ok(r) => r,
                    Err(e) if e.starts_with("Unknown:") && !work.refused_since(before) => continue,
                    Err(e) => return Err(e),
                };
                if resolved.missing > 0. || resolved.unobserved.is_some() {
                    continue;
                }
                let mut batch = u64::MAX;
                for (_, shares, _) in &resolved.entries {
                    work.charge(shares.marks.len())?;
                    for (mark, _) in &shares.marks {
                        let n = mark
                            .ordinary_lots
                            .and_then(|v| u64::try_from(v).ok())
                            .unwrap_or(0);
                        let condition = ServiceCondition {
                            side,
                            distance_ticks: 0,
                            order_lots: 1,
                            ordinary_lots: n,
                        };
                        if n == 0
                            || self.service.allocation_probability(condition) != 1.0
                            || mark.price_offset_ticks != 0
                            || mark.bid_change_ticks != 0
                            || mark.ask_change_ticks != 0
                            || mark.touch_quantities.is_some()
                        {
                            batch = 0;
                            break;
                        }
                        batch = batch.min(n);
                    }
                }
                if batch > 0 && batch != u64::MAX {
                    floor.batch[side] = floor.batch[side].min(batch);
                    rates[side] = rates[side].add(Interval::point(t.rate))?;
                }
            }
            for side in 0..2 {
                floor.rate[side] = floor.rate[side].min(rates[side].lower);
            }
        }
        for r in &mut floor.rate {
            if !r.is_finite() {
                *r = 0.;
            }
        }
        Ok(floor)
    }

    pub(super) fn maker_completion(
        &self,
        state: &ModelState,
        duration: Interval,
        release: &ReleaseInputs<'_>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<(f64, Interval)>> {
        let core = &state.core;
        let (Some(g), Some([bid, ask]), Some(memo)) =
            (self.growth, core.economic_bbo_atoms, self.boundaries)
        else {
            return Ok(None);
        };
        if core.awaiting_receipt.iter().any(Option::is_some)
            || core.inventory.unsigned_abs() > 1
            || !release.rolling
            || !release.funding.is_empty()
            || release.operating_end_ns >= release.cutoff_ns
        {
            return Ok(None);
        }
        let table = &memo.completion;
        let service = match table.law.get() {
            Some(s) => *s,
            None => {
                let s = self.service_floor(work)?;
                *table.law.get_or_init(|| s)
            }
        };
        // On the solvent, unchanged-touch subset there are at most two
        // ordinary fills. A fill can vacate only its own side. Earlier
        // service or removals on the other side only help its FIFO.
        let mut counts = [0_u64; 3];
        let mut hazard = Interval::point(g.shift_rate);
        let mut relevant = false;
        for side in 0..2 {
            if (core.inventory > 0 && side == 0) || (core.inventory < 0 && side == 1) {
                if core.pending[side].is_some() || core.orders[side].is_some() {
                    return Ok(None);
                }
                continue;
            }
            let ahead = match (core.orders[side], core.pending[side]) {
                (Some(o), None) if o.remaining == 1 => {
                    relevant = true;
                    o.ahead
                }
                (None, cmd) => {
                    if let Some(c) = cmd {
                        if !c.replacement.is_some_and(|o| o.lots == 1) {
                            return Ok(None);
                        }
                        relevant = true;
                    } else {
                        // A single opening fill triggers the ordinary
                        // visible inventory reaction. No assumed legal
                        // repost if a future Mark band can reject it.
                        let Some(a) = &release.reference.absorption else {
                            return Ok(None);
                        };
                        if core.inventory != 0
                            || a.band.is_some()
                            || a.limits
                                .check([bid, ask][side], a.lot_atoms, false)
                                .is_err()
                        {
                            return Ok(None);
                        }
                    }
                    let (Ok((join, _)), Some(level)) =
                        (self.level_rates(side), core.touch_lots[side])
                    else {
                        return Ok(None);
                    };
                    hazard = hazard.add(Interval::point(join))?;
                    counts[2] += 1;
                    level
                }
                _ => return Ok(None),
            };
            if service.rate[side] <= 0. {
                return Ok(None);
            }
            let Some(events) = (ahead / service.batch[side]).checked_add(1) else {
                return Ok(None);
            };
            counts[side] = events;
        }
        if !relevant {
            return Ok(None);
        }
        // Serialise even concurrent tasks. A virtual clock of the
        // slowest rate supplies n successes. Charge shifts and joins
        // over the longest possible remaining time, but credit service
        // only over the guaranteed interval after T, including first hits.
        let guaranteed =
            Interval::from_integer(i128::from(release.cutoff_ns - release.operating_end_ns))
                .div_positive(Interval::point(1e9))?;
        let success = table.probability(service, counts, guaranteed, work)?;
        let mass = Interval::point(success)
            .sub(hazard.scale(duration.upper)?)?
            .lower;
        if mass <= 0. {
            return Ok(None);
        }
        let contract = release.contract;
        let spread = Interval::from_integer(contract.notional(ask - bid, contract.units().lot)?)
            .div_positive(Interval::from_integer(
                10_i128.pow(contract.money_decimals.into()),
            ))?;
        Ok(Some((
            mass,
            if core.inventory == 0 {
                spread
            } else {
                spread.scale(0.5)?
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::phases::Phase;

    #[test]
    fn two_fifo_services_and_post_preserve_rejections_and_deadline() {
        let mut law = PhaseLaw {
            phases: vec![Phase {
                answer: [3., 0., 1.],
                advance: 0.,
            }],
            breakpoints: vec![],
            immediate: [0.; 3],
        };
        for t in [0.0_f64, 1e-12, 0.01, 1., 10.] {
            let x = 4. * t;
            let exact = 0.75 * (1. - (-x).exp() * (1. + x + x * x / 2.));
            let s = Service {
                post: post_floor(&law),
                rate: [4.; 2],
                batch: [1; 2],
            };
            let lower = Completion::default()
                .probability(s, [1; 3], Interval::point(t), &mut usize::MAX.clone())
                .unwrap();
            assert!(lower >= 0. && lower <= exact + 1e-14 && exact - lower < 1e-10);
        }
        law.phases.insert(
            0,
            Phase {
                answer: [0.; 3],
                advance: 4.,
            },
        );
        assert_eq!(post_floor(&law), None);
    }
}
