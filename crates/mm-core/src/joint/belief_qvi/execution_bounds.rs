//! Bounds for receipt intensity, execution obligations and accrued reward.
use super::*;
use qvi::cell_enclosure::Interval;

impl JointLaw {
    pub(super) fn sweep_slot_bound(&self, mode: usize, side: i8) -> Option<u32> {
        use super::super::parametric::{OrderPending, SideState};
        let orders = self.catalog.get(mode)?.sides.iter().filter(|(s, order)| {
            *s == side && matches!(order, SideState::Order { pending, .. } if !matches!(pending, OrderPending::Reduce(_)))
        }).count();
        u32::try_from(orders).ok()?.checked_add(1)
    }
}

impl PhysicalEventBinding {
    pub(super) fn delivery_slot_births(&self) -> Option<usize> {
        self.fill_legs
            .len()
            .checked_add(usize::from(self.completion.is_some()))
    }
}

pub(super) fn probability(mut x: Interval) -> Result<Interval> {
    x.lower = x.lower.max(0.0);
    x.upper = x.upper.min(1.0);
    x.validate()?;
    Ok(x)
}

impl JointKernel<'_> {
    /// Range of the actual selected immediate jump on paths whose physical
    /// coordinates were not retained. Only the source theta is fixed.
    pub(super) fn packet_jump_on(
        &self,
        flow: &str,
        label: &str,
        payload: &[(usize, f64)],
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut range: Option<Interval> = None;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            for mark in f.observations.iter().filter(|m| {
                observed_joint_label(&m.label) == observed_joint_label(label)
                    && matches_reset_payload(m, payload)
                    && !self
                        .law
                        .events_of(mode)
                        .any(|(_, e)| e.flow == flow && e.label == m.label)
            }) {
                for (i, row) in mark.wealth.iter().enumerate() {
                    domain.select(i);
                    for (j, wealth) in row.iter().enumerate() {
                        let rate = &mark.kernel[i][j];
                        if rate.intercept == 0.0
                            && rate.nonlinear.is_empty()
                            && rate.coefficients.iter().all(|&x| x == 0.0)
                        {
                            continue;
                        }
                        let v = domain.range(wealth)?;
                        range = Some(range.map_or(v, |r| Interval {
                            lower: r.lower.min(v.lower),
                            upper: r.upper.max(v.upper),
                        }));
                    }
                }
            }
        }
        range
    }
    /// Predictable rate of absolute wealth variation over a closed set of modes.
    /// A physical event is counted once. Activations and delivery phases have
    /// zero reward. The continuous inventory-price integral is separate.
    pub(super) fn abs_reward_rate_on(
        &self,
        flow: &str,
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut bound = 0.0_f64;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            for i in 0..self.model.hidden_states {
                domain.select(i);
                let abs = |v: Interval| Interval::point(v.lower.abs().max(v.upper.abs()));
                let mut row = abs(domain.range(&f.wealth_rate[i])?);
                let fifo = self.law.fifo.as_ref().filter(|params| params.flow == flow);
                if let Some(params) = fifo {
                    for (channel, side) in [(0, -1), (1, 1)] {
                        // A fill has a nonzero coefficient on the official Mark.
                        // The global physical domain leaves that axis unbounded.
                        if self.law.sweep_slot_bound(mode, side)? > 1
                            && domain.rate_cap(&params.rates[channel])?.upper > 0.0
                        {
                            return None;
                        }
                    }
                }
                let mut edge = |rate: &Affine, reward: &Affine| -> Option<()> {
                    let cost = domain.range(reward).map(abs);
                    if cost == Some(Interval::point(0.0)) {
                        return Some(());
                    }
                    let r = domain.rate_cap(rate)?;
                    if r.upper > 0.0 {
                        row = row.add(r.mul(cost?).ok()?).ok()?;
                    }
                    Some(())
                };
                for j in 0..self.model.hidden_states {
                    if j != i {
                        edge(&f.hidden_rates[i][j], &f.hidden_wealth[i][j])?;
                    }
                }
                for mark in f.observations.iter().filter(|mark| {
                    self.law.physical_event(mode, flow, &mark.label).is_some()
                }) {
                    for j in 0..self.model.hidden_states {
                        edge(&mark.kernel[i][j], &mark.wealth[i][j])?;
                    }
                }
                bound = bound.max(row.upper);
            }
        }
        Some(Interval::point(bound))
    }

    /// Bound the compensator of slot births over a closed set of modes.
    /// Only a physical event can create new fill legs or terminal claims.
    pub(super) fn delivery_slot_birth_rate_on(
        &self,
        flow: &str,
        modes: impl Iterator<Item = usize>,
    ) -> Option<Interval> {
        let mut domain = enclosure::GlobalPhysicalDomain::new(self.model);
        let mut cap = 0.0_f64;
        for mode in modes {
            let f = self.model.joint_mode_flow(mode, flow).ok()?;
            for i in 0..self.model.hidden_states {
                domain.select(i);
                let mut row = Interval::point(0.0);
                let fifo = self.law.fifo.as_ref().filter(|p| p.flow == flow);
                if let Some(params) = fifo {
                    for (channel, side) in [(0, -1), (1, 1)] {
                        let slots = self.law.sweep_slot_bound(mode, side)?;
                        row = row.add(domain.rate_cap(&params.rates[channel])?
                            .mul(Interval::point(f64::from(slots))).ok()?).ok()?;
                    }
                }
                for (_, e) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                    let slots = u32::try_from(e.delivery_slot_births()?).ok()?;
                    if slots == 0 {
                        continue;
                    }
                    let mark = f.observations.iter().find(|m| m.label == e.label)?;
                    for r in &mark.kernel[i] {
                        row = row
                            .add(
                                domain
                                    .rate_cap(r)?
                                    .mul(Interval::point(f64::from(slots)))
                                    .ok()?,
                            )
                            .ok()?;
                    }
                }
                cap = cap.max(row.upper);
            }
        }
        Some(Interval::point(cap))
    }

    pub(super) fn delivery_slot_burst_on(
        &self,
        flow: &str,
        modes: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        let dynamic = self.law.fifo.as_ref().is_some_and(|p| p.flow == flow);
        let mut maximum = 0;
        for mode in modes {
            if dynamic {
                for side in [-1, 1] {
                    maximum = maximum.max(usize::try_from(self.law.sweep_slot_bound(mode, side)?).ok()?);
                }
            }
            for (_, event) in self.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                maximum = maximum.max(event.delivery_slot_births()?);
            }
        }
        Some(maximum)
    }
}
