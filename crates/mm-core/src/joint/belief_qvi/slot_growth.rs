//! Finite-horizon event count and nonexplosion bounds.
//! Physical birth counts use a first-moment envelope before the first receipt.
//! Flow closures use domination by the anchored Hawkes memory.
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
    /// Outer maxima include every mode in the held-flow closure and every
    /// hidden regime, ignoring guards. Nonphysical hidden transitions do
    /// not change memory or add slots.
    pub(super) fn for_flow(
        kernel: &JointKernel<'_>,
        flow: &str,
        modes: &BTreeSet<usize>,
    ) -> Result<Self> {
        let mut bound = Self {
            axes: BTreeSet::new(),
            base: 0.0,
            coupling: 0.0,
            jump: 0.0,
            slots: 0,
        };
        for &mode in modes {
            let f = kernel.model.joint_mode_flow(mode, flow)?;
            let mut rows = vec![(I::point(0.0), I::point(0.0)); kernel.model.hidden_states];
            let fifo = kernel.law.fifo.as_ref().filter(|params| params.flow == flow);
            if let Some(params) = fifo {
                for (channel, side) in [(0, -1), (1, 1)] {
                    bound.slots = bound.slots.max(kernel.law.sweep_slot_bound(mode, side).ok_or("physical birth multiplicity overflow")?);
                    let (base, coupling) = rate(&params.rates[channel], &mut bound.axes)?;
                    let [Nonlinear::HawkesMark { parameters, .. }] =
                        params.rates[channel].nonlinear.as_slice() else {
                        return Err("public FIFO intensity has no Hawkes source".into());
                    };
                    for cell in params.cells[channel].iter().flatten() {
                        for &beta in &parameters.beta {
                            let increment = parameters.channels[channel].excitation_interval(cell.lower, cell.upper, beta)?;
                            bound.jump = bound.jump.max(increment.upper);
                        }
                    }
                    for (a, b) in &mut rows {

                        *a = a.add(base)?;
                        *b = b.add(coupling)?;
                    }
                }
            }
            for (_, e) in kernel.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                let slots = e
                    .delivery_slot_births()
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
        for &mode in modes {
            let f = kernel.model.joint_mode_flow(mode, flow)?;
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
                    bound.jump = bound.jump.max(r.shift[h]);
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
    /// Close a complete prior under resets of the held flow. Including all
    /// marks, even the ones that stop a leg or have disabled guards, gives a
    /// superset of its physically reachable modes. A prepared intervention
    /// starts a new leg with its own prior. Activation, hidden regime changes
    /// and pending delivery phase changes keep their physical mode.
    pub(super) fn held_flow_modes(
        &self,
        prior: &JointPosterior,
        flow: &str,
    ) -> Result<BTreeSet<usize>> {
        self.held_flow_modes_from(
            std::iter::once(prior.known_mode).chain(
                prior
                    .branches
                    .iter()
                    .filter(|branch| branch.mass > 0.0)
                    .map(|branch| branch.state.mode),
            ),
            flow,
        )
    }

    pub(super) fn held_flow_modes_from(
        &self,
        roots: impl IntoIterator<Item = usize>,
        flow: &str,
    ) -> Result<BTreeSet<usize>> {
        let mut modes = BTreeSet::new();
        let mut pending = Vec::new();
        let mut enqueue = |mode, pending: &mut Vec<usize>| -> Result<()> {
            if modes.insert(mode) {
                pending.push(mode);
            }
            Ok(())
        };
        for root in roots {
            enqueue(root, &mut pending)?;
        }
        while let Some(mode) = pending.pop() {
            let spec = self.model.joint_mode_flow(mode, flow)?;
            for mark in &spec.observations {
                enqueue(mark.reset.mode, &mut pending)?;
            }
        }
        Ok(modes)
    }

    pub(super) fn nonexplosive_held_flow(
        &self,
        state: Option<&JointPosterior>,
        modes: &BTreeSet<usize>,
        flow: &str,
    ) -> Result<bool> {
        let Some(axes) = self.nonexplosive_axes(modes, Some(flow))? else {
            return Ok(false);
        };
        Ok(Self::nonexplosive_at(state, modes, &axes))
    }

    pub(crate) fn nonexplosive_at(state: Option<&JointPosterior>, modes: &BTreeSet<usize>, axes: &BTreeSet<usize>) -> bool {
        let Some(state) = state else { return axes.is_empty() };
        modes.contains(&state.known_mode) && state.branches.iter().all(|branch| {
            modes.contains(&branch.state.mode) && axes.iter().all(|&h| {
                branch.state.coordinates.get(h).is_some_and(|x| *x >= 0.0)
                    && branch.covariance.as_ref().is_none_or(|p| p.variance(h) == 0.0)
            })
        })
    }

    pub(crate) fn compile_nonexplosive_axes(&self, modes: &BTreeSet<usize>) -> Result<Option<BTreeSet<usize>>> {
        self.nonexplosive_axes(modes, None)
    }

    fn nonexplosive_axes(
        &self,
        modes: &BTreeSet<usize>,
        held_flow: Option<&str>,
    ) -> Result<Option<BTreeSet<usize>>> {
        let mut axes = BTreeSet::new();
        let constant =
            |f: &Affine| f.nonlinear.is_empty() && f.coefficients.iter().all(|&c| c == 0.0);
        let zero = |f: &Affine| constant(f) && f.intercept == 0.0;
        for &mode in modes {
            let spec = self.model.modes.get(mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
            for flow in spec.flows.iter().filter(|flow| held_flow.is_none_or(|id| flow.id == id)) {
                if flow.drift.iter().any(|f| !f.nonlinear.is_empty())
                    || flow
                        .variance
                        .iter()
                        .any(|f| !constant(f) || f.intercept < 0.0)
                    || flow
                        .factors
                        .iter()
                        .any(|f| !constant(&f.variance) || f.variance.intercept < 0.0)
                {
                    return Ok(None);
                }
                if let Some(params) = self.law.fifo.as_ref().filter(|p| p.flow == flow.id) {
                    for field in &params.rates {
                        if rate(field, &mut axes).is_err() { return Ok(None); }
                    }
                }
                for (hidden, row) in flow.hidden_rates.iter().enumerate() {
                    for (next, field) in row.iter().enumerate() {
                        if hidden != next && rate(field, &mut axes).is_err() {
                            return Ok(None);
                        }
                    }
                }
                for mark in &flow.observations {
                    if !modes.contains(&mark.reset.mode) {
                        return Ok(None);
                    }
                    for field in mark.kernel.iter().flatten() {
                        if rate(field, &mut axes).is_err() {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        for &h in &axes {
            for &mode in modes {
                let spec = self.model.modes.get(mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
                for flow in spec.flows.iter().filter(|flow| held_flow.is_none_or(|id| flow.id == id)) {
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
                        return Ok(None);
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
                            return Ok(None);
                        }
                    }
                }
            }
        }
        Ok(Some(axes))
    }
}
