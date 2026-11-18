//! Certified window-end continuation upper bound (#107 item 2; derivation in
//! docs/MATHEMATICAL_ACCEPTANCE.md §14, lemmas U1–U4).
//!
//! For any admissible continuation from a window end W to the disposal end
//! D, the expected incremental wealth is bounded by Ū(S, D − W). The bound
//! exists only when the release's joint model has the structure the proof
//! needs; `derive` verifies every precondition on the actual model and
//! returns the reason otherwise. Nothing is assumed or filled in.
//!
//! Preconditions (checked on every mode's flows and interventions):
//! 1. Z = (mark, best bid, best ask) is driven only by Z: mark drift is a
//!    constant μ; each book edge (m − b, a − m) is an OU process; Z
//!    diffusions have constant variances on factors loading only Z.
//! 2. No observation or intervention resets a book axis; the mark axis is
//!    reset only multiplicatively (|s − 1| ≤ δ) on events that move wealth.
//! 3. Every event rate is either a QR-Hawkes mark of one parameter set whose
//!    covariates and memory never depend on Z, or (for wealth-moving
//!    events) a strict reduction of |inventory|; nothing else moves wealth.
//! 4. Every order or command price is a best price (or an existing slot
//!    price) plus a bounded template offset.
use super::*;
use crate::joint::belief_qvi::{Affine, Nonlinear};
use crate::joint::qvi::cell_enclosure::Interval;

/// The certified constants of the proof, extracted from the model.
#[derive(Debug, Clone)]
pub(super) struct ContinuationBound {
    mark_axis: usize,
    bid_axis: usize,
    ask_axis: usize,
    /// Memory coordinate of channel c, basis k.
    memory_axes: Vec<Vec<usize>>,
    parameters: super::super::hawkes::Parameters,
    /// Constant mark drift (ticks/s) and diffusion (ticks/√s).
    mark_drift: f64,
    mark_sigma: f64,
    /// Per book edge: |θ| and diffusion σ of the OU edge (ticks).
    edges: [(f64, f64); 2],
    /// Largest |price offset| of any template (ticks).
    offset: f64,
    /// Largest |c_p|, |c_p + c_m| and positive intercept over every
    /// wealth-moving event (money per tick, money).
    price_coefficient: f64,
    mark_coefficient: f64,
    constant: f64,
    /// Largest |intercept| (fees and other costs), for the loss side.
    constant_abs: f64,
    /// Largest lots one event can fill (|c_p| / tick-lot value, rounded up).
    lots_per_event: f64,
    /// Largest |inventory| (lots) of any mode, and its tick-lot value.
    inventory: f64,
    tick_lot_value: f64,
    /// Largest relative mark displacement δ at an own fill.
    displacement: f64,
}

fn constant_field(field: &Affine) -> Option<f64> {
    (field.nonlinear.is_empty() && field.coefficients.iter().all(|v| *v == 0.0))
        .then_some(field.intercept)
}
fn depends_on(field: &Affine, axes: &[usize]) -> bool {
    axes.iter()
        .any(|a| field.coefficients.get(*a).is_some_and(|v| *v != 0.0))
        || field.nonlinear.iter().any(|t| nonlinear_depends(t, axes))
}
fn nonlinear_depends(term: &Nonlinear, axes: &[usize]) -> bool {
    match term {
        Nonlinear::Product { left, right } => depends_on(left, axes) || depends_on(right, axes),
        Nonlinear::Quotient {
            numerator,
            denominator,
        } => depends_on(numerator, axes) || depends_on(denominator, axes),
        Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
            depends_on(field, axes)
        }
        Nonlinear::Hazard { features, .. } => features.iter().any(|f| depends_on(f, axes)),
        Nonlinear::HawkesMark {
            features,
            memory_axes,
            ..
        } => {
            features.iter().any(|f| depends_on(f, axes))
                || memory_axes.iter().flatten().any(|m| axes.contains(m))
        }
        Nonlinear::Queue { .. } => true,
    }
}
/// The single Hawkes term of an event rate, or None when the rate has none.
fn hawkes_term(
    field: &Affine,
) -> Result<Option<(&super::super::hawkes::Parameters, &[Vec<usize>])>> {
    match (
        field.intercept,
        field.coefficients.iter().all(|v| *v == 0.0),
        field.nonlinear.as_slice(),
    ) {
        (
            0.0,
            true,
            [Nonlinear::HawkesMark {
                parameters,
                memory_axes,
                ..
            }],
        ) => Ok(Some((parameters, memory_axes))),
        _ if field
            .nonlinear
            .iter()
            .any(|t| matches!(t, Nonlinear::HawkesMark { .. })) =>
        {
            Err("event rate mixes a Hawkes mark with other terms".into())
        }
        _ => Ok(None),
    }
}
fn zero(field: &Affine) -> bool {
    constant_field(field) == Some(0.0)
}

impl ContinuationBound {
    /// Verify the preconditions on the actual release and extract the
    /// constants. Err(reason) means the bound is not available (Unknown).
    pub(super) fn derive(artifact: &Artifact, runtime: &JointRuntime) -> Result<Self> {
        let model = &artifact.model;
        let prefix = model.hidden_states - 1;
        let axis_of = |wanted: fn(&Feature) -> bool, name: &str| {
            artifact
                .binding
                .features
                .iter()
                .position(wanted)
                .map(|i| i + prefix)
                .ok_or_else(|| format!("continuation bound needs the {name} feature"))
        };
        let mark_axis = axis_of(|f| matches!(f, Feature::MarkPrice), "MarkPrice")?;
        let bid_axis = axis_of(|f| matches!(f, Feature::BestBid), "BestBid")?;
        let ask_axis = axis_of(|f| matches!(f, Feature::BestAsk), "BestAsk")?;
        let z = [mark_axis, bid_axis, ask_axis];
        let mark = runtime
            .mark_wealth
            .as_ref()
            .ok_or("continuation bound needs the joint mark wealth map")?;
        if mark.mark_axis != mark_axis {
            return Err("mark wealth axis differs from the MarkPrice feature".into());
        }
        let mut parameters: Option<super::super::hawkes::Parameters> = None;
        let mut memory_axes: Option<Vec<Vec<usize>>> = None;
        let mut mark_drift: Option<f64> = None;
        let mut mark_variance: Option<f64> = None;
        let mut price_factors: Option<Vec<(f64, f64, f64, f64)>> = None;
        let mut edge_drifts: [Option<(f64, f64)>; 2] = [None, None];
        let mut edges: [Option<(f64, f64)>; 2] = [None, None];
        let (mut price_coefficient, mut mark_coefficient, mut constant) = (0.0f64, 0.0f64, 0.0f64);
        let mut constant_abs = 0.0f64;
        let mut displacement = 0.0f64;
        let same = |a: Option<f64>, b: f64, what: &str| -> Result<f64> {
            match a {
                Some(a) if a != b => {
                    Err(format!("continuation bound: {what} differs between modes"))
                }
                _ => Ok(b),
            }
        };
        let inventory = runtime
            .law
            .catalog
            .iter()
            .map(|m| (m.inventory_lots.unsigned_abs() as f64).next_up())
            .fold(0.0, f64::max);
        for (mi, mode) in model.modes.iter().enumerate() {
            let q_source = runtime
                .law
                .catalog
                .get(mi)
                .ok_or("catalog mode missing")?
                .inventory_lots;
            for intervention in &mode.interventions {
                if !zero(&intervention.wealth) {
                    return Err("continuation bound: an intervention moves wealth".into());
                }
                for axis in z {
                    if intervention.reset.scale[axis] != 1.0
                        || intervention.reset.shift[axis] != 0.0
                        || intervention
                            .reset
                            .couplings
                            .get(axis)
                            .is_some_and(|r| r.iter().any(|v| *v != 0.0))
                    {
                        return Err(
                            "continuation bound: an intervention resets a price axis".into()
                        );
                    }
                }
            }
            for flow in &mode.flows {
                if flow.scheduled.is_some() {
                    return Err("continuation bound: scheduled flows are outside the proof".into());
                }
                if !flow.wealth_rate.iter().all(zero)
                    || !flow.hidden_wealth.iter().flatten().all(zero)
                {
                    return Err("continuation bound: continuous or hidden wealth rate".into());
                }
                if flow
                    .hidden_rates
                    .iter()
                    .flatten()
                    .any(|r| depends_on(r, &z))
                {
                    return Err("continuation bound: hidden rates depend on prices".into());
                }
                // 1. Z dynamics.
                let mu = constant_field(&flow.drift[mark_axis])
                    .ok_or("continuation bound: mark drift is not constant")?;
                mark_drift = Some(same(mark_drift, mu, "mark drift")?);
                for (axis, field) in flow.drift.iter().enumerate() {
                    if !z.contains(&axis) && depends_on(field, &z) {
                        return Err(
                            "continuation bound: a non-price drift depends on prices".into()
                        );
                    }
                }
                for (axis, field) in flow.variance.iter().enumerate() {
                    if z.contains(&axis) {
                        if constant_field(field) != Some(0.0) {
                            return Err("continuation bound: axis-wise price variance".into());
                        }
                    } else if depends_on(field, &z) {
                        return Err("continuation bound: a variance depends on prices".into());
                    }
                }
                let mut variances = [Interval::point(0.0); 3]; // mark, m − b, a − m
                let mut current_price_factors = Vec::new();
                for factor in &flow.factors {
                    let loads_z = z.iter().any(|a| factor.loadings[*a] != 0.0);
                    if !loads_z {
                        if depends_on(&factor.variance, &z) {
                            return Err(
                                "continuation bound: a factor variance depends on prices".into()
                            );
                        }
                        continue;
                    }
                    if factor
                        .loadings
                        .iter()
                        .enumerate()
                        .any(|(a, v)| !z.contains(&a) && *v != 0.0)
                    {
                        return Err("continuation bound: a price factor loads other axes".into());
                    }
                    let var = constant_field(&factor.variance)
                        .filter(|v| *v >= 0.0)
                        .ok_or("continuation bound: price factor variance not constant")?;
                    let (lm, lb, la) = (
                        factor.loadings[mark_axis],
                        factor.loadings[bid_axis],
                        factor.loadings[ask_axis],
                    );
                    current_price_factors.push((var, lm, lb, la));
                    let mark = Interval::point(lm);
                    let bid_edge = mark.sub(Interval::point(lb))?;
                    let ask_edge = Interval::point(la).sub(mark)?;
                    for (total, loading) in variances.iter_mut().zip([mark, bid_edge, ask_edge]) {
                        *total = total.add(Interval::point(var).mul(loading.mul(loading)?)?)?;
                    }
                }
                if price_factors
                    .as_ref()
                    .is_some_and(|factors| *factors != current_price_factors)
                {
                    return Err("continuation bound: price factors differ between modes".into());
                }
                price_factors = Some(current_price_factors);
                mark_variance = Some(same(mark_variance, variances[0].upper, "mark variance")?);
                for (index, (axis, sign)) in
                    [(bid_axis, -1.0), (ask_axis, 1.0)].into_iter().enumerate()
                {
                    let field = &flow.drift[axis];
                    let kappa = field.coefficients[mark_axis];
                    if !field.nonlinear.is_empty()
                        || !(kappa > 0.0)
                        || field.coefficients[axis] != -kappa
                        || field
                            .coefficients
                            .iter()
                            .enumerate()
                            .any(|(a, v)| a != axis && a != mark_axis && *v != 0.0)
                    {
                        return Err(
                            "continuation bound: a book edge is not OU toward the mark".into()
                        );
                    }
                    let drift_identity = (field.intercept, kappa);
                    if edge_drifts[index].is_some_and(|drift| drift != drift_identity) {
                        return Err(
                            "continuation bound: book edge drift differs between modes".into()
                        );
                    }
                    edge_drifts[index] = Some(drift_identity);
                    // edge = sign·(price − mark): d edge = sign(c − μ) − κ edge.
                    let theta = Interval::point(sign)
                        .mul(Interval::point(field.intercept).sub(Interval::point(mu))?)?
                        .div_positive(Interval::point(kappa))?;
                    let theta_abs = theta.lower.abs().max(theta.upper.abs());
                    let entry = (theta_abs, variances[1 + index].upper.sqrt().next_up());
                    if edges[index].is_some_and(|e| e != entry) {
                        return Err(
                            "continuation bound: book edge law differs between modes".into()
                        );
                    }
                    edges[index] = Some(entry);
                }
                // 2–3. Events.
                for observation in &flow.observations {
                    let reset = &observation.reset;
                    for axis in [bid_axis, ask_axis] {
                        if reset.scale[axis] != 1.0
                            || reset.shift[axis] != 0.0
                            || reset
                                .couplings
                                .get(axis)
                                .is_some_and(|r| r.iter().any(|v| *v != 0.0))
                        {
                            return Err("continuation bound: an event resets a book axis".into());
                        }
                    }
                    let mark_reset = reset.scale[mark_axis] != 1.0
                        || reset.shift[mark_axis] != 0.0
                        || reset
                            .couplings
                            .get(mark_axis)
                            .is_some_and(|r| r.iter().any(|v| *v != 0.0));
                    for (axis, coupling) in reset.couplings.iter().enumerate() {
                        if !z.contains(&axis)
                            && z.iter()
                                .any(|a| coupling.get(*a).is_some_and(|v| *v != 0.0))
                        {
                            return Err(
                                "continuation bound: a reset couples prices into other axes".into(),
                            );
                        }
                    }
                    let moves = observation.wealth.iter().flatten().any(|w| !zero(w));
                    if mark_reset {
                        if !moves
                            || reset.shift[mark_axis] != 0.0
                            || reset
                                .couplings
                                .get(mark_axis)
                                .is_some_and(|r| r.iter().any(|v| *v != 0.0))
                        {
                            return Err(
                                "continuation bound: a mark reset is not a fill displacement"
                                    .into(),
                            );
                        }
                        displacement =
                            displacement.max((reset.scale[mark_axis] - 1.0).abs().next_up());
                    }
                    let mut hawkes = false;
                    for rate in observation.kernel.iter().flatten() {
                        match hawkes_term(rate)? {
                            Some((p, axes)) => {
                                hawkes = true;
                                if depends_on(rate, &z) {
                                    return Err(
                                        "continuation bound: a Hawkes rate depends on prices"
                                            .into(),
                                    );
                                }
                                match &parameters {
                                    None => {
                                        parameters = Some(p.clone());
                                        memory_axes = Some(axes.to_vec());
                                    }
                                    Some(old) => {
                                        if controller::fingerprint(old)?
                                            != controller::fingerprint(p)?
                                            || memory_axes.as_deref() != Some(axes)
                                        {
                                            return Err(
                                                "continuation bound: more than one Hawkes law"
                                                    .into(),
                                            );
                                        }
                                    }
                                }
                            }
                            None => {
                                if depends_on(rate, &z) {
                                    return Err(
                                        "continuation bound: an event rate depends on prices"
                                            .into(),
                                    );
                                }
                            }
                        }
                    }
                    if !moves {
                        continue;
                    }
                    if !hawkes {
                        let q_destination = runtime
                            .law
                            .catalog
                            .get(reset.mode)
                            .ok_or("catalog destination missing")?
                            .inventory_lots;
                        if q_destination.abs() >= q_source.abs() {
                            return Err("continuation bound: a non-market event moves wealth without reducing inventory".into());
                        }
                    }
                    for w in observation.wealth.iter().flatten() {
                        if !w.nonlinear.is_empty() {
                            return Err("continuation bound: nonlinear event wealth".into());
                        }
                        let mut price = 0.0f64;
                        for (axis, c) in w.coefficients.iter().enumerate() {
                            if *c == 0.0 || axis == mark_axis {
                                continue;
                            }
                            if price != 0.0 {
                                return Err(
                                    "continuation bound: event wealth on two price axes".into()
                                );
                            }
                            // The proof prices a fill at a posted order or
                            // command price, never at another coordinate.
                            if !matches!(
                                artifact.binding.features.get(axis.wrapping_sub(prefix)),
                                Some(
                                    Feature::SlotPrice { .. }
                                        | Feature::OrderPrice { .. }
                                        | Feature::CommandPrice { .. }
                                )
                            ) {
                                return Err(
                                    "continuation bound: event wealth on a non-price coordinate"
                                        .into(),
                                );
                            }
                            price = *c;
                        }
                        let cm = w.coefficients[mark_axis];
                        price_coefficient = price_coefficient.max(price.abs());
                        mark_coefficient = mark_coefficient.max((price + cm).abs().next_up());
                        constant = constant.max(w.intercept.max(0.0));
                        constant_abs = constant_abs.max(w.intercept.abs());
                    }
                }
            }
        }
        // 4. Prices of every executable template.
        let mut offset = 0.0f64;
        let execution = artifact
            .execution
            .as_ref()
            .ok_or("continuation bound needs the execution templates")?;
        for template in &execution.templates {
            for command in &template.commands {
                use super::super::parametric::TemplateAction;
                let price = match &command.action {
                    TemplateAction::Post { price, .. }
                    | TemplateAction::Amend { price, .. }
                    | TemplateAction::Reduce { price, .. } => price,
                    TemplateAction::Cancel { .. } => continue,
                };
                let slot = artifact
                    .binding
                    .features
                    .get(price.axis.wrapping_sub(prefix));
                let best = price.axis == bid_axis || price.axis == ask_axis;
                let existing =
                    matches!(slot, Some(Feature::SlotPrice { .. })) && price.offset_ticks == 0;
                if !best && !existing {
                    return Err(
                        "continuation bound: a template price is not best-price relative".into(),
                    );
                }
                offset = offset.max((price.offset_ticks.unsigned_abs() as f64).next_up());
            }
        }
        let parameters = parameters.ok_or("continuation bound: no Hawkes market law")?;
        let memory_axes = memory_axes.ok_or("continuation bound: no Hawkes memory map")?;
        let tick_lot_value = mark.tick_lot_value;
        Ok(Self {
            mark_axis,
            bid_axis,
            ask_axis,
            memory_axes,
            parameters,
            mark_drift: mark_drift.ok_or("no flow")?,
            mark_sigma: mark_variance.ok_or("no flow")?.sqrt().next_up(),
            edges: [edges[0].ok_or("no flow")?, edges[1].ok_or("no flow")?],
            offset,
            price_coefficient,
            mark_coefficient,
            constant,
            constant_abs,
            lots_per_event: (price_coefficient / tick_lot_value).next_up().ceil(),
            inventory,
            tick_lot_value,
            displacement,
        })
    }

    /// Ū for one branch's coordinates over τ seconds (money), or None when a
    /// moment is not certified finite.
    fn branch_upper(&self, coordinates: &[f64], tau: f64) -> Result<Option<f64>> {
        self.branch_bound(coordinates, tau, self.constant)
    }
    /// Bound on the expected absolute incremental wealth: every term of the
    /// upper bound already bounds |W| except the intercept, taken as |c₀|.
    /// Any fixed admissible policy loses at most this, so V >= −Ū_abs.
    fn branch_abs(&self, coordinates: &[f64], tau: f64) -> Result<Option<f64>> {
        self.branch_bound(coordinates, tau, self.constant_abs)
    }
    fn branch_bound(&self, coordinates: &[f64], tau: f64, constant: f64) -> Result<Option<f64>> {
        let up = |x: f64| x.next_up();
        let root = up(tau.sqrt());
        let m0 = coordinates[self.mark_axis];
        if !(m0 > 0.0) {
            return Err("continuation bound needs a positive mark".into());
        }
        let bid_edge = Interval::point(m0).sub(Interval::point(coordinates[self.bid_axis]))?;
        let ask_edge = Interval::point(coordinates[self.ask_axis]).sub(Interval::point(m0))?;
        let edge_now = [
            bid_edge.lower.abs().max(bid_edge.upper.abs()),
            ask_edge.lower.abs().max(ask_edge.upper.abs()),
        ];
        // U3: E sup|edge| <= max(|e0|, |θ|) + 4σ√τ per side; E sup|ΔM| <= |μ|τ + 2σ_m√τ.
        let mut edge_sup = 0.0f64;
        for (now, (theta, sigma)) in edge_now.iter().zip(&self.edges) {
            edge_sup = up(edge_sup + up(now.max(*theta) + up(4.0 * up(sigma * root))));
        }
        let mark_sup = up(up(self.mark_drift.abs() * tau) + up(2.0 * up(self.mark_sigma * root)));
        let x = up(up(edge_sup + self.offset) + up(2.0 * mark_sup));
        let y = up(m0 + mark_sup);
        // U1/U4 on the dominating count.
        let h = self
            .memory_axes
            .iter()
            .map(|row| row.iter().map(|a| coordinates[*a].max(0.0)).collect())
            .collect();
        let memory = super::super::hawkes::Memory::from_state(&self.parameters, 0.0, h)?;
        let events: f64 = memory
            .expected_events_upper(&self.parameters, tau)?
            .iter()
            .fold(0.0, |s, v| up(s + v));
        // K = (1 + ℓ) N + Q bounds all wealth-moving events (reductions are
        // at most the initial inventory plus the passive lots).
        let growth = up(1.0 + self.lots_per_event);
        let k = up(up(growth * events) + self.inventory);
        let per_event =
            up(up(self.price_coefficient * x) + up(up(self.mark_coefficient * y) + constant));
        let mut total = up(k * per_event);
        if self.displacement > 0.0 {
            // J <= Y (z1^K − 1); K z1^K <= z1^{2K} / (e ln z1).
            let z1 = up(1.0 + self.displacement);
            let base = up(z1.powf(up(2.0 * growth)));
            let Some(power) = memory.count_power_upper(&self.parameters, tau, base)? else {
                return Ok(None);
            };
            let moment = up(up(z1.powf(up(2.0 * self.inventory))) * power);
            let ln = z1.ln().next_down();
            if !(ln > 0.0) {
                return Ok(None);
            }
            let k_power = up(moment / (std::f64::consts::E * ln).next_down());
            let jump = up(up(self.price_coefficient + self.mark_coefficient) * up(y * k_power));
            total = up(total + jump);
        }
        // Held inventory against the constant mark drift.
        let drift = up(up(self.inventory * self.tick_lot_value) * up(self.mark_drift.abs() * tau));
        total = up(total + drift);
        Ok(total.is_finite().then_some(total))
    }

    /// Ū(S, τ) for the posterior: the full-information bound of every branch
    /// weighted by its mass (more information never lowers the value).
    pub(super) fn upper(&self, state: &JointPosterior, tau: f64) -> Result<Option<f64>> {
        self.weighted(state, tau, false)
    }
    /// Ū_abs(S, τ): the posterior-weighted absolute bound; V(S) >= −Ū_abs.
    pub(super) fn absolute(&self, state: &JointPosterior, tau: f64) -> Result<Option<f64>> {
        self.weighted(state, tau, true)
    }
    fn weighted(&self, state: &JointPosterior, tau: f64, absolute: bool) -> Result<Option<f64>> {
        if !tau.is_finite() || tau < 0.0 {
            return Err("invalid continuation bound horizon".into());
        }
        let mut total = Interval::point(0.0);
        let mut mass = Interval::point(0.0);
        for branch in &state.branches {
            if !branch.mass.is_finite() || branch.mass < 0.0 {
                return Err("invalid posterior mass in continuation bound".into());
            }
            let bound = if absolute {
                self.branch_abs(&branch.state.coordinates, tau)?
            } else {
                self.branch_upper(&branch.state.coordinates, tau)?
            };
            let Some(value) = bound else {
                return Ok(None);
            };
            let weight = Interval::point(branch.mass);
            total = total.add(weight.mul(Interval::point(value))?)?;
            mass = mass.add(weight)?;
        }
        if mass.upper <= 0.0 {
            return Err("empty posterior".into());
        }
        if mass.lower <= 0.0 {
            return Ok(None);
        }
        Ok(Some(total.div_positive(mass)?.upper))
    }
}
