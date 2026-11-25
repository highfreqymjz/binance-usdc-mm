//! Finite-horizon growth and wealth bounds from the same physical law.
//! Physical birth counts use a first-moment envelope before the first receipt.
//! Flow closures use memory domination and a quadratic wealth potential.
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
            if f.scheduled.is_some() {
                return Err("slot growth excludes scheduled jumps".into());
            }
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
                    for (theta, (a, b)) in rows.iter_mut().enumerate() {
                        let scale = I::point(kernel.law.intensity_scales.get(theta).copied().unwrap_or(1.0));
                        *a = a.add(base.mul(scale)?)?;
                        *b = b.add(coupling.mul(scale)?)?;
                    }
                }
            }
            for (_, e) in kernel.law.events_of(mode).filter(|(_, e)| e.flow == flow) {
                if fifo.is_some() && e.sweep.is_some() { continue; }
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
                    if e.sweep.is_some() && kernel.law.fifo.as_ref().is_some_and(|p| p.flow == flow) {
                        continue;
                    }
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
            for mark in spec
                .observations
                .iter()
                .chain(spec.scheduled.iter().flat_map(|batch| &batch.observations))
            {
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
        self.nonexplosive_from(Some(state), modes)
    }

    /// Without a physical anchor, nonnegative initial memory cannot be
    /// inferred from the retained numerical posterior.
    pub(crate) fn nonexplosive_from(
        &self,
        state: Option<&JointPosterior>,
        modes: &BTreeSet<usize>,
    ) -> Result<bool> {
        let Some(axes) = self.compile_nonexplosive_axes(modes)? else { return Ok(false) };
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

    /// In a sweep each surviving price is copied once. All source price axes
    /// are cleared before assigning the survivors. This partial permutation
    /// contracts the Euclidean norm, even when a fill moves a later order up.
    fn fifo_moment_coefficients(
        &self, mode: usize, params: &super::super::market::FifoParameters,
        known_price: I, channel: usize, side: i8,
    ) -> Result<Option<(I, I)>> {
        use super::super::parametric::{OrderPending, SideState};
        let [Nonlinear::HawkesMark { parameters, memory_axes, .. }] =
            params.rates[channel].nonlinear.as_slice() else { return Ok(None) };
        let mut price_axes = BTreeSet::new();
        for field in self.law.order_price_fields[mode].iter()
            .chain(self.law.command_price_fields[mode].iter().flatten())
        {
            if field.intercept != 0.0 || !field.nonlinear.is_empty() {
                return Ok(None);
            }
            let mut axes = field.coefficients.iter().enumerate().filter(|(_, c)| **c != 0.0);
            if let Some((axis, &value)) = axes.next()
                && (value != 1.0 || axes.next().is_some() || !price_axes.insert(axis)
                    || axis < self.model.hidden_states - 1 || axis == params.loss_axis
                    || memory_axes.iter().flatten().any(|&h| h == axis))
            {
                return Ok(None);
            }
        }
        let catalog = &self.law.catalog[mode];
        let mut lots = I::point(0.0);
        for &(order_side, order) in &catalog.sides {
            let SideState::Order { total_lots, filled_lots, pending, .. } = order else { continue };
            if order_side != side || matches!(pending, OrderPending::Reduce(_)) { continue; }
            let total = match pending {
                OrderPending::Amend { new_total_lots, .. } => total_lots.max(new_total_lots),
                _ => total_lots,
            };
            let remaining = total.checked_sub(filled_lots).ok_or("FIFO remaining lots overflow")?;
            if remaining < 0 { return Err("negative FIFO remaining lots".into()); }
            lots = lots.add(crate::risk::integer_interval(i128::from(remaining)))?;
        }
        let mut shift = I::point(0.0);
        for &beta in &parameters.beta {
            let mut max = 0.0_f64;
            for cell in params.cells[channel].iter().flatten() {
                max = max.max(parameters.channels[channel].excitation_interval(cell.lower, cell.upper, beta)?.upper);
            }
            shift = shift.add(I::point(max))?;
        }
        if lots.upper > 0.0 {
            let inventory = crate::risk::integer_interval(i128::from(catalog.inventory_lots).abs());
            shift = shift.add(inventory.add(lots)?.mul(I::point(params.reserve_per_lot))?)?;
        }
        let growth = shift.mul(I::point(2.0))?.add(shift.mul(shift)?)?;
        // |reward| <= lots*tickLot*(|Mark|+(1+|fee|)*|price|).
        // Planned prices are coordinate projections; known prices are frozen.
        let price = I::point(known_price.upper.max(1.0));
        let reward = lots.mul(I::point(params.wealth.tick_lot_value))?
            .mul(I::point(1.0).add(I::point(1.0).add(I::point(params.maker_fee_rate.abs()))?.mul(price)?)?)?;
        Ok(Some((growth, reward)))
    }

    /// Uniform incremental wealth enclosure for a flow-only closure whose
    /// physical resets are coordinatewise contractions plus bounded shifts.
    /// Uses V=1+|x|² on physical coordinates, excluding the diagnostic theta
    /// simplex. Each flow satisfies LV <= a+c V and |r| <= d V. Predictable
    /// switching gives |E wealth| <= d (E[V(0)]+a t) t exp(c t).
    pub(crate) fn quadratic_flow_wealth_bound(
        &self,
        state: &JointPosterior,
        modes: &BTreeSet<usize>,
        seconds: I,
    ) -> Result<Option<I>> {
        seconds.validate()?;
        if seconds.lower < 0.0 {
            return Err("negative quadratic wealth horizon".into());
        }
        if !self.nonexplosive_flow_closure(state, modes)? {
            return Ok(None);
        }
        let prefix = self.model.hidden_states - 1;
        let dimensions = state.known_coordinates.len();
        let axes: Vec<_> = (0..dimensions).collect();
        let points = vec![I::point(0.0); dimensions];
        let z = I::point(0.0);
        let one = I::point(1.0);
        // Both |f(x)| <= w(1+|x|) and |f(x)| <= w V hold.
        // Diagnostic simplex coordinates lie in [0,1].
        let wealth_size = |field: &Affine| -> Result<Option<I>> {
            let mut bounded = field.clone();
            bounded.coefficients.fill(0.0);
            let enclosure::FieldEnclosure::Known(value) =
                bounded.enclose_with_unbounded_axes(&points, &axes)?
            else {
                return Ok(None);
            };
            let mut size = I::point(value.lower.abs().max(value.upper.abs()));
            for &coefficient in &field.coefficients {
                size = size.add(I::point(coefficient.abs()))?;
            }
            Ok(Some(size))
        };
        let rate_size = |field: &Affine| -> Result<I> {
            let (a, b) = rate(field, &mut BTreeSet::new())?;
            a.add(b)
        };
        let mut known_price = 0.0_f64;
        if let Some(params) = &self.law.fifo {
            for branch in &state.branches {
                for order in branch.order_keys.iter().flatten().chain(branch.commands.iter()
                    .flat_map(|command| command.target.iter().chain(command.result.iter())))
                {
                    if let Some(ticks) = params.order_ticks(order.price_atoms)? {
                        known_price = known_price.max(ticks);
                    }
                }
            }
        }
        let mut growth = 0.0_f64;
        let mut diffusion_source = 0.0_f64;
        let mut reward = 0.0_f64;
        for &mode in modes {
            for flow in &self.model.modes[mode].flows {
                let mut continuous = z;
                for (axis, field) in flow.drift.iter().enumerate().skip(prefix) {
                    let mut intercept = I::point(field.intercept.abs());
                    for &coefficient in &field.coefficients[..prefix] {
                        intercept = intercept.add(I::point(coefficient.abs()))?;
                    }
                    continuous = continuous.add(intercept)?;
                    for (next, &coefficient) in field.coefficients.iter().enumerate().skip(prefix) {
                        let magnitude = if next == axis {
                            coefficient.max(0.0)
                        } else {
                            coefficient.abs()
                        };
                        continuous = continuous.add(I::point(magnitude).mul(I::point(2.0))?)?;
                    }
                }
                let mut diffusion = z;
                for field in &flow.variance[prefix..] {
                    diffusion = diffusion.add(I::point(field.intercept))?;
                }
                for factor in &flow.factors {
                    for &loading in &factor.loadings[prefix..] {
                        diffusion = diffusion.add(
                            I::point(loading)
                                .mul(I::point(loading))?
                                .mul(I::point(factor.variance.intercept))?,
                        )?;
                    }
                }
                diffusion_source = diffusion_source.max(diffusion.upper);
                let fifo = self.law.fifo.as_ref().filter(|p| p.flow == flow.id);
                let mut dynamic = Vec::new();
                if let Some(params) = fifo {
                    for (channel, side) in [(0, -1), (1, 1)] {
                        let Some((jump, cost)) = self.fifo_moment_coefficients(
                            mode, params, I::point(known_price), channel, side,
                        )? else { return Ok(None) };
                        dynamic.push((rate_size(&params.rates[channel])?, jump, cost));
                    }
                }
                let mut shifts = Vec::with_capacity(flow.observations.len());
                for mark in &flow.observations {
                    let reset = &mark.reset;
                    let mut shift = z;
                    let sweep = self.law.events_of(mode).any(|(_, event)| {
                        event.flow == flow.id && event.label == mark.label && event.sweep.is_some()
                    });
                    if sweep && fifo.is_some() { continue; }
                    for axis in prefix..dimensions {
                        if reset.scale[axis].abs() > 1.0
                            || reset
                                .couplings
                                .get(axis)
                                .is_some_and(|row| row.iter().any(|&c| c != 0.0))
                        {
                            return Ok(None);
                        }
                        shift = shift.add(I::point(reset.shift[axis].abs()))?;
                        if sweep {
                            shift = shift.add(I::point(self.law.maximum_sweep_jump_error))?;
                        }
                    }
                    // l1 shift dominates its Euclidean norm. Then
                    // delta V <= (2J+J²)(1+|x|), including negative deltas.
                    shifts.push((mark, shift.mul(I::point(2.0))?.add(shift.mul(shift)?)?));
                }
                for hidden in 0..self.model.hidden_states {
                    let Some(mut row_reward) = wealth_size(&flow.wealth_rate[hidden])? else {
                        return Ok(None);
                    };
                    for (next, field) in flow.hidden_rates[hidden].iter().enumerate() {
                        if hidden == next {
                            continue;
                        }
                        let intensity = rate_size(field)?;
                        if intensity == z {
                            continue;
                        }
                        let Some(size) = wealth_size(&flow.hidden_wealth[hidden][next])? else {
                            return Ok(None);
                        };
                        row_reward = row_reward.add(intensity.mul(size)?.mul(I::point(2.0))?)?;
                    }
                    let mut row_growth = continuous;
                    let scale = I::point(self.law.intensity_scales.get(hidden).copied().unwrap_or(1.0));
                    for &(rate, shift, cost) in &dynamic {
                        let weighted = rate.mul(scale)?.mul(I::point(2.0))?;
                        row_growth = row_growth.add(weighted.mul(shift)?)?;
                        row_reward = row_reward.add(weighted.mul(cost)?)?;
                    }
                    for &(mark, shift) in &shifts {
                        for (field, wealth) in mark.kernel[hidden].iter().zip(&mark.wealth[hidden])
                        {
                            let intensity = rate_size(field)?;
                            if intensity == z {
                                continue;
                            }
                            row_growth =
                                row_growth.add(intensity.mul(shift)?.mul(I::point(2.0))?)?;
                            let Some(size) = wealth_size(wealth)? else {
                                return Ok(None);
                            };
                            row_reward =
                                row_reward.add(intensity.mul(size)?.mul(I::point(2.0))?)?;
                        }
                    }
                    growth = growth.max(row_growth.upper);
                    reward = reward.max(row_reward.upper);
                }
            }
        }
        let mut initial = 1.0_f64;
        for branch in &state.branches {
            let mut moment = one;
            for axis in prefix..dimensions {
                let mean = I::point(branch.state.coordinates[axis]);
                moment = moment.add(mean.mul(mean)?)?;
                if let Some(covariance) = &branch.covariance {
                    moment = moment.add(I::point(covariance.variance(axis)))?;
                }
            }
            initial = initial.max(moment.upper);
        }
        let exponent = I::point(growth).mul(seconds)?.upper;
        if exponent > 700.0 {
            return Ok(None);
        }
        let moment = I::point(initial).add(I::point(diffusion_source).mul(seconds)?)?;
        let upper = I::point(reward)
            .mul(moment)?
            .mul(seconds)?
            .mul(enclosure::exp_endpoint(exponent)?)?
            .upper;
        Ok(Some(I {
            lower: -upper,
            upper,
        }))
    }
}
