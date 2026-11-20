//! Closed stationary conditional blocks of the joint event-time generator.
//!
//! Each physical atom keeps its execution context and propagates a theta
//! vector. The killed semigroup and pre-receipt occupation are evaluated by
//! the same positive uniformization; no physical histories are materialized.
//! This is not a projection of moving Hawkes, execution or price coordinates.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-stationary-conditional-cme-v1";
const ZERO: Interval = Interval {
    lower: 0.0,
    upper: 0.0,
};
const ONE: Interval = Interval {
    lower: 1.0,
    upper: 1.0,
};
const MAX_ORDER: usize = 64;

pub(super) enum Coverage {
    Observed,
    Missing,
    FirstArrival,
}

pub(super) struct ConditionalStep {
    pub survivor: JointPosterior,
    // Occupation divided by bin duration. Apply the real mark kernel to this
    // measure and multiply by duration to get the per-bin arrival flux.
    pub occupation: Option<JointPosterior>,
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
        let want_occupation = matches!(coverage, Coverage::FirstArrival);
        let mut survivor = Vec::with_capacity(prior.branches.len());
        let mut occupation = want_occupation.then(|| Vec::with_capacity(prior.branches.len()));
        let mut error = ZERO;
        for atom in &prior.branches {
            let Some(rows) = self.conditional_theta_rows(atom, flow, &coverage)? else {
                return Ok(None);
            };
            if rows.iter().all(|row| row.exit == ZERO) {
                survivor.push(atom.clone());
                if let Some(out) = &mut occupation {
                    out.push(atom.clone());
                }
                continue;
            }
            let initial = theta_weights(atom)?;
            let (retained, average, tail) = advance(&rows, &initial, dt, want_occupation)?;
            let (next, rounding) = materialize(atom, &retained)?;
            error = error.add(tail)?.add(rounding)?;
            survivor.push(next);
            if let Some(out) = &mut occupation {
                let (average, rounding) = materialize(atom, &average)?;
                error = error.add(tail)?.add(rounding)?;
                out.push(average);
            }
        }
        // Local unnormalized vector error only. This is not a bound after
        // Bayesian normalization, conditioning on a mark, or clock binning.
        if !self.propagation.tolerance.is_finite()
            || self.propagation.tolerance <= 0.0
            || error.upper > self.propagation.tolerance.min(1e-12)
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
            occupation: occupation.map(at_end).transpose()?,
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
            let mut hidden_self = ZERO;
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
                        if event.public_label.is_some() {
                            if !matches!(coverage, Coverage::Missing) {
                                kill = kill.add(r)?;
                                continue;
                            }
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
                        } else {
                            hidden_self = hidden_self.add(r)?;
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
                        } else {
                            hidden_self = hidden_self.add(r)?;
                        }
                    } else {
                        kill = kill.add(r)?;
                    }
                }
            }
            let exit = transitions
                .iter()
                .try_fold(kill.add(hidden_self)?, |s, r| s.add(*r))?;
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
    occupation: bool,
) -> Result<(Vec<Interval>, Vec<Interval>, Interval)> {
    let maximum = rows.iter().map(|row| row.exit.upper).fold(0.0, f64::max);
    // Positive artificial holding rate also keeps the occupation recurrence
    // well conditioned when the physical hazard is near zero.
    let rate = Interval::point(maximum.max(0.25 / dt));
    let z = rate.mul(Interval::point(dt))?;
    if z.lower <= 0.0 || z.upper > 0.5 {
        return Err("conditional CME requires a finer released propagation mesh".into());
    }
    let matrix = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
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
                    Ok((j, nonnegative(p)))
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
    let mut prefix = if occupation {
        vec![ZERO; rows.len()]
    } else {
        Vec::new()
    };
    let mut average = prefix.clone();
    let mut next = vec![ZERO; rows.len()];
    for order in 1..=MAX_ORDER {
        poisson = nonnegative(
            poisson
                .mul(z)?
                .div_positive(Interval::point(order as f64))?,
        );
        if occupation {
            let weight = poisson.div_positive(z)?;
            for (i, &x) in power.iter().enumerate() {
                prefix[i] = nonnegative(prefix[i].add(x)?);
                average[i] = nonnegative(average[i].add(prefix[i].mul(weight)?)?);
            }
        }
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
        // Tail of both series <= 2 P(N=order) times initial mass for z<=1/2;
        // for the occupation series use k p_k / z = p_{k-1}. Keep at least
        // |theta| terms so positive reachable theta support is represented.
        if order >= rows.len() && poisson.upper <= 2e-17 {
            let tail = total
                .mul(Interval::point(poisson.upper))?
                .mul(Interval::point(2.0))?;
            return Ok((retained, average, tail));
        }
    }
    Err("conditional CME Poisson series exhausted its work bound".into())
}
