//! Sparse conditional CME/FSP of the joint jump generator.
//!
//! Nodes hold a physical/execution context and a theta point. Equal contexts
//! coalesce into conditional theta vectors on output. Physical births, delayed
//! notification phases and command effects use the existing joint targets.
//! The full stationary operator and the frozen jump leg of hybrid propagation
//! share the same domain, transitions and occupation integrator. Jump-leg error
//! bounds exclude continuous motion, splitting and reset-location error.
use super::*;
use posterior::ConditionalStateKey;
use qvi::cell_enclosure::{Interval, MassBox};
use std::collections::BTreeMap;
use theta::theta_weights;

pub(super) const VERSION: &str = "joint-conditional-fsp-v10-hybrid-jump-leg";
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dynamics {
    /// Every represented coordinate remains stationary between jumps.
    Stationary,
    /// Continuous motion has already been applied by the hybrid cell.
    FrozenJump,
}

pub(super) struct ConditionalStep {
    pub survivor: JointPosterior,
    /// FSP first-exit mass plus an upper bound for omitted Poisson powers.
    /// Covered receipts have their own killed sink and never enter this mass.
    pub escaped_tail: Interval,
    /// True when the supported generator has no finite-domain exit channel.
    /// Poisson truncation is accounted separately in the numerical error.
    pub closed_domain: bool,
    /// Local L1 error in the unnormalized survivor measure from reconstruction
    /// and omitted Poisson powers. This is only the CME substep error and
    /// excludes upstream posterior and finite-domain projection errors.
    pub numerical_error: Interval,
    /// Enclosure of retained finite-expansion mass before materialization.
    pub retained_mass: Interval,
    /// A continuous-time birth chain may make arbitrarily many public
    /// notifications in omitted Poisson powers. None preserves that fact.
    pub maximum_new_notifications: Option<u64>,
}

pub(super) struct ConditionalArrival {
    pub survivor: JointPosterior,
    /// L1 bound for the joint survivor and integrated marked-arrival measure.
    /// Includes the local FSP first-exit mass. Excludes upstream, mark
    /// evaluation, receipt-time projection and Bellman error.
    pub l1_error: f64,
    /// Integrated marked arrival masses, in probability units.
    pub emissions: Vec<(String, Vec<JointBranch>)>,
}

struct PropagatedMeasure {
    weights: Vec<Interval>,
    escaped: Interval,
    poisson_tail: Interval,
    /// Time-integrated silent mass, in seconds. Each entry has the same
    /// physical/execution/theta identity as its endpoint weight.
    occupation: Option<Vec<Interval>>,
}

struct Point {
    theta: usize,
    depth: usize,
    context: usize,
    // These timestamps do not enter the generator or the context key. Keep
    // variants only where needed to reproduce the node's diagnostics.
    occurrence_times: Option<Box<[f64]>>,
}

struct ConditionalContext {
    representative: JointBranch,
    theta_nodes: BTreeMap<usize, usize>,
}

struct SparseDomain {
    points: Vec<Point>,
    contexts: Vec<ConditionalContext>,
    context_ids: BTreeMap<ConditionalStateKey, usize>,
    maximum: usize,
    prefix: usize,
}

impl SparseDomain {
    fn context_for(&mut self, branch: &mut JointBranch, depth: usize) -> Result<Option<usize>> {
        posterior::canonicalize_pending(branch)?;
        let key = posterior::conditional_state_key(branch, self.prefix)?;
        if let Some(&context) = self.context_ids.get(&key) {
            return Ok(Some(context));
        }
        if depth > MAX_ORDER || self.contexts.len() == self.maximum {
            return Ok(None);
        }
        let mut representative = branch.clone();
        representative.mass = 1.0;
        let context = self.contexts.len();
        self.context_ids.insert(key, context);
        self.contexts.push(ConditionalContext {
            representative,
            theta_nodes: BTreeMap::new(),
        });
        Ok(Some(context))
    }

    fn intern_theta(
        &mut self,
        context: usize,
        branch: &JointBranch,
        theta: usize,
        depth: usize,
    ) -> Option<usize> {
        let group = &mut self.contexts[context];
        if let Some(&index) = group.theta_nodes.get(&theta) {
            return Some(index);
        }
        if depth > MAX_ORDER {
            return None;
        }
        let occurrence_times = branch
            .pending
            .iter()
            .zip(&group.representative.pending)
            .any(|(left, right)| left.occurred_at.to_bits() != right.occurred_at.to_bits())
            .then(|| branch.pending.iter().map(|p| p.occurred_at).collect());
        let index = self.points.len();
        group.theta_nodes.insert(theta, index);
        self.points.push(Point {
            theta,
            depth,
            context,
            occurrence_times,
        });
        Some(index)
    }

    fn representative_at(&self, index: usize) -> &JointBranch {
        &self.contexts[self.points[index].context].representative
    }

    fn restore_occurrence_times(&self, index: usize, branch: &mut JointBranch) {
        if let Some(times) = &self.points[index].occurrence_times {
            for (pending, time) in branch.pending.iter_mut().zip(times.iter()) {
                pending.occurred_at = *time;
            }
        }
    }
}

struct GeneratorRow {
    // Actual off-diagonal rates. Covered emissions are in kill; finite-domain
    // first exits are in escape. Identity hidden self jumps cancel exactly.
    transitions: BTreeMap<usize, Interval>,
    kill: Interval,
    escape: Interval,
}

impl Default for GeneratorRow {
    fn default() -> Self {
        Self {
            transitions: BTreeMap::new(),
            kill: ZERO,
            escape: ZERO,
        }
    }
}

impl GeneratorRow {
    fn exit(&self) -> Result<Interval> {
        self.transitions
            .values()
            .try_fold(self.kill.add(self.escape)?, |sum, rate| sum.add(*rate))
    }
}

impl JointKernel<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn conditional_cme_step(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        coverage: Coverage,
        bounded: bool,
        dynamics: Dynamics,
    ) -> Result<Option<ConditionalStep>> {
        let Some((domain, rows, initial)) =
            self.conditional_cme_domain(prior, flow, end, dt, coverage, bounded, dynamics)?
        else {
            return Ok(None);
        };
        let PropagatedMeasure {
            weights,
            escaped,
            poisson_tail,
            occupation: _,
        } = advance(&rows, &initial, dt, self.propagation.maximum_steps, false)?;
        let closed_domain = rows.iter().all(|row| row.escape == ZERO);
        let retained_mass = sum_intervals(&weights)?;
        let (survivor, error) = materialize_domain(&domain, &weights, self.model.hidden_states)?;
        // The FSP exit is separately accounted support loss. Only numerical
        // reconstruction and Poisson truncation consume this local budget.
        if !self.propagation.tolerance.is_finite()
            || self.propagation.tolerance <= 0.0
            || error.add(poisson_tail)?.upper > self.propagation.tolerance.min(1e-12)
        {
            return Err("conditional CME exceeds its local numerical error budget".into());
        }
        let mut endpoint = prior.with_branches(survivor);
        endpoint.time = end;
        self.refresh_known_quote_edges(&mut endpoint)?;
        Ok(Some(ConditionalStep {
            survivor: endpoint,
            // Outside the finite domain a covered emission may kill some
            // exited paths. During a missing source all first-exit mass is
            // retained in the unobserved sink, including unresolved receipts.
            escaped_tail: if matches!(coverage, Coverage::Missing) {
                escaped.add(poisson_tail)?
            } else {
                Interval {
                    lower: 0.0,
                    upper: escaped.add(poisson_tail)?.upper,
                }
            },
            closed_domain,
            numerical_error: error.add(poisson_tail)?,
            retained_mass,
            maximum_new_notifications: if self
                .law
                .events
                .iter()
                .any(|event| event.public_label.is_some())
            {
                None
            } else {
                Some(0)
            },
        }))
    }

    /// Integrate the same killed generator used by the observation filter.
    /// Retain the evidence inside the finite graph. Charge escaped paths in
    /// L1 without assigning their mass an invented mark or successor.
    pub(super) fn conditional_cme_arrival(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        dynamics: Dynamics,
    ) -> Result<Option<ConditionalArrival>> {
        let Some((domain, rows, initial)) =
            self.conditional_cme_domain(prior, flow, end, dt, Coverage::Observed, true, dynamics)?
        else {
            return Ok(None);
        };
        let PropagatedMeasure {
            weights,
            escaped,
            poisson_tail,
            occupation,
        } = advance(&rows, &initial, dt, self.propagation.maximum_steps, true)?;
        if !self.propagation.tolerance.is_finite() || self.propagation.tolerance <= 0.0 {
            return Err("invalid conditional CME first-arrival error budget".into());
        }
        // The budget is conditional on entering this cell. Apply it to
        // the lower bound of the incoming (unnormalized) silent mass.
        let incoming_mass = sum_intervals(&initial)?;
        let budget = Interval::point(self.propagation.tolerance.min(1e-12))
            .mul(Interval::point(incoming_mass.lower.max(0.0)))?
            .lower
            .max(0.0);
        if escaped.upper > budget {
            return Ok(None);
        }
        let occupation = occupation.ok_or("conditional CME occupation absent")?;
        let (survivor, survivor_error) =
            materialize_domain(&domain, &weights, self.model.hidden_states)?;
        let (occupied, occupation_error) =
            materialize_domain(&domain, &occupation, self.model.hidden_states)?;
        let maximum_emission_rate = rows
            .iter()
            .map(|row| row.exit().map(|exit| exit.upper))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .fold(0.0, f64::max);
        // The full generator exit rate dominates every represented marked
        // arrival channel, including immediate, public, private and completion
        // outputs. A deleted Poisson path can influence occupation for at most
        // dt, so this bounds its image under the marked kernel.
        let arrival_error = occupation_error
            .add(Interval::point(dt).mul(poisson_tail)?)?
            .mul(Interval::point(maximum_emission_rate))?;
        let numerical = survivor_error.add(poisson_tail)?.add(arrival_error)?;
        let local_error = numerical.add(escaped)?;
        if local_error.upper > budget {
            if escaped.upper > 0.0 {
                // FSP cannot identify the missing outcomes within this
                // budget. Use the moving-coordinate diagnostic row.
                return Ok(None);
            }
            return Err("conditional CME arrival exceeds its local numerical error budget".into());
        }
        let mut endpoint = prior.with_branches(survivor);
        endpoint.time = end;
        self.refresh_known_quote_edges(&mut endpoint)?;
        let mut occupancy = prior.with_branches(occupied);
        occupancy.time = end;
        // The existing marked kernel partitions public quantities jointly
        // across all contexts and applies the actual receipt/wealth resets.
        // Its input is occupation mass, so its output is already integrated.
        let emissions = self.predicted_emissions(&occupancy, flow, None)?;
        Ok(Some(ConditionalArrival {
            survivor: endpoint,
            l1_error: local_error.upper,
            emissions,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn conditional_cme_domain(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        coverage: Coverage,
        bounded: bool,
        dynamics: Dynamics,
    ) -> Result<Option<(SparseDomain, Vec<GeneratorRow>, Vec<Interval>)>> {
        if !dt.is_finite()
            || dt <= 0.0
            || (dynamics == Dynamics::Stationary
                && (!self.observation.clock_axes.is_empty()
                    || self.law.path_risk.is_some()
                    || !self.model.risk_budgets.is_empty()))
        {
            return Ok(None);
        }
        let n = self.model.hidden_states;
        let mut domain = SparseDomain {
            points: Vec::new(),
            contexts: Vec::new(),
            context_ids: BTreeMap::new(),
            maximum: self.law.maximum_branches,
            prefix: n - 1,
        };
        let mut initial = Vec::new();
        for atom in &prior.branches {
            let weights = theta_weights(atom)?;
            let mut atom = atom.clone();
            let Some(context) = domain.context_for(&mut atom, 0)? else {
                return Ok(None);
            };
            for (theta, weight) in weights.into_iter().enumerate() {
                if weight == ZERO {
                    continue;
                }
                let index = domain
                    .intern_theta(context, &atom, theta, 0)
                    .ok_or("initial conditional CME node exceeds depth bound")?;
                initial.resize(domain.points.len(), ZERO);
                initial[index] = initial[index].add(weight)?;
            }
        }
        let mut rows = Vec::new();
        let mut outside_domain = Vec::new();
        while rows.len() < domain.points.len() {
            let index = rows.len();
            let source = &domain.points[index];
            let mut point =
                self.model
                    .joint_point(domain.representative_at(index), source.theta, 1.0)?;
            domain.restore_occurrence_times(index, &mut point);
            let Some(targets) = self.conditional_point_targets(
                &point,
                source.theta,
                flow,
                end,
                coverage,
                dynamics,
            )?
            else {
                if !bounded || initial.get(index).is_some_and(|weight| *weight != ZERO) {
                    return Ok(None);
                }
                // This state is reachable, but its dynamics are outside the
                // stationary proof. Retain only the paths up to their first
                // entry here. The incoming rates are redirected to the FSP
                // sink before uniformization, so this row carries zero mass.
                outside_domain.push(index);
                rows.push(GeneratorRow::default());
                continue;
            };
            let depth = source.depth + 1;
            let mut row = GeneratorRow::default();
            for (target, rate) in targets {
                rate.validate()?;
                if rate.lower < 0.0 {
                    return Err("negative conditional CME transition rate".into());
                }
                if rate == ZERO {
                    continue;
                }
                let Some(mut target) = target else {
                    row.kill = row.kill.add(rate)?;
                    continue;
                };
                let theta = target
                    .theta
                    .masses
                    .iter()
                    .position(|mass| *mass > 0.0)
                    .ok_or("conditional CME target has no theta support")?;
                let destination = if target.pending.len() <= self.law.maximum_pending {
                    domain
                        .context_for(&mut target, depth)?
                        .and_then(|context| domain.intern_theta(context, &target, theta, depth))
                } else {
                    None
                };
                match destination {
                    Some(destination) if destination != index => {
                        let value = row.transitions.entry(destination).or_insert(ZERO);
                        *value = value.add(rate)?;
                    }
                    Some(_) => {}
                    None if bounded => row.escape = row.escape.add(rate)?,
                    None => return Ok(None),
                }
            }
            rows.push(row);
        }
        if !outside_domain.is_empty() {
            // Nodes are discovered in row order, so the cut indices are sorted.
            for row in &mut rows {
                for (_, rate) in row.transitions.extract_if(.., |destination, _| {
                    outside_domain.binary_search(destination).is_ok()
                }) {
                    row.escape = row.escape.add(rate)?;
                }
            }
        }
        initial.resize(rows.len(), ZERO);
        Ok(Some((domain, rows, initial)))
    }

    fn conditional_point_targets(
        &self,
        point: &JointBranch,
        theta: usize,
        flow: &str,
        time: f64,
        coverage: Coverage,
        dynamics: Dynamics,
    ) -> Result<Option<Vec<(Option<JointBranch>, Interval)>>> {
        let f = self.model.joint_flow(&point.state, flow)?;
        let prefix = self.model.hidden_states - 1;
        if point.covariance.is_some()
            || f.scheduled.is_some()
            || (dynamics == Dynamics::Stationary
                && (point.path_risk.is_some()
                    || f.drift[prefix..].iter().any(|field| !zero(field))
                    || f.variance[prefix..].iter().any(|field| !zero(field))
                    || f.factors.iter().any(|factor| {
                        !zero(&factor.variance)
                            && factor.loadings[prefix..].iter().any(|v| *v != 0.0)
                    })
                    || f.wealth_rate.iter().any(|field| !zero(field))))
        {
            return Ok(None);
        }
        if let Some(mark) = self.mark_wealth {
            if point.state.coordinates[mark.mark_axis] <= 0.0 {
                return Ok(None);
            }
        }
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
        let mut targets = Vec::new();
        for (destination, field) in f.hidden_rates[theta].iter().enumerate() {
            if destination == theta {
                continue;
            }
            let Some(r) = rate(field)? else {
                return Ok(None);
            };
            if r != ZERO {
                let wealth = &f.hidden_wealth[theta][destination];
                if dynamics == Dynamics::Stationary && !exact_cash_jump(point, wealth)? {
                    return Ok(None);
                }
                let next =
                    self.model
                        .joint_hidden_target(self.law, point, point, wealth, destination)?;
                targets.push((Some(next), r));
            }
        }
        for mark in &f.observations {
            if !self
                .model
                .joint_mark_enabled(self.law, point, flow, &mark.label)?
            {
                continue;
            }
            let event = self
                .law
                .events_of(point.state.mode)
                .find(|(_, event)| event.flow == flow && event.label == mark.label);
            for (destination, field) in mark.kernel[theta].iter().enumerate() {
                let Some(r) = rate(field)? else {
                    return Ok(None);
                };
                if r == ZERO {
                    continue;
                }
                if event.is_none() && matches!(coverage, Coverage::Observed) {
                    targets.push((None, r));
                    continue;
                }
                // A jump between exact physical coordinates is a node
                // transition, even though the coordinates are continuous in
                // the full model. Between jumps they must remain stationary.
                if dynamics == Dynamics::Stationary
                    && (!exact_cash_jump(point, &mark.wealth[theta][destination])?
                        || !exact_point_reset(&point.state, &mark.reset, prefix)?)
                {
                    return Ok(None);
                }
                if let Some((event, _)) = event {
                    let successors = self.model.joint_physical_path(
                        self.law,
                        point,
                        event,
                        theta,
                        destination,
                        time,
                        1.0,
                    )?;
                    // The exact binary phase probabilities must conserve one.
                    // The broad model validator allows a numerical tolerance;
                    // that tolerance cannot justify a substochastic proof here.
                    if (MassBox {
                        probabilities: successors.iter().map(|s| Interval::point(s.mass)).collect(),
                    })
                    .validate()
                    .is_err()
                    {
                        return Ok(None);
                    }
                    for mut next in successors {
                        let weight = Interval::point(next.mass);
                        next.mass = 1.0;
                        targets.push((Some(next), nonnegative(r.mul(weight)?)));
                    }
                } else {
                    let next = self.model.immediate_mark_target(
                        self.law,
                        flow,
                        point,
                        point,
                        theta,
                        destination,
                        mark,
                    )?;
                    targets.push((Some(next), r));
                }
            }
        }
        let observed = matches!(coverage, Coverage::Observed);
        self.model.joint_execution_transitions(
            self.law,
            point,
            point,
            theta,
            observed,
            |target, rate| {
                targets.push((target, Interval::point(rate)));
                Ok(())
            },
        )?;
        // Exchangeable receipts are a count death chain. Their rate is
        // count * rate(theta), preserving dependencies through hidden jumps.
        for (index, count) in point.unnotified.iter().enumerate() {
            let r = Interval::point(f64::from(count.count)).mul(Interval::point(
                self.law.delivery.hypotheses[theta].public_rates[0],
            ))?;
            if r == ZERO {
                continue;
            }
            let next = if observed {
                None
            } else {
                let mut next = point.clone();
                next.remove_public_receipt(index);
                Some(next)
            };
            targets.push((next, nonnegative(r)));
        }
        Ok(Some(targets))
    }
}

fn zero(field: &Affine) -> bool {
    field.intercept == 0.0
        && field.coefficients.iter().all(|c| *c == 0.0)
        && field.nonlinear.is_empty()
}

/// Check the same arithmetic order as Reset::apply on the physical axes.
/// Theta coordinates are replaced by the destination hypothesis. Products
/// outside the signed-unit and zero cases require a different proof.
fn exact_point_reset(source: &State, reset: &Reset, prefix: usize) -> Result<bool> {
    let nominal = reset.apply(source)?;
    for (axis, &coordinate) in source.coordinates.iter().enumerate().skip(prefix) {
        let Some(scaled) = exact_unit_product(coordinate, reset.scale[axis]) else {
            return Ok(false);
        };
        let Some(shifted) = first_arrival::exact_sum(scaled, reset.shift[axis]) else {
            return Ok(false);
        };
        let mut coupled = 0.0;
        if let Some(row) = reset.couplings.get(axis) {
            for (&coefficient, &value) in row.iter().zip(&source.coordinates) {
                let Some(next) = exact_unit_product(coefficient, value)
                    .and_then(|term| first_arrival::exact_sum(coupled, term))
                else {
                    return Ok(false);
                };
                coupled = next;
            }
        }
        if first_arrival::exact_sum(shifted, coupled) != Some(nominal.coordinates[axis]) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn exact_unit_product(left: f64, right: f64) -> Option<f64> {
    (left == 0.0 || right == 0.0 || left.abs() == 1.0 || right.abs() == 1.0).then(|| left * right)
}

/// A singleton field enclosure establishes the exact binary cash increment.
/// TwoSum then checks that the actual stored addition represents it exactly.
/// Non-singleton cash and rounded accumulation require a wealth enclosure.
fn exact_cash_jump(source: &JointBranch, wealth: &Affine) -> Result<bool> {
    let coordinates: Vec<_> = source
        .state
        .coordinates
        .iter()
        .copied()
        .map(Interval::point)
        .collect();
    let enclosure::FieldEnclosure::Known(delta) = wealth.enclose(&coordinates)? else {
        return Ok(false);
    };
    if delta.lower != delta.upper || wealth.at(&source.state.coordinates)? != delta.lower {
        return Ok(false);
    }
    if !(source.accrued_wealth + delta.lower).is_finite() {
        return Err("conditional CME cash accumulation overflow".into());
    }
    Ok(first_arrival::exact_sum(source.accrued_wealth, delta.lower).is_some())
}

fn nonnegative(mut interval: Interval) -> Interval {
    interval.lower = interval.lower.max(0.0);
    interval
}

fn sum_intervals(values: &[Interval]) -> Result<Interval> {
    values.iter().try_fold(ZERO, |sum, value| sum.add(*value))
}

fn materialize_domain(
    domain: &SparseDomain,
    weights: &[Interval],
    n: usize,
) -> Result<(Vec<JointBranch>, Interval)> {
    if weights.len() != domain.points.len() {
        return Err("conditional CME materialization has the wrong number of nodes".into());
    }
    let mut survivor = Vec::with_capacity(domain.contexts.len());
    let mut error = ZERO;
    let mut conditional_weights = vec![ZERO; n];
    // Traverse the same canonical context-key order as insertion into the
    // posterior. Each context owns its theta indices for both semigroup outputs.
    for &context in domain.context_ids.values() {
        let mut first = None::<usize>;
        for (&theta, &index) in &domain.contexts[context].theta_nodes {
            let weight = weights[index];
            conditional_weights[theta] = weight;
            if weight != ZERO {
                first = Some(first.map_or(index, |previous| previous.min(index)));
            }
        }
        let Some(first) = first else {
            continue;
        };
        let (mut next, rounding) =
            materialize(domain.representative_at(first), &conditional_weights)?;
        domain.restore_occurrence_times(first, &mut next);
        conditional_weights.fill(ZERO);
        error = error.add(rounding)?;
        survivor.push(next);
    }
    Ok((survivor, error))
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
    maximum_steps: usize,
    integrate: bool,
) -> Result<PropagatedMeasure> {
    let exits = rows
        .iter()
        .map(GeneratorRow::exit)
        .collect::<Result<Vec<_>>>()?;
    let maximum = exits.iter().map(|exit| exit.upper).fold(0.0, f64::max);
    if maximum == 0.0 {
        return Ok(PropagatedMeasure {
            weights: initial.to_vec(),
            escaped: ZERO,
            poisson_tail: ZERO,
            occupation: if integrate {
                Some(
                    initial
                        .iter()
                        .map(|x| x.mul(Interval::point(dt)))
                        .collect::<Result<_>>()?,
                )
            } else {
                None
            },
        });
    }
    // Strict domination protects the holding probability under rounding.
    let rate = Interval::point(maximum.max(0.25 / dt).next_up());
    rate.validate()?;
    // Semigroup composition keeps the released observation interval intact.
    // Scale its rate by the integer piece count, retaining an interval for
    // the division, so the pieces cover exactly the requested duration.
    let full_z = rate.mul(Interval::point(dt))?;
    let pieces = full_z.upper.floor() + 1.0;
    if !pieces.is_finite()
        || pieces < 1.0
        || pieces > (1_u64 << 53) as f64
        || pieces > maximum_steps as f64
    {
        return Err(format!(
            "{}: conditional CME time subdivision exhausted",
            qvi::COMPUTE_DEADLINE
        )
        .into());
    }
    let clock_rate = rate.div_positive(Interval::point(pieces))?;
    let z = clock_rate.mul(Interval::point(dt))?;
    if z.lower <= 0.0 || z.upper > 1.0 {
        return Err("conditional CME time subdivision cannot enclose a positive clock".into());
    }
    let sink = rows.len();
    let mut matrix = Vec::with_capacity(sink + 1);
    let probability = |rate_value: Interval| -> Result<Interval> {
        let p = rate_value.div_positive(rate)?;
        let p = Interval {
            lower: p.lower.max(0.0),
            upper: p.upper.min(1.0),
        };
        p.validate()?;
        Ok(p)
    };
    for (index, (row, exit)) in rows.iter().zip(exits).enumerate() {
        if exit.lower < 0.0 || exit.upper >= rate.lower {
            return Err("conditional CME rate does not dominate its generator row".into());
        }
        let holding = ONE.sub(exit.div_positive(rate)?)?;
        let holding = Interval {
            lower: holding.lower.max(0.0),
            upper: holding.upper.min(1.0),
        };
        holding.validate()?;
        let mut entries = vec![(index, holding)];
        for (&destination, &r) in &row.transitions {
            entries.push((destination, probability(r)?));
        }
        if row.escape != ZERO {
            entries.push((sink, probability(row.escape)?));
        }
        matrix.push(entries);
    }
    // Absorbing first-exit state. Observed killing is deliberately excluded.
    matrix.push(vec![(sink, ONE)]);
    let total = sum_intervals(initial)?;
    let (first_poisson, _) = first_arrival::stopped_clock(clock_rate, dt)?;
    let mut poisson = vec![first_poisson];
    let mut tail = None;
    for order in 1..=MAX_ORDER {
        let term = nonnegative(
            poisson[order - 1]
                .mul(z)?
                .div_positive(Interval::point(order as f64))?,
        );
        poisson.push(term);
        if term.upper <= 2e-17 {
            let first_omitted = term
                .mul(z)?
                .div_positive(Interval::point((order + 1) as f64))?;
            let ratio = z.div_positive(Interval::point((order + 2) as f64))?;
            let raw_tail = Interval {
                lower: first_omitted.lower.max(0.0),
                upper: first_omitted.div_positive(ONE.sub(ratio)?)?.upper,
            };
            let propagated_tail = Interval {
                lower: 0.0,
                upper: total.mul(Interval::point(raw_tail.upper))?.upper,
            };
            tail = Some((raw_tail, propagated_tail));
            break;
        }
    }
    let (raw_tail, local_tail) =
        tail.ok_or("conditional CME Poisson series exhausted its work bound")?;
    let coefficients = if integrate {
        // Integral of exp(-lambda s) (lambda s)^k/k! over one piece is
        // lambda^-1 sum_{j=k+1}^infinity Pois(z,j). Positive suffix sums
        // avoid cancellation at tiny hazards. Retain through j=N+1.
        let mut suffix = raw_tail;
        let mut coefficients = vec![ZERO; poisson.len()];
        for order in (0..poisson.len()).rev() {
            coefficients[order] = nonnegative(suffix.div_positive(rate)?);
            suffix = suffix.add(poisson[order])?;
        }
        Some(coefficients)
    } else {
        None
    };
    let mut weights = initial.to_vec();
    weights.push(ZERO);
    let mut occupation = coefficients.as_ref().map(|_| vec![ZERO; weights.len()]);
    let mut omitted = ZERO;
    for _ in 0..pieces as usize {
        let mut power = weights;
        let mut retained = vec![ZERO; power.len()];
        let mut next = vec![ZERO; power.len()];
        for (order, probability) in poisson.iter().enumerate() {
            if order > 0 {
                next.fill(ZERO);
                for (source, row) in matrix.iter().enumerate() {
                    for &(destination, probability) in row {
                        next[destination] =
                            nonnegative(next[destination].add(power[source].mul(probability)?)?);
                    }
                }
                std::mem::swap(&mut power, &mut next);
            }
            for (out, x) in retained.iter_mut().zip(&power) {
                *out = nonnegative(out.add(x.mul(*probability)?)?);
            }
            if let (Some(occupation), Some(coefficients)) = (&mut occupation, &coefficients) {
                for (out, x) in occupation.iter_mut().zip(&power) {
                    *out = nonnegative(out.add(x.mul(coefficients[order])?)?);
                }
            }
        }
        // Substochastic rows bound every omitted power by original mass.
        // Earlier omissions remain omitted in all later semigroup pieces.
        omitted = omitted.add(local_tail)?;
        weights = retained;
    }
    let escaped = weights.pop().ok_or("conditional CME escape state absent")?;
    if let Some(occupation) = &mut occupation {
        occupation
            .pop()
            .ok_or("conditional CME escape occupation absent")?;
    }
    Ok(PropagatedMeasure {
        weights,
        escaped,
        poisson_tail: omitted,
        occupation,
    })
}
