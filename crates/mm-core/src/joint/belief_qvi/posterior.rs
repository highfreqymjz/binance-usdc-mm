//! Bounded sparse accumulation of the existing joint kernel's target states.
//! Only equivalent atoms coalesce. Bounded projection accounts for omitted mass separately.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

// Atom iteration and the representative of proportional theta measures affect
// numerical replay and persisted value artifacts, even with no wire change.
pub(super) const KEY_VERSION: &str = "joint-posterior-key-v10-execution-state";

#[derive(Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalKey {
    inventory_atoms: Option<i64>,
    mode: usize,
    coordinates: Vec<u64>,
    theta: Vec<(u64, i32)>,
    wealth: Option<u64>,
    /// Axes and exact bits of the conditional covariance; empty for a point.
    covariance: Vec<u64>,
    unnotified: Vec<UnnotifiedPublic>,
}

/// Borrow the ordered execution/risk context, excluding only diagnostics.
/// The context is interned within a measure, so distinct physical atoms with
/// the same pending/order/risk context share its key allocation. The emitted
/// posterior has the same wire schema.
#[derive(Serialize)]
struct ExecutionKey<'a> {
    execution: &'a Option<std::sync::Arc<super::super::parametric::CatalogState>>,
    path_risk: &'a Option<crate::risk::PathRiskState>,
    pending: PendingKey<'a>,
    order_keys: &'a [Option<JointOrderBinding>],
    commands: &'a [JointCommandBinding],
    command_effects: &'a [CommandEffect],
    order_priority: &'a [Option<u64>],
    next_priority: u64,
}

struct PendingKey<'a>(&'a [PendingNotification]);
impl Serialize for PendingKey<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|pending| {
            let PendingNotification {
                event,
                phase,
                occurred_at: _,
                public_range,
                public_received,
                public_lost,
                completion,
                fills,
            } = pending;
            (
                event,
                phase,
                public_range,
                public_received,
                public_lost,
                completion,
                fills,
            )
        }))
    }
}

/// A finite positive f64 is odd * 2^exponent. Taking out the common
/// power of two and odd gcd gives a unique ray for exact proportionality;
/// normalizing with f64 division here would instead equate distinct priors
/// when their rounded probabilities agree (not safe for exact risk guards).
fn theta_ray(masses: &[f64], key: &mut Vec<(u64, i32)>) -> Result<()> {
    key.clear();
    let mut min_exponent = i32::MAX;
    let mut divisor = 0;
    for &mass in masses {
        if !mass.is_finite() || mass < 0.0 {
            return Err("invalid complete theta measure in posterior key".into());
        }
        if mass == 0.0 {
            // Keep the sign of zero, as for all other float coordinates.
            key.push((0, if mass.is_sign_negative() { -1 } else { 0 }));
            continue;
        }
        let bits = mass.to_bits();
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let fraction = bits & ((1_u64 << 52) - 1);
        let (significand, exponent) = if biased == 0 {
            (fraction, -1074)
        } else {
            (fraction | (1_u64 << 52), biased - 1075)
        };
        let shift = significand.trailing_zeros();
        let odd = significand >> shift;
        let exponent = exponent + shift as i32;
        min_exponent = min_exponent.min(exponent);
        divisor = gcd(divisor, odd);
        key.push((odd, exponent));
    }
    if divisor == 0 {
        return Err("zero complete theta measure in posterior key".into());
    }
    for (odd, exponent) in key {
        if *odd != 0 {
            *odd /= divisor;
            *exponent -= min_exponent;
        }
    }
    Ok(())
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

// Store the exact execution resources once per conditional mixture.
// Occurrence times remain atom-local diagnostics, as in the existing key.
struct ConditionalGroup {
    execution: ExecutionContext,
    atoms: BTreeMap<PhysicalKey, (PhysicalAtom, f64)>,
}

struct ExecutionContext {
    execution: Option<std::sync::Arc<super::super::parametric::CatalogState>>,
    path_risk: Option<crate::risk::PathRiskState>,
    pending: Vec<PendingNotification>,
    order_keys: Vec<Option<JointOrderBinding>>,
    commands: Vec<JointCommandBinding>,
    command_effects: Vec<CommandEffect>,
    order_priority: Vec<Option<u64>>,
    next_priority: u64,
}

struct PhysicalAtom {
    inventory_atoms: Option<i64>,
    mass: f64,
    theta: ThetaMeasure,
    state: State,
    occurrence_times: Vec<f64>,
    accrued_wealth: f64,
    wealth_is_mean: bool,
    accrued_wealth_bounds: Interval,
    covariance: Option<BranchCovariance>,
    unnotified: Vec<UnnotifiedPublic>,
}

impl PhysicalAtom {
    fn into_branch(self, execution: &ExecutionContext, correction: f64) -> JointBranch {
        let mut pending = execution.pending.clone();
        for (message, time) in pending.iter_mut().zip(self.occurrence_times) {
            message.occurred_at = time;
        }
        JointBranch {
            execution: execution.execution.clone(),
            inventory_atoms: self.inventory_atoms,
            mass: self.mass + correction,
            theta: self.theta,
            path_risk: execution.path_risk.clone(),
            state: self.state,
            pending,
            order_keys: execution.order_keys.clone(),
            commands: execution.commands.clone(),
            command_effects: execution.command_effects.clone(),
            order_priority: execution.order_priority.clone(),
            next_priority: execution.next_priority,
            accrued_wealth: self.accrued_wealth,
            wealth_is_mean: self.wealth_is_mean,
            accrued_wealth_bounds: self.accrued_wealth_bounds,
            covariance: self.covariance,
            unnotified: self.unnotified,
        }
    }
}

impl JointPosterior {
    /// A fresh depth packet supplies this covariate to every execution hypothesis
    /// after the preceding interval has been filtered at its previous value.
    pub(crate) fn receive_book_coordinate(&mut self, axis: usize, value: f64) -> Result<()> {
        *self.known_coordinates.get_mut(axis).ok_or("depth axis missing")? = value;
        for branch in &mut self.branches {
            if branch.covariance.as_ref().is_some_and(|c| c.axes.contains(&axis)) {
                return Err("received external depth has latent covariance".into());
            }
            *branch.state.coordinates.get_mut(axis).ok_or("branch depth axis missing")? = value;
            if let Some(risk) = &mut branch.path_risk {
                if let Some(tube) = &mut risk.physical_coordinate_tube {
                    *tube.get_mut(axis).ok_or("risk depth axis missing")? =
                        crate::risk::PathInterval::point(value);
                }
                if let Some(reference) = &mut risk.physical_coordinate_reference {
                    *reference.get_mut(axis).ok_or("risk depth reference missing")? = value;
                }
            }
        }
        Ok(())
    }
}

pub(super) struct JointBranchMeasure {
    contexts: BTreeMap<Vec<u8>, ConditionalGroup>,
    context_key: Vec<u8>,
    /// The execution context `context_key` currently serializes. Successive
    /// inserts mostly come from one source branch and share it; an equal
    /// context reuses the key instead of serializing it again (JSON keys
    /// were a large share of the live filter's CPU on shadow-b1).
    keyed: Option<ExecutionContext>,
    physical_key: PhysicalKey,
    len: usize,
    maximum: usize,
    projection: Option<ProjectionAccumulator>,
    stage: Option<(&'static str, f64)>,
    /// Whether successors into this measure may pool a receipt bin's
    /// unfilled public sweeps (`Model::live_sweep_jumps`). Only a caller
    /// that carries `approximation` into its error account opts in.
    pool: bool,
    /// Upper bound on the L1 mass of the signed difference between this
    /// measure and the exact one caused by pooled approximations. Unlike
    /// `escaped`, the represented measure is not a submeasure of the exact
    /// one: the difference has both signs.
    approximation: f64,
    /// Observation-driven public market (final design §3): every public
    /// trade is an observed event, so a covered interval has no hidden
    /// public sweep and an uncovered one births no anonymous receipt.
    observed_public: bool,
}
struct ProjectionAccumulator {
    escaped: Interval,
}
impl JointBranchMeasure {
    pub(super) fn len(&self) -> usize { self.len }

    pub(super) fn new(maximum: usize) -> Self {
        Self {
            contexts: BTreeMap::new(),
            context_key: Vec::new(),
            keyed: None,
            physical_key: PhysicalKey::default(),
            len: 0,
            maximum,
            projection: None,
            stage: None,
            pool: false,
            approximation: 0.0,
            observed_public: false,
        }
    }

    /// Treat public trades as observed events (see `observed_public`).
    pub(super) fn with_observed_public(mut self) -> Self {
        self.observed_public = true;
        self
    }

    pub(super) fn observes_public(&self) -> bool {
        self.observed_public
    }

    /// Permit pooled unfilled sweeps; see `approximation`.
    pub(super) fn with_pooled_sweeps(mut self) -> Self {
        self.pool = true;
        self
    }

    /// Whether pooled sweeps are permitted (and accounted).
    pub(super) fn pools(&self) -> bool {
        self.pool && self.projection.is_some()
    }

    /// Add an approximation error bound (L1 mass of a signed difference).
    pub(super) fn approximate(&mut self, mass: f64) -> Result<()> {
        if !self.pools() {
            return Err("approximation outside a pooled measure's account".into());
        }
        if !mass.is_finite() || mass < 0.0 {
            return Err("invalid joint approximation mass".into());
        }
        self.approximation = super::super::numeric::nonnegative_add_upper(self.approximation, mass)?;
        Ok(())
    }

    pub(super) fn approximated(&self) -> f64 {
        self.approximation
    }

    pub(super) fn retain_bounded(mut self) -> Self {
        self.projection = Some(ProjectionAccumulator {
            escaped: Interval::point(0.0),
        });
        self
    }

    /// Whether this measure keeps an account of escaped mass.
    pub(super) fn bounded(&self) -> bool {
        self.projection.is_some()
    }

    pub(super) fn escaped(&self) -> Interval {
        self.projection
            .as_ref()
            .map_or(Interval::point(0.0), |p| p.escaped)
    }

    pub(super) fn escape(&mut self, mass: Interval) -> Result<()> {
        let projection = self.projection.as_mut().ok_or_else(|| {
            format!(
                "{}: joint row exceeds retained notification support",
                qvi::COMPUTE_DEADLINE
            )
        })?;
        projection.escaped = projection.escaped.add(mass)?;
        Ok(())
    }

    pub(super) fn at_stage(mut self, stage: &'static str, time: f64) -> Self {
        self.stage = Some((stage, time));
        self
    }

    /// Summarize the support reached at the first rejected insertion. The
    /// marginals overlap and cannot identify an unenumerated remainder.
    #[cold]
    fn capacity_error(&self, incoming: &JointBranch) -> String {
        let mut modes = BTreeSet::new();
        let mut coordinates = BTreeSet::new();
        let mut thetas = BTreeSet::new();
        let mut covariances = BTreeSet::new();
        let mut wealth = BTreeSet::new();
        let mut public_measures = BTreeSet::new();
        let mut pending_max = 0;
        let mut public_labels: BTreeMap<&str, (usize, u32)> = BTreeMap::new();
        let has_context = self.contexts.contains_key(&self.context_key);
        let entries = self.contexts.values().flat_map(|group| {
            group
                .atoms
                .keys()
                .map(|key| (key, group.execution.pending.len()))
        });
        for (key, pending) in entries.chain(std::iter::once((
            &self.physical_key,
            incoming.pending.len(),
        ))) {
            modes.insert(key.mode);
            coordinates.insert(key.coordinates.as_slice());
            thetas.insert(key.theta.as_slice());
            covariances.insert(key.covariance.as_slice());
            wealth.insert(key.wealth);
            public_measures.insert(key.unnotified.as_slice());
            pending_max = pending_max.max(pending);
            for item in &key.unnotified {
                let (atoms, maximum) = public_labels.entry(&item.label).or_default();
                *atoms += 1;
                *maximum = (*maximum).max(item.count);
            }
        }
        let stage = match self.stage {
            Some((stage, time)) => format!("{stage}@{time:.6}s"),
            None => "compact".into(),
        };
        let contexts = self.contexts.len() + usize::from(!has_context);
        let axis_counts: Vec<usize> = {
            let n = coordinates.iter().next().map_or(0, |c| c.len());
            (0..n).map(|i| coordinates.iter().map(|c| c[i]).collect::<BTreeSet<_>>().len()).collect()
        };
        eprintln!("DIAG capacity axes distinct {:?}", axis_counts);
        let mut message = format!(
            "{}: {stage} distinct posterior branches {} exceed limit {} ctx={contexts} x={} pub={} theta={} cov={} mode={} wealth={} pending_max={pending_max} labels={}",
            qvi::COMPUTE_DEADLINE,
            self.len.saturating_add(1),
            self.maximum,
            coordinates.len(),
            public_measures.len(),
            thetas.len(),
            covariances.len(),
            modes.len(),
            wealth.len(),
            public_labels.len(),
        );
        // Bound the text independently of the atom limit. Ties use the
        // ascending label order of the map.
        let mut labels: Vec<_> = public_labels.into_iter().collect();
        labels.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
        for (label, (atoms, maximum)) in labels.into_iter().take(4) {
            let label: String = label.chars().take(24).collect();
            let _ = write!(message, " {label:?}[atoms={atoms},max_count={maximum}]");
        }
        message
    }

    pub(super) fn insert(&mut self, mut branch: JointBranch) -> Result<()> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::MeasureInsert);
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid joint branch mass".into());
        }
        if branch.mass == 0.0 {
            return Ok(());
        }
        // Keep unresolved delivery and reconciliation facts, including source
        // gaps and any still missing private quantities. Order is significant.
        branch.pending.retain(pending_notification_unresolved);
        if branch.pending.iter().any(|p| !p.occurred_at.is_finite()) {
            return Err("nonfinite pending occurrence time in posterior key".into());
        }

        let JointBranch {
            execution,
            inventory_atoms,
            mass: _,
            theta,
            path_risk,
            state: State { mode, coordinates },
            pending,
            order_keys,
            commands,
            command_effects,
            order_priority,
            next_priority,
            accrued_wealth,
            wealth_is_mean: _,
            accrued_wealth_bounds: _,
            covariance,
            unnotified,
        } = &branch;
        if !accrued_wealth.is_finite() || coordinates.iter().any(|x| !x.is_finite()) {
            return Err("nonfinite physical coordinate or wealth in posterior key".into());
        }
        self.physical_key.inventory_atoms = *inventory_atoms;
        self.physical_key.mode = *mode;
        self.physical_key.coordinates.clear();
        self.physical_key
            .coordinates
            .extend(coordinates.iter().map(|x| x.to_bits()));
        theta_ray(&theta.masses, &mut self.physical_key.theta)?;
        // Equal future execution laws can have different terminal utility.
        self.physical_key.wealth = Some(accrued_wealth.to_bits());
        self.physical_key.unnotified.clone_from(unnotified);
        self.physical_key.covariance.clear();
        if let Some(covariance) = covariance {
            self.physical_key
                .covariance
                .extend(covariance.axes.iter().map(|axis| *axis as u64));
            self.physical_key
                .covariance
                .extend(covariance.values.iter().map(|v| v.to_bits()));
        }
        let same = self.keyed.as_ref().is_some_and(|k| {
            k.next_priority == *next_priority
                && k.execution == *execution
                && k.path_risk == *path_risk
                && k.pending == *pending
                && k.order_keys == *order_keys
                && k.commands == *commands
                && k.command_effects == *command_effects
                && k.order_priority == *order_priority
        });
        if !same {
            self.context_key.clear();
            serde_json::to_writer(
                &mut self.context_key,
                &ExecutionKey {
                    execution,
                    path_risk,
                    pending: PendingKey(pending),
                    order_keys,
                    commands,
                    command_effects,
                    order_priority,
                    next_priority: *next_priority,
                },
            )
            .map_err(|e| e.to_string())?;
            self.keyed = Some(ExecutionContext {
                execution: execution.clone(),
                path_risk: path_risk.clone(),
                pending: pending.clone(),
                order_keys: order_keys.clone(),
                commands: commands.clone(),
                command_effects: command_effects.clone(),
                order_priority: order_priority.clone(),
                next_priority: *next_priority,
            });
        }

        if let Some(group) = self.contexts.get_mut(&self.context_key) {
            // The key is lossless on validated path resources. JSON maps
            // nonfinite numbers to null; fail closed on any invalid collision
            // instead of merging it with a different or absent risk resource.
            if group.execution.path_risk != branch.path_risk {
                return Err("ambiguous path risk identity in posterior key".into());
            }
            if let Some((existing, correction)) = group.atoms.get_mut(&self.physical_key) {
                // The key includes nominal wealth. Enclose both histories.
                existing.accrued_wealth_bounds.lower = existing.accrued_wealth_bounds.lower
                    .min(branch.accrued_wealth_bounds.lower);
                existing.accrued_wealth_bounds.upper = existing.accrued_wealth_bounds.upper
                    .max(branch.accrued_wealth_bounds.upper);
                existing.wealth_is_mean |= branch.wealth_is_mean;
                let mass = existing.mass + branch.mass;
                if !mass.is_finite() {
                    return Err("joint branch mass overflow".into());
                }
                // Compensate low-order terms lost while combining equivalent histories.
                // This is not an enclosure of the full propagation error.
                let lost = if existing.mass >= branch.mass {
                    (existing.mass - mass) + branch.mass
                } else {
                    (branch.mass - mass) + existing.mass
                };
                if let Some(projection) = &mut self.projection {
                    // FastTwoSum above gives the exact signed residual of the
                    // two incoming binary weights. Keep a submeasure and charge
                    // only its actual deficit, including upward-rounded sums.
                    let (lower, deficit) = if lost < 0.0 {
                        let lower = mass.next_down();
                        (
                            lower,
                            Interval::point(mass - lower).add(Interval::point(lost))?,
                        )
                    } else {
                        (mass, Interval::point(lost))
                    };
                    existing.mass = lower;
                    projection.escaped = projection.escaped.add(deficit)?;
                } else {
                    let next_correction = *correction + lost;
                    if !next_correction.is_finite() || !(mass + next_correction).is_finite() {
                        return Err("joint branch mass overflow".into());
                    }
                    existing.mass = mass;
                    *correction = next_correction;
                }
                // Do not synthesize/round a new theta vector. Either representative
                // has the same ratios and exact guard signs. Choose deterministically.
                if branch
                    .theta
                    .masses
                    .iter()
                    .map(|x| x.to_bits())
                    .cmp(existing.theta.masses.iter().map(|x| x.to_bits()))
                    .is_lt()
                {
                    existing.theta = branch.theta;
                }
                // Phase is the released age state. The timestamp is not read by
                // the delivery operator, but retained for diagnostic serialization.
                for (old, new) in existing.occurrence_times.iter_mut().zip(branch.pending) {
                    if new.occurred_at.total_cmp(old).is_lt() {
                        *old = new.occurred_at;
                    }
                }
                return Ok(());
            }
        }
        if self.len == self.maximum {
            if self.projection.is_some() {
                // Grow the row support on first reach. Once full its boundary
                // is absorbing for this step: later inflow to admitted states
                // still accumulates, and every outside transition pays its own
                // flux. No previously represented state is retrospectively evicted.
                return self.escape(Interval::point(branch.mass));
            } else {
                return Err(self.capacity_error(&branch));
            }
        }
        let atom = PhysicalAtom {
            inventory_atoms: branch.inventory_atoms,
            mass: branch.mass,
            theta: branch.theta,
            state: branch.state,
            occurrence_times: branch.pending.iter().map(|p| p.occurred_at).collect(),
            accrued_wealth: branch.accrued_wealth,
            wealth_is_mean: branch.wealth_is_mean,
            accrued_wealth_bounds: branch.accrued_wealth_bounds,
            covariance: branch.covariance,
            unnotified: branch.unnotified,
        };
        let group = self
            .contexts
            .entry(self.context_key.clone())
            .or_insert_with(|| ConditionalGroup {
                execution: ExecutionContext {
                    execution: branch.execution,
                    path_risk: branch.path_risk,
                    pending: branch.pending,
                    order_keys: branch.order_keys,
                    commands: branch.commands,
                    command_effects: branch.command_effects,
                    order_priority: branch.order_priority,
                    next_priority: branch.next_priority,
                },
                atoms: BTreeMap::new(),
            });
        group.atoms.insert(self.physical_key.clone(), (atom, 0.0));
        self.len += 1;
        Ok(())
    }

    pub(super) fn into_belief(self) -> JointBelief {
        let blocks = self
            .contexts
            .into_values()
            .map(|group| {
                group
                    .atoms
                    .into_values()
                    .map(|(atom, correction)| atom.into_branch(&group.execution, correction))
                    .collect()
            })
            .collect();
        JointBelief::from_blocks(blocks)
    }
}
