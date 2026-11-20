//! Closed stationary conditional blocks of the joint event-time generator.
//!
//! Each physical atom keeps its execution context and propagates a theta
//! vector. The killed survivor semigroup is evaluated by positive
//! uniformization; no physical histories are materialized.
//! This is not a projection of moving Hawkes, execution or price coordinates.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-stationary-conditional-cme-v3-receipt-semantics";
const ZERO: Interval = Interval {
    lower: 0.0,
    upper: 0.0,
};
const ONE: Interval = Interval {
    lower: 1.0,
    upper: 1.0,
};
const MAX_ORDER: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum Coverage {
    Observed,
    Missing,
}

pub(super) struct ConditionalStep {
    pub survivor: JointPosterior,
    /// Upper bound for mass omitted by the finite Poisson expansion. This is
    /// carried into the support ledger instead of being treated as certified
    /// represented mass.
    pub escaped_tail: Interval,
    /// Local L1 reconstruction error in the stored survivor vector.
    pub numerical_error: Interval,
    /// Lower/upper enclosure for the mass retained in the finite Poisson
    /// expansion. This is the represented mass passed to the support ledger.
    pub retained_mass: Interval,
}

impl JointKernel<'_> {
    pub(super) fn conditional_cme_step(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        coverage: Coverage,
    ) -> Result<Option<ConditionalStep>> {
        if !dt.is_finite()
            || dt <= 0.0
            || self.model.hidden_states > MAX_ORDER
            || !self.observation.clock_axes.is_empty()
            || self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
        {
            return Ok(None);
        }
        let mut survivor = Vec::with_capacity(prior.branches.len());
        let mut retained_mass = ZERO;
        let mut escaped_tail = ZERO;
        let mut error = ZERO;
        for atom in &prior.branches {
            let Some(rows) = self.conditional_theta_rows(atom, flow, &coverage)? else {
                return Ok(None);
            };
            if rows.iter().all(|row| row.exit == ZERO) {
                let atom_mass = Interval::point(atom.mass);
                retained_mass = retained_mass.add(atom_mass)?;
                survivor.push(atom.clone());
                continue;
            }
            let initial = theta_weights(atom)?;
            let (retained, tail) = advance(&rows, &initial, dt)?;
            escaped_tail = escaped_tail.add(tail)?;
            let atom_retained_mass = sum_intervals(&retained)?;
            retained_mass = retained_mass.add(atom_retained_mass)?;
            let (next, rounding) = materialize(atom, &retained)?;
            error = error.add(rounding)?;
            survivor.push(next);
        }
        // Local unnormalized vector error only. This is not a bound after
        // Bayesian normalization, conditioning on a mark, or clock binning.
        if !self.propagation.tolerance.is_finite()
            || self.propagation.tolerance <= 0.0
            || error.add(escaped_tail)?.upper > self.propagation.tolerance.min(1e-12)
        {
            return Err("conditional CME exceeds its local numerical error budget".into());
        }
        let at_end = |branches| -> Result<JointPosterior> {
            let mut endpoint = prior.with_branches(branches);
            endpoint.time = end;
            self.refresh_known_quote_edges(&mut endpoint)?;
            Ok(endpoint)
        };
        Ok(Some(ConditionalStep {
            survivor: at_end(survivor)?,
            escaped_tail,
            numerical_error: error,
            retained_mass,
        }))
    }

    fn conditional_theta_rows(
        &self,
        atom: &JointBranch,
        flow: &str,
        coverage: &Coverage,
    ) -> Result<Option<Vec<GeneratorRow>>> {
        let f = self.model.joint_flow(&atom.state, flow)?;
        let n = self.model.hidden_states;
        let prefix = n - 1;
        let zero = |field: &Affine| {
            field.intercept == 0.0
                && field.coefficients.iter().all(|c| *c == 0.0)
                && field.nonlinear.is_empty()
        };
        if atom.covariance.is_some()
            || !atom.unnotified.is_empty()
            || !atom.pending.is_empty()
            || !atom.commands.is_empty()
            || f.scheduled.is_some()
            || f.drift[prefix..].iter().any(|field| !zero(field))
            || f.variance[prefix..].iter().any(|field| !zero(field))
            || f.factors.iter().any(|factor| {
                !zero(&factor.variance) && factor.loadings[prefix..].iter().any(|v| *v != 0.0)
            })
            || f.wealth_rate.iter().any(|field| !zero(field))
        {
            return Ok(None);
        }
        if let Some(mark) = self.mark_wealth {
            if atom.state.coordinates[mark.mark_axis] <= 0.0
                || self.law.catalog[atom.state.mode].inventory_lots != 0
            {
                return Ok(None);
            }
        }
        let mut rows = Vec::with_capacity(n);
        for i in 0..n {
            let point = self.model.joint_point(atom, i, atom.mass)?;
            let coords: Vec<_> = point
                .state
                .coordinates
                .iter()
                .copied()
                .map(Interval::point)
                .collect();
            let rate = |field: &Affine| -> Result<Option<Interval>> {
                let nominal = nonnegative_joint(field.at(&point.state.coordinates)?)?;
                Ok(match field.enclose(&coords)? {
                    enclosure::FieldEnclosure::Known(x)
                        if x.lower >= 0.0 && x.lower <= nominal && nominal <= x.upper =>
                    {
                        Some(x)
                    }
                    _ => None,
                })
            };
            let mut transitions = vec![ZERO; n];
            let mut kill = ZERO;
            for (j, field) in f.hidden_rates[i].iter().enumerate() {
                if i == j {
                    continue;
                }
                let Some(r) = rate(field)? else {
                    return Ok(None);
                };
                if r != ZERO && !zero(&f.hidden_wealth[i][j]) {
                    return Ok(None);
                }
                transitions[j] = r;
            }
            for mark in &f.observations {
                if !self
                    .model
                    .joint_mark_enabled(self.law, &point, flow, &mark.label)?
                {
                    continue;
                }
                let physical_event = self
                    .law
                    .events_of(point.state.mode)
                    .find(|(_, binding)| binding.flow == flow && binding.label == mark.label);
                for (j, field) in mark.kernel[i].iter().enumerate() {
                    let Some(r) = rate(field)? else {
                        return Ok(None);
                    };
                    if r == ZERO {
                        continue;
                    }
                    if let Some((event_index, event)) = physical_event {
                        // A physical birth precedes its public receipt. Its
                        // pending/count coordinate must survive silence until
                        // delivery, so it cannot be an immediate killed mark.
                        if event.public_label.is_some() {
                            return Ok(None);
                        }
                        if event.sweep.is_some()
                            || !event.fill_legs.is_empty()
                            || event.completion.is_some()
                        {
                            return Ok(None);
                        }
                        let successors = self.model.joint_physical_path(
                            self.law,
                            &point,
                            event_index,
                            i,
                            j,
                            0.0,
                            point.mass,
                        )?;
                        if successors.len() != 1 {
                            return Ok(None);
                        }
                        let successor = &successors[0];
                        if successor.state.mode != point.state.mode
                            || successor.state.coordinates[prefix..]
                                != point.state.coordinates[prefix..]
                            || successor.accrued_wealth != point.accrued_wealth
                            || successor.covariance != point.covariance
                            || successor.unnotified != point.unnotified
                            || successor.pending != point.pending
                            || successor.path_risk != point.path_risk
                            || successor.commands != point.commands
                            || successor.command_effects != point.command_effects
                            || successor.order_keys != point.order_keys
                            || successor.order_priority != point.order_priority
                            || successor.next_priority != point.next_priority
                        {
                            return Ok(None);
                        }
                        if j != i {
                            transitions[j] = transitions[j].add(r)?;
                        }
                        continue;
                    }
                    if matches!(coverage, Coverage::Missing) {
                        // An unobserved mark can re-enter the theta block only
                        // if its actual reset and execution transport are identity
                        // on everything except theta, and pay zero jump cash.
                        if !zero(&mark.wealth[i][j])
                            || mark.reset.mode != point.state.mode
                            || mark.reset.scale[prefix..].iter().any(|x| *x != 1.0)
                            || mark.reset.shift[prefix..].iter().any(|x| *x != 0.0)
                            || mark
                                .reset
                                .couplings
                                .iter()
                                .skip(prefix)
                                .flatten()
                                .any(|x| *x != 0.0)
                        {
                            return Ok(None);
                        }
                        let mut transported = point.clone();
                        transport_other_orders(
                            self.law,
                            point.state.mode,
                            flow,
                            &mark.label,
                            &mut transported,
                        )?;
                        if transported.order_keys != point.order_keys
                            || transported.order_priority != point.order_priority
                            || transported.next_priority != point.next_priority
                            || transported.commands != point.commands
                            || transported.command_effects != point.command_effects
                        {
                            return Ok(None);
                        }
                        if j != i {
                            transitions[j] = transitions[j].add(r)?;
                        }
                    } else {
                        kill = kill.add(r)?;
                    }
                }
            }
            let exit = transitions.iter().try_fold(kill, |s, r| s.add(*r))?;
            rows.push(GeneratorRow { transitions, exit });
        }
        Ok(Some(rows))
    }
}

struct GeneratorRow {
    // Off-diagonal rates only. Observed marks, including self marks, are in
    // exit but excluded from transitions (the killed sink).
    transitions: Vec<Interval>,
    exit: Interval,
}

fn theta_weights(atom: &JointBranch) -> Result<Vec<Interval>> {
    let scale = Interval::point(atom.theta.masses.iter().copied().fold(0.0, f64::max));
    let weights = atom
        .theta
        .masses
        .iter()
        .map(|&m| Interval::point(m).div_positive(scale).map(nonnegative))
        .collect::<Result<Vec<_>>>()?;
    let total = weights.iter().try_fold(ZERO, |s, m| s.add(*m))?;
    weights
        .into_iter()
        .map(|m| {
            let weight = m.div_positive(total)?.mul(Interval::point(atom.mass))?;
            Ok(nonnegative(weight))
        })
        .collect()
}

fn nonnegative(mut interval: Interval) -> Interval {
    interval.lower = interval.lower.max(0.0);
    interval
}

fn sum_intervals(values: &[Interval]) -> Result<Interval> {
    values.iter().try_fold(ZERO, |sum, value| sum.add(*value))
}

fn materialize(atom: &JointBranch, weights: &[Interval]) -> Result<(JointBranch, Interval)> {
    let masses: Vec<_> = weights
        .iter()
        .map(|x| x.lower + (x.upper - x.lower) * 0.5)
        .collect();
    if weights
        .iter()
        .zip(&masses)
        .any(|(x, m)| x.upper > 0.0 && *m == 0.0)
    {
        return Err("conditional CME rounded away a positive support interval".into());
    }
    let mut next = atom.clone();
    next.mass = masses.iter().sum();
    next.set_theta(ThetaMeasure::new(masses)?)?;
    // Check the reconstructed stored measure, not just the midpoint before
    // summing it into atom.mass and encoding the conditional theta ray.
    let mut error = ZERO;
    for (represented, target) in theta_weights(&next)?.into_iter().zip(weights) {
        let difference = represented.sub(*target)?;
        error = error.add(Interval::point(difference.upper.max(-difference.lower)))?;
    }
    Ok((next, error))
}

fn advance(
    rows: &[GeneratorRow],
    initial: &[Interval],
    dt: f64,
) -> Result<(Vec<Interval>, Interval)> {
    let maximum = rows.iter().map(|row| row.exit.upper).fold(0.0, f64::max);
    // Positive artificial holding rate keeps the uniformization recurrence
    // well conditioned when the physical hazard is near zero.
    // Strict domination prevents an outward-rounded exit/rate from making
    // the holding probability negative at the maximum-rate row.
    let rate = Interval::point(maximum.max(0.25 / dt).next_up());
    rate.validate()?;
    let z = rate.mul(Interval::point(dt))?;
    // The geometric Poisson-tail bound below is valid throughout this range.
    // Leaving room above 1/2 also covers a released mesh whose exact hazard
    // is 1/2 but whose interval upper endpoint rounds just above it.
    if z.lower <= 0.0 || z.upper > 1.0 {
        return Err("conditional CME requires a finer released propagation mesh".into());
    }
    let matrix = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            if row.exit.lower < 0.0 || row.exit.upper >= rate.lower {
                return Err("conditional CME rate does not dominate its generator row".into());
            }
            row.transitions
                .iter()
                .enumerate()
                .filter(|(j, value)| *j == i || **value != ZERO)
                .map(|(j, value)| {
                    let p = if j == i {
                        ONE.sub(row.exit.div_positive(rate)?)?
                    } else {
                        value.div_positive(rate)?
                    };
                    // Each exact entry is in [0,1] because exit is the
                    // sum of these off-diagonal rates and the killed rate,
                    // all nonnegative and strictly dominated by rate. The
                    // diagonal and off-diagonals share that same exit sum.
                    // Intersect only these proved probability constraints.
                    let p = Interval {
                        lower: p.lower.max(0.0),
                        upper: p.upper.min(1.0),
                    };
                    p.validate()?;
                    Ok((j, p))
                })
                .collect::<Result<Vec<_>>>()
        })
        .collect::<Result<Vec<_>>>()?;
    let total = initial.iter().try_fold(ZERO, |s, x| s.add(*x))?;
    let (mut poisson, _) = first_arrival::stopped_clock(rate, dt)?;
    let mut power = initial.to_vec();
    let mut retained = power
        .iter()
        .map(|x| x.mul(poisson).map(nonnegative))
        .collect::<Result<Vec<_>>>()?;
    let mut next = vec![ZERO; rows.len()];
    for order in 1..=MAX_ORDER {
        poisson = nonnegative(
            poisson
                .mul(z)?
                .div_positive(Interval::point(order as f64))?,
        );
        next.fill(ZERO);
        for (source, row) in matrix.iter().enumerate() {
            for &(destination, probability) in row {
                next[destination] =
                    nonnegative(next[destination].add(power[source].mul(probability)?)?);
            }
        }
        std::mem::swap(&mut power, &mut next);
        for (out, x) in retained.iter_mut().zip(&power) {
            *out = nonnegative(out.add(x.mul(poisson)?)?);
        }
        // Every exact generator row is substochastic, so ||b P^k||_1
        // is at most ||b||_1. After p_order the first omitted term is
        // p_(order+1), and all later ratios are at most z/(order+2).
        // Keep at least |theta| terms to represent reachable theta support.
        if order >= rows.len() && poisson.upper <= 2e-17 {
            let first_omitted = poisson
                .mul(z)?
                .div_positive(Interval::point((order + 1) as f64))?;
            let ratio = z.div_positive(Interval::point((order + 2) as f64))?;
            let tail_upper = total
                .mul(first_omitted)?
                .div_positive(ONE.sub(ratio)?)?
                .upper;
            // Killing can remove all omitted powers. Only an upper bound
            // is known, so the omitted-mass lower endpoint must remain zero.
            return Ok((
                retained,
                Interval {
                    lower: 0.0,
                    upper: tail_upper,
                },
            ));
        }
    }
    Err("conditional CME Poisson series exhausted its work bound".into())
}
