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
    swept: [bool; 2],
    touch: [u64; 2],
    away: [u64; 2],
    delta: [i64; 2],
}

impl Impact {
    fn of(mark: &JointMark, tick: i64, condition: usize) -> Result<Self> {
        if mark.condition != condition || !mark.observed || mark.phase.is_some() {
            return Err("Unknown: joint packet projection not closed".into());
        }
        let mut x = Self { swept: mark.swept, ..Self::default() };
        for &c in &mark.changes {
            match c {
                Change::Serve { side, lots, .. } => x.service[side] = lots,
                Change::LevelRemove { side, lots } => x.touch[side] = lots,
                Change::OwnLevelRemove { side, lots } => x.away[side] = lots,
                Change::EconomicBbo(Some(_)) => {
                    for i in 0..2 {
                        x.delta[i] = mark.demand_delta[i].checked_mul(tick)
                            .ok_or("Unknown: compound price offset overflow")?;
                    }
                }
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
            self.swept[i] |= rhs.swept[i];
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
    ) -> Result<Option<JointMark>> {
        let core = &state.core;
        let mut next = bbo;
        let mut changes = Vec::with_capacity(7);
        for side in 0..2 {
            next[side] = bbo[side]
                .checked_add(self.delta[side])
                .ok_or("packet price overflow")?;
            // The last external touch lot survives a retained best unless
            // our own order is actually at that price. A deeper order
            // cannot hold up an otherwise empty best.
            let mut touch = self.touch[side].min(core.touch_lots[side].unwrap_or(0).saturating_sub(1));
            let mut away = self.away[side];
            let mut serve = None;
            if let Some(order) = core.orders[side] {
                let lots = self.service[side];
                let price_ticks = order.price_ticks;
                let price = price_ticks.checked_mul(tick).ok_or("packet order price overflow")?;
                if lots.saturating_sub(order.ahead) < order.remaining && super::beyond(side,next[side],price) {
                    next[side]=price;
                }
                if lots > 0 {
                    serve = Some(Change::Serve {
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
            }
            if away > 0 {
                changes.push(Change::OwnLevelRemove { side, lots: away });
            }
            // A full fill can retire the tracked own level immediately.
            changes.extend(serve);
            if touch > 0 && next[side] == bbo[side] {
                changes.push(Change::LevelRemove { side, lots: touch });
            }
        }
        if next[0] <= 0 || next[1] <= next[0] {
            return Ok(None);
        }
        changes.push(Change::EconomicBbo(Some(next)));
        Ok(Some(JointMark { cash_exit: false, swept: self.swept, driver: 0, demand_delta: [0; 2],
            probability,
            changes,
            condition: core.market,
            phase: None,
            observed: true,
        }))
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
    opening: bool,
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
    // A singleton is independent of shared_direction. Preserve each
    // external driver and the full per-driver execution support for tilt.
    let singles = law.packet_sizes.first().filter(|x| x.0 == 1).map_or(0, |x| x.1);
    let share = singles as f64 / den as f64;
    let compound = (den - singles) as f64 / den as f64;
    let mut single_missing = 0.;
    for event in &mut events[start..] {
        let (i, missing) = labels.next().ok_or("missing packet channel")?;
        let mut conditional = if rho > 0. {
            let cell = grouped.entry(i).or_default();
            cell.0 += event.rate + missing;
            Some(&mut cell.1)
        } else {
            None
        };
        if missing > 0. {
            single_missing += missing * share;
            put(&mut single, stop, missing / rate, work)?;
            if let Some(d) = conditional.as_deref_mut() {
                put(d, stop, missing, work)?;
            }
        }
        work.charge(event.marks.len())?;
        for m in &event.marks {
            if m.probability == 0. {
                continue;
            }
            let x = Impact::of(m, tick, core.market)?;
            put(&mut single, x, m.probability * (event.rate / rate), work)?;
            if let Some(d) = conditional.as_deref_mut() {
                put(d, x, m.probability * event.rate, work)?;
            }
        }
        if share > 0. && event.rate > 0. && event.rate * share == 0. {
            return Err("Unknown: singleton clock underflows".into());
        }
        event.rate *= share;
    }
    let mut index = 0;
    events.retain(|e| {
        index += 1;
        index <= start || e.rate > 0.
    });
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
            if k == 1 { continue; }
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
    let mut missing = all.remove(&stop).unwrap_or(0.);
    // Check the completed packet *after* applying retained-order
    // constraints. A valid unconstrained move can cross the held price.
    // An eligible opening can stop even when no label was missing.
    work.charge(all.len())?;
    reserve_solver_items::<(JointMark, [Change; 7])>(work, all.len())?;
    let mut marks = Vec::with_capacity(all.len());
    let mut known = 0.;
    let terms = all.len() + 1;
    for (impact, probability) in all {
        match impact.mark(state, bbo, tick, probability)? {
            Some(mark) => { known += probability; marks.push(mark); }
            None if opening => missing += probability,
            None => return Err("Unknown: joint packet impact outside the book".into()),
        }
    }
    if (missing + known - compound).abs() > 64. * f64::EPSILON * terms as f64 * compound {
        return Err("Unknown: packet mass does not close".into());
    }
    let stopped = rate.mul_add(missing, single_missing);
    if (missing > 0. && rate * missing == 0.) || (known > 0. && rate * known == 0.) {
        return Err("Unknown: packet hazard underflows".into());
    }
    if known == 0. { return Ok(stopped); }
    for mark in &mut marks { mark.probability /= known; }
    normalize(&mut marks)?;
    if events.len() == events.capacity() {
        reserve_solver_items::<PredictedEvent>(work, 1)?;
        events.try_reserve_exact(1).map_err(|_| crate::control::inventory::allocation_refused(work, "compound event"))?;
    }
    events.push(PredictedEvent {
        rate: rate * known,
        marks,
    });
    Ok(stopped)
}

#[test]
fn compound_service_aggregates_once_and_preserves_strict_sweeps() {
    let caps = Impact { service: [9,8], ..Impact::default() };
    let a = Impact { service: [2,1], ..Impact::default() };
    let b = Impact { service: [2,8], swept: [false,true], ..Impact::default() };
    let total = a.add(b,&caps).unwrap();
    assert_eq!(total.service,[4,8]);
    assert_eq!(total.swept,[false,true]);
    assert!(total == b.add(a,&caps).unwrap());
}
