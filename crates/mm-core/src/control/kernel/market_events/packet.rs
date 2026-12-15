//! One arrival, one draw of K, K exchangeable labels at the left limit. No order,
//! reaction, report, new excitation or time advance between labels.
//! Aggregate queue service before applying FIFO. Price responses are
//! additive displacements from the common pre-packet book.
use super::{Change, JointMark, ModelState, PredictedEvent, Result, SolverWork, normalize};
use crate::control::inventory::reserve_solver_items;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd)]
struct Impact {
    // At least one label has no identified joint successor. This atom
    // absorbs the entire packet, including every other label's effect.
    stopped: bool,
    service: [u64; 2],
    touch: [u64; 2],
    away: [u64; 2],
    delta: [i64; 2],
}

impl Impact {
    fn of(mark: &JointMark, bbo: [i64; 2], condition: usize) -> Result<Self> {
        if mark.condition != condition || !mark.observed || mark.phase.is_some() {
            return Err("Unknown: joint packet projection not closed".into());
        }
        let mut x = Self::default();
        for &c in &mark.changes {
            match c {
                Change::Serve { side, lots, .. } => x.service[side] = lots,
                Change::LevelRemove { side, lots } => x.touch[side] = lots,
                Change::OwnLevelRemove { side, lots } => x.away[side] = lots,
                Change::EconomicBbo(Some(next)) => x.delta = [next[0] - bbo[0], next[1] - bbo[1]],
                _ => return Err("Unknown: unsupported simultaneous trade change".into()),
            }
        }
        Ok(x)
    }

    fn add(mut self, rhs: Self, caps: &Self) -> Result<Self> {
        if self.stopped || rhs.stopped {
            return Ok(Self {
                stopped: true,
                ..Self::default()
            });
        }
        for i in 0..2 {
            self.service[i] = self.service[i]
                .saturating_add(rhs.service[i])
                .min(caps.service[i]);
            self.touch[i] = self.touch[i]
                .saturating_add(rhs.touch[i])
                .min(caps.touch[i]);
            self.away[i] = self.away[i].saturating_add(rhs.away[i]).min(caps.away[i]);
            self.delta[i] = self.delta[i]
                .checked_add(rhs.delta[i])
                .ok_or("packet displacement overflow")?;
        }
        Ok(self)
    }

    fn mark(
        self,
        state: &ModelState,
        bbo: [i64; 2],
        tick: i64,
        probability: f64,
    ) -> Result<JointMark> {
        let core = &state.core;
        let mut next = bbo;
        let mut changes = Vec::with_capacity(7);
        for side in 0..2 {
            next[side] = bbo[side]
                .checked_add(self.delta[side])
                .ok_or("packet price overflow")?;
            let mut touch = self.touch[side];
            let mut away = self.away[side];
            if let Some(order) = core.orders[side] {
                let lots = self.service[side];
                let price_ticks = order.price_ticks;
                if lots > 0 {
                    changes.push(Change::Serve {
                        side,
                        price_ticks,
                        lots,
                    });
                }
                // A second mark sees neither the original queue ahead
                // nor an additional copy of the resting order.
                let external = order.ahead.min(lots)
                    + lots
                        .saturating_sub(order.ahead)
                        .saturating_sub(order.remaining);
                if price_ticks.checked_mul(tick) == Some(bbo[side]) {
                    touch = external.min(core.touch_lots[side].unwrap_or(0));
                } else if let Some(level) = core.own_level[side] {
                    away = external.min(level.lots);
                }
            } else {
                touch = touch.min(core.touch_lots[side].unwrap_or(0).saturating_sub(1));
            }
            if away > 0 {
                changes.push(Change::OwnLevelRemove { side, lots: away });
            }
            if touch > 0 && next[side] == bbo[side] {
                changes.push(Change::LevelRemove { side, lots: touch });
            }
        }
        if next[0] <= 0 || next[1] <= next[0] {
            return Err("Unknown: joint packet impact outside the book".into());
        }
        changes.push(Change::EconomicBbo(Some(next)));
        Ok(JointMark {
            probability,
            changes,
            condition: core.market,
            phase: None,
            observed: true,
        })
    }
}

type Distribution = BTreeMap<Impact, f64>;
fn put(map: &mut Distribution, x: Impact, mass: f64, work: &mut dyn SolverWork) -> Result<()> {
    if !mass.is_finite() || mass <= 0. {
        return Err("Unknown: compound packet probability out of range".into());
    }
    if !map.contains_key(&x) {
        // Reserve the atom and tree node overhead before allocation.
        crate::control::inventory::reserve_tree_entry(work, map)?;
    }
    *map.entry(x).or_default() += mass;
    Ok(())
}

pub(super) fn compose(
    state: &ModelState,
    tick: i64,
    law: &crate::joint::hawkes::Parameters,
    labels: impl Iterator<Item = (usize, f64)>,
    events: &mut Vec<PredictedEvent>,
    start: usize,
    work: &mut dyn SolverWork,
) -> Result<f64> {
    // Each label provides the rate of the unresolved part separately.
    // event.rate carries *only* the identified part, with conditional marks.
    if law.packet_sizes.last().is_none_or(|p| p.0 == 1) || events.len() == start {
        let mut lost = 0.;
        let mut n = 0;
        for (_, r) in labels {
            lost += r;
            n += 1;
        }
        if n != events.len() - start {
            return Err("packet label count mismatch".into());
        }
        if lost > 0. {
            let mut index = 0;
            events.retain(|e| {
                index += 1;
                index <= start || e.rate > 0.
            });
        }
        return Ok(lost);
    }
    let (den, _) = law.packet_totals()?;
    let core = &state.core;
    let bbo = core
        .economic_bbo_atoms
        .ok_or("Unknown: no book for packet")?;
    let mut caps = Impact::default();
    for i in 0..2 {
        caps.touch[i] = core.touch_lots[i].unwrap_or(0);
        caps.away[i] = core.own_level[i].map_or(0, |l| l.lots);
        if let Some(o) = core.orders[i] {
            caps.service[i] = caps.away[i]
                .max(caps.touch[i])
                .max(o.ahead)
                .saturating_add(o.remaining);
        }
    }
    reserve_solver_items::<(usize, f64)>(work, events.len() - start)?;
    let labels: Vec<_> = labels.collect();
    let rate: f64 = events[start..]
        .iter()
        .zip(&labels)
        .map(|(e, (_, missing))| e.rate + missing)
        .sum();
    let stop = Impact {
        stopped: true,
        ..Impact::default()
    };
    let mut labels = labels.into_iter();
    let rho = law.shared_direction;
    let mut single = Distribution::new();
    let mut grouped = BTreeMap::<usize, (f64, Distribution)>::new();
    for event in events.drain(start..) {
        let (i, missing) = labels.next().ok_or("missing packet channel")?;
        let mut conditional = if rho > 0. {
            let cell = grouped.entry(i).or_default();
            cell.0 += event.rate + missing;
            Some(&mut cell.1)
        } else {
            None
        };
        if missing > 0. {
            put(&mut single, stop, missing / rate, work)?;
            if let Some(d) = conditional.as_deref_mut() {
                put(d, stop, missing, work)?;
            }
        }
        work.charge(event.marks.len())?;
        for m in event.marks {
            if m.probability == 0. {
                continue;
            }
            let x = Impact::of(&m, bbo, core.market)?;
            put(&mut single, x, m.probability * (event.rate / rate), work)?;
            if let Some(d) = conditional.as_deref_mut() {
                put(d, x, m.probability * event.rate, work)?;
            }
        }
    }
    if labels.next().is_some() {
        return Err("unused packet channel".into());
    }
    let mut all = Distribution::new();
    let mut mix = |distribution: Distribution, weight: f64| -> Result<()> {
        if weight == 0. {
            return Ok(());
        }
        let mut power = Distribution::new();
        put(&mut power, Impact::default(), 1., work)?;
        let mut size = 0;
        for &(k, n) in &law.packet_sizes {
            while size < k {
                work.charge(
                    power
                        .len()
                        .saturating_mul(distribution.len())
                        .saturating_add(1),
                )?;
                let mut next = Distribution::new();
                for (&head, &p) in &power {
                    for (&label, &q) in &distribution {
                        put(&mut next, head.add(label, &caps)?, p * q, work)?;
                    }
                }
                // Only two consecutive convolution powers coexist.
                let bytes = crate::control::inventory::btree_heap(&power);
                power = next;
                work.release_scratch(bytes);
                size += 1;
            }
            for (&x, &p) in &power {
                put(&mut all, x, p * (n as f64 / den as f64) * weight, work)?;
            }
        }
        let bytes = crate::control::inventory::btree_heap(&power);
        drop(power);
        work.release_scratch(bytes);
        Ok(())
    };
    mix(single, 1. - rho)?;
    for (channel_rate, mut conditional) in grouped.into_values() {
        for value in conditional.values_mut() {
            *value /= channel_rate;
        }
        mix(conditional, rho * channel_rate / rate)?;
    }
    let missing = all.remove(&stop).unwrap_or(0.);
    let known = if missing == 0. {
        1.
    } else {
        all.values().sum::<f64>()
    };
    if (missing + known - 1.).abs() > 64. * f64::EPSILON * (all.len() + 1) as f64 {
        return Err("Unknown: packet mass does not close".into());
    }
    if known == 0. {
        return Ok(rate);
    }
    reserve_solver_items::<(JointMark, [Change; 7])>(work, all.len())?;
    let mut marks = all
        .into_iter()
        .map(|(x, p)| x.mark(state, bbo, tick, p / known))
        .collect::<Result<Vec<_>>>()?;
    normalize(&mut marks)?;
    let stopped = rate * missing;
    if (missing > 0. && stopped == 0.) || rate * known == 0. {
        return Err("Unknown: packet hazard underflows".into());
    }
    events.push(PredictedEvent {
        rate: rate * known,
        marks,
    });
    Ok(stopped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{
        condition::tests::law,
        kernel::generator::tests::{base, order},
    };

    #[test]
    fn two_labels_share_the_clock_and_consume_each_queue_once() {
        let mut process = law(0.1);
        process.packet_sizes = vec![(2, 1)];
        process.shared_direction = 0.5;
        let mut state = base();
        state.core.touch_lots = [Some(4); 2];
        let mut events = Vec::new();
        for side in 0..2 {
            let price_ticks = 100 + side as i64;
            let mut live = order(1 + side as u64, price_ticks, 1);
            live.ahead = 1;
            state.core.orders[side] = Some(live);
            events.push(PredictedEvent {
                rate: [1., 3.][side],
                marks: vec![JointMark {
                    changes: vec![
                        Change::Serve {
                            side,
                            price_ticks,
                            lots: 1,
                        },
                        Change::LevelRemove { side, lots: 1 },
                        Change::EconomicBbo(Some([100, 101])),
                    ],
                    condition: 0,
                    phase: None,
                    observed: true,
                    probability: 1.,
                }],
            });
        }
        // One unit of the second channel's three units is unobserved.
        // Fully identified K=2 mass is the mixture of (3/4)^2 and
        // 1/4 + (3/4)(2/3)^2. Censor the whole packet on the complement.
        let mut partial = events.clone();
        partial[1].rate = 2.;
        let stopped = compose(
            &state,
            1,
            &process,
            [(0, 0.), (1, 1.)].into_iter(),
            &mut partial,
            0,
            &mut usize::MAX.clone(),
        )
        .unwrap();
        assert!((stopped - 41. / 24.).abs() < 1e-14);
        assert!((partial[0].rate + stopped - 4.).abs() < 1e-14);
        normalize(&partial[0].marks).unwrap();
        compose(
            &state,
            1,
            &process,
            (0..2).map(|i| (i, 0.)),
            &mut events,
            0,
            &mut usize::MAX.clone(),
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].rate, 4.);
        assert_eq!(events[0].marks.len(), 3);
        for m in &events[0].marks {
            let mut served = [0; 2];
            for &change in &m.changes {
                match change {
                    Change::Serve { side, lots, .. } => served[side] = lots,
                    Change::LevelRemove { lots, .. } => assert_eq!(lots, 1),
                    _ => {}
                }
            }
            assert_eq!(
                m.probability,
                match served {
                    [2, 0] => 5. / 32.,
                    [1, 1] => 6. / 32.,
                    [0, 2] => 21. / 32.,
                    _ => panic!(),
                }
            );
        }
    }
}
