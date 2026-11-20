//! A finite-horizon first-moment envelope for physical births before the
//! first receipt. This is not a pathwise cap on a Hawkes intensity.
use super::*;
use qvi::cell_enclosure::Interval as I;
use std::collections::BTreeSet;

/// Upper coefficients of a + b max_j H_j. Queue topology and price can
/// change the baseline and destination probabilities on the SAME path.
fn rate(field: &Affine, axes: &mut BTreeSet<usize>) -> Result<(I, I)> {
    let z = I::point(0.0);
    if field.intercept < 0.0 || field.coefficients.iter().any(|&x| x < 0.0) {
        return Err("no nonnegative affine memory growth envelope".into());
    }
    let (mut a, mut b) = (I::point(field.intercept), z);
    for (axis, &coefficient) in field.coefficients.iter().enumerate() {
        if coefficient != 0.0 {
            axes.insert(axis);
            b = b.add(I::point(coefficient))?;
        }
    }
    for term in &field.nonlinear {
        let (c, d) = match term {
            Nonlinear::Queue { .. } => (I::point(1.0), z),
            Nonlinear::Logistic { weight, field }
                if *weight >= 0.0 && field.nonlinear.is_empty() =>
            {
                (I::point(*weight), z)
            }
            Nonlinear::Product { left, right } => {
                let (a, b) = rate(left, axes)?;
                let (c, d) = rate(right, axes)?;
                if b.upper > 0.0 && d.upper > 0.0 {
                    return Err("superlinear physical birth intensity".into());
                }
                (a.mul(c)?, a.mul(d)?.add(b.mul(c)?)?)
            }
            Nonlinear::HawkesMark {
                parameters,
                channel,
                weight,
                memory_axes,
                features,
                ..
            } if *weight >= 0.0 && features.iter().all(|f| f.nonlinear.is_empty()) => {
                axes.extend(memory_axes.iter().flatten().copied());
                let w = I::point(*weight);
                let sum = parameters.excitation[*channel]
                    .iter()
                    .flatten()
                    .try_fold(z, |v, &x| v.add(I::point(x)))?;
                (
                    w.mul(I::point(parameters.channels[*channel].cap))?,
                    w.mul(sum)?,
                )
            }
            _ => return Err("no linear-growth envelope for physical mark rate".into()),
        };
        a = a.add(c)?;
        b = b.add(d)?;
    }
    Ok((a, b))
}

pub(super) struct SlotGrowth {
    axes: BTreeSet<usize>,
    base: f64,
    coupling: f64,
    jump: f64,
    slots: u32,
}
impl SlotGrowth {
    /// Outer maxima include every mode and hidden regime, ignoring guards.
    /// Nonphysical hidden transitions do not change memory or add slots.
    pub(super) fn for_flow(kernel: &JointKernel<'_>, flow: &str) -> Result<Self> {
        let mut bound = Self {
            axes: BTreeSet::new(),
            base: 0.0,
            coupling: 0.0,
            jump: 0.0,
            slots: 0,
        };
        for (mode, m) in kernel.model.modes.iter().enumerate() {
            let f = m
                .flows
                .iter()
                .find(|f| f.id == flow)
                .ok_or("slot growth: missing reachable flow")?;
            if f.scheduled.is_some() {
                return Err("slot growth excludes scheduled jumps".into());
            }
            let mut rows = vec![(I::point(0.0), I::point(0.0)); kernel.model.hidden_states];
            for (_, e) in kernel.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                let slots = e
                    .fill_legs
                    .len()
                    .checked_add(usize::from(e.completion.is_some()))
                    .and_then(|n| n.checked_add(usize::from(e.public_label.is_some())))
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("physical birth multiplicity overflow")?;
                bound.slots = bound.slots.max(slots);
                let mark = f
                    .observations
                    .iter()
                    .find(|m| m.label == e.label)
                    .ok_or("unbound physical birth label")?;
                for ((a, b), row) in rows.iter_mut().zip(&mark.kernel) {
                    for field in row {
                        let (c, d) = rate(field, &mut bound.axes)?;
                        *a = a.add(c)?;
                        *b = b.add(d)?;
                    }
                }
            }
            for (a, b) in rows {
                bound.base = bound.base.max(a.upper);
                bound.coupling = bound.coupling.max(b.upper);
            }
        }
        for (mode, m) in kernel.model.modes.iter().enumerate() {
            let f = m
                .flows
                .iter()
                .find(|f| f.id == flow)
                .ok_or("slot growth: missing flow")?;
            for &h in &bound.axes {
                let zero = |v: &Affine| {
                    v.intercept == 0.0
                        && v.nonlinear.is_empty()
                        && v.coefficients.iter().all(|&x| x == 0.0)
                };
                if h < kernel.model.hidden_states - 1
                    || f.drift[h].intercept != 0.0
                    || !f.drift[h].own_axis_slope(h).is_some_and(|v| v <= 0.0)
                    || !zero(&f.variance[h])
                    || f.factors
                        .iter()
                        .any(|v| v.loadings[h] != 0.0 && !zero(&v.variance))
                {
                    return Err("slot growth requires nonexpanding noiseless memory".into());
                }
                for (_, e) in kernel.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                    let mark = f
                        .observations
                        .iter()
                        .find(|m| m.label == e.label)
                        .ok_or("unbound memory reset")?;
                    let r = &mark.reset;
                    if !(0.0..=1.0).contains(&r.scale[h])
                        || r.shift[h] < 0.0
                        || r.couplings
                            .get(h)
                            .is_some_and(|r| r.iter().any(|&x| x != 0.0))
                    {
                        return Err("slot growth lacks a bounded memory jump increment".into());
                    }
                    let allowance = if e.sweep.is_some() {
                        kernel.law.maximum_sweep_jump_error
                    } else {
                        0.0
                    };
                    bound.jump = bound
                        .jump
                        .max(I::point(r.shift[h]).add(I::point(allowance))?.upper);
                }
            }
        }
        Ok(bound)
    }
    /// M(t) <= M0 + J*N(t). For the stopped physical count N, compensation
    /// and Gronwall give E[N(t)] <= (a+b*M0)*t*exp(b*J*t). Stopping at n
    /// events first and then increasing n needs no global pathwise rate cap.
    pub(super) fn births(&self, source: &JointBranch, t: I) -> Result<I> {
        let mut m = 0.0_f64;
        for &h in &self.axes {
            let x = source.state.coordinates[h];
            if x < 0.0
                || source
                    .covariance
                    .as_ref()
                    .is_some_and(|p| p.variance(h) != 0.0)
            {
                return Err("slot growth lacks a nonnegative anchored Hawkes memory".into());
            }
            m = m.max(x);
        }
        let b = I::point(self.coupling);
        let z = b.mul(I::point(self.jump))?.mul(t)?.upper;
        let upper = I::point(self.base)
            .add(b.mul(I::point(m))?)?
            .mul(t)?
            .mul(enclosure::exp_endpoint(z)?)?
            .mul(I::point(f64::from(self.slots)))?
            .upper;
        Ok(I { lower: 0.0, upper })
    }
}

impl JointKernel<'_> {
    /// Sufficient global existence check for predictable switching among the
    /// supplied modes and all their flows. Initial Gaussian coordinates may
    /// be unbounded. Only the Hawkes memory must have anchored finite support.
    ///
    /// All event rates are dominated by a+b*M. Noiseless contracting memory
    /// satisfies M(t) <= M(0)+J*N(t), uniformly across switching. Localization
    /// and Gronwall then give finite expected counts on every finite horizon.
    /// Between those finitely many affine resets, affine drift and constant
    /// diffusion have a global solution. No finite release box is used here.
    pub(crate) fn nonexplosive_flow_closure(
        &self,
        state: &JointPosterior,
        modes: &BTreeSet<usize>,
    ) -> Result<bool> {
        let mut axes = BTreeSet::new();
        let constant =
            |f: &Affine| f.nonlinear.is_empty() && f.coefficients.iter().all(|&c| c == 0.0);
        let zero = |f: &Affine| constant(f) && f.intercept == 0.0;
        for &mode in modes {
            let spec = self.model.modes.get(mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
            for flow in &spec.flows {
                // Scheduled clocks under arbitrary switching require a separate
                // lower bound on successive clock times.
                if flow.scheduled.is_some()
                    || flow.drift.iter().any(|f| !f.nonlinear.is_empty())
                    || flow
                        .variance
                        .iter()
                        .any(|f| !constant(f) || f.intercept < 0.0)
                    || flow
                        .factors
                        .iter()
                        .any(|f| !constant(&f.variance) || f.variance.intercept < 0.0)
                {
                    return Ok(false);
                }
                for (hidden, row) in flow.hidden_rates.iter().enumerate() {
                    for (next, field) in row.iter().enumerate() {
                        if hidden != next && rate(field, &mut axes).is_err() {
                            return Ok(false);
                        }
                    }
                }
                for mark in &flow.observations {
                    for field in mark.kernel.iter().flatten() {
                        if rate(field, &mut axes).is_err() {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        for &h in &axes {
            if state.branches.iter().any(|branch| {
                branch.state.coordinates[h] < 0.0
                    || branch
                        .covariance
                        .as_ref()
                        .is_some_and(|p| p.variance(h) != 0.0)
            }) {
                return Ok(false);
            }
            for &mode in modes {
                for flow in &self.model.modes[mode].flows {
                    let drift = &flow.drift[h];
                    if h < self.model.hidden_states - 1
                        || drift.intercept != 0.0
                        || !drift.own_axis_slope(h).is_some_and(|slope| slope <= 0.0)
                        || !zero(&flow.variance[h])
                        || flow
                            .factors
                            .iter()
                            .any(|f| f.loadings[h] != 0.0 && !zero(&f.variance))
                    {
                        return Ok(false);
                    }
                    for mark in &flow.observations {
                        let reset = &mark.reset;
                        if !(0.0..=1.0).contains(&reset.scale[h])
                            || reset.shift[h] < 0.0
                            || reset
                                .couplings
                                .get(h)
                                .is_some_and(|row| row.iter().any(|&c| c != 0.0))
                        {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        Ok(true)
    }
}
