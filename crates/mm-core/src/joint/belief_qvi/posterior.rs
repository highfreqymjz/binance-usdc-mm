//! Bounded sparse accumulation of the existing joint kernel's target states.
//! Only equivalent atoms coalesce. Bounded projection accounts for omitted mass separately.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Weak;

// Atom iteration and the representative of proportional theta measures affect
// numerical replay and persisted value artifacts, even with no wire change.
pub(super) const KEY_VERSION: &str = "joint-posterior-key-v4-shared-execution";

#[derive(Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalKey {
    mode: usize,
    coordinates: Vec<u64>,
    theta: Vec<(u64, i32)>,
    wealth: u64,
    /// Axes and exact bits of the conditional covariance; empty for a point.
    covariance: Vec<u64>,
    unnotified: Vec<UnnotifiedPublic>,
}

impl PhysicalKey {
    fn update(&mut self, branch: &JointBranch, conditional_prefix: Option<usize>) -> Result<()> {
        let JointBranch {
            mass: _,
            theta,
            state: State { mode, coordinates },
            execution: _,
            accrued_wealth,
            covariance,
            unnotified,
        } = branch;
        if !accrued_wealth.is_finite() || coordinates.iter().any(|x| !x.is_finite()) {
            return Err("nonfinite physical coordinate or wealth in posterior key".into());
        }
        self.mode = *mode;
        self.coordinates.clear();
        let physical_coordinates = coordinates
            .get(conditional_prefix.unwrap_or(0)..)
            .ok_or("conditional theta prefix exceeds state dimension")?;
        self.coordinates
            .extend(physical_coordinates.iter().map(|x| x.to_bits()));
        if conditional_prefix.is_some() {
            self.theta.clear();
        } else {
            theta_ray(&theta.masses, &mut self.theta)?;
        }
        self.wealth = accrued_wealth.to_bits();
        self.unnotified.clone_from(unnotified);
        self.covariance.clear();
        if let Some(covariance) = covariance {
            self.covariance
                .extend(covariance.axes.iter().map(|axis| *axis as u64));
            self.covariance
                .extend(covariance.values.iter().map(|v| v.to_bits()));
        }
        Ok(())
    }
}

/// Physical/execution context for a conditional theta vector. Only the
/// diagnostic theta prefix and pending occurrence timestamps are excluded.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ConditionalStateKey {
    physical: PhysicalKey,
    execution: Vec<u8>,
}

pub(super) fn conditional_state_key(
    branch: &JointBranch,
    prefix: usize,
) -> Result<ConditionalStateKey> {
    let mut physical = PhysicalKey::default();
    physical.update(branch, Some(prefix))?;
    let execution = &branch.execution;
    let execution = serde_json::to_vec(&ExecutionKey::new(execution)).map_err(|e| e.to_string())?;
    Ok(ConditionalStateKey {
        physical,
        execution,
    })
}

pub(super) fn canonicalize_pending(branch: &mut JointBranch) -> Result<()> {
    if branch
        .pending
        .iter()
        .any(|pending| !pending_notification_unresolved(pending))
    {
        branch.pending.retain(pending_notification_unresolved);
    }
    if branch
        .pending
        .iter()
        .any(|pending| !pending.occurred_at.is_finite())
    {
        return Err("nonfinite pending occurrence time in posterior key".into());
    }
    Ok(())
}

/// Borrow the ordered execution/risk context, excluding only diagnostics.
/// The context is interned within a measure, so distinct physical atoms with
/// the same pending/order/risk context share its key allocation.
#[derive(Serialize)]
struct ExecutionKey<'a> {
    path_risk: &'a Option<crate::risk::PathRiskState>,
    pending: PendingKey<'a>,
    order_keys: &'a [Option<JointOrderBinding>],
    commands: &'a [JointCommandBinding],
    command_effects: &'a [CommandEffect],
    order_priority: &'a [Option<u64>],
    next_priority: u64,
}

impl<'a> ExecutionKey<'a> {
    fn new(execution: &'a JointExecutionContext) -> Self {
        Self {
            path_risk: &execution.path_risk,
            pending: PendingKey(&execution.pending),
            order_keys: &execution.order_keys,
            commands: &execution.commands,
            command_effects: &execution.command_effects,
            order_priority: &execution.order_priority,
            next_priority: execution.next_priority,
        }
    }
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

// Keep distinct physical atoms with one execution context during accumulation.
// Occurrence times are diagnostics (the clock in the generator is the phase).
struct ConditionalGroup {
    key: Arc<[u8]>,
    execution: Arc<JointExecutionContext>,
    atoms: BTreeMap<Arc<PhysicalKey>, (PhysicalAtom, f64)>,
}

struct PhysicalAtom {
    mass: f64,
    theta: ThetaMeasure,
    state: State,
    occurrence_times: Vec<f64>,
    accrued_wealth: f64,
    covariance: Option<BranchCovariance>,
    unnotified: Vec<UnnotifiedPublic>,
}

impl PhysicalAtom {
    fn with_execution(self, execution: Arc<JointExecutionContext>, correction: f64) -> JointBranch {
        JointBranch {
            mass: self.mass + correction,
            theta: self.theta,
            state: self.state,
            execution,
            accrued_wealth: self.accrued_wealth,
            covariance: self.covariance,
            unnotified: self.unnotified,
        }
    }
}

pub(super) struct JointBranchMeasure {
    contexts: BTreeMap<Arc<[u8]>, ConditionalGroup>,
    context_key: Vec<u8>,
    keyed_execution: Weak<JointExecutionContext>,
    physical_key: PhysicalKey,
    len: usize,
    maximum: usize,
    projection: Option<ProjectionAccumulator>,
    stage: Option<(&'static str, f64)>,
}
struct ProjectionAccumulator {
    escaped: Interval,
    // Build on first overflow. Keep one index entry per retained atom.
    ranked: Option<BTreeSet<ProjectionKey>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ProjectionKey {
    // Positive finite binary64 masses have the same order as their bits.
    weight: u64,
    context: Arc<[u8]>,
    physical: Arc<PhysicalKey>,
}

impl ProjectionKey {
    fn new(weight: f64, context: &Arc<[u8]>, physical: &Arc<PhysicalKey>) -> Self {
        Self {
            weight: weight.to_bits(),
            context: Arc::clone(context),
            physical: Arc::clone(physical),
        }
    }
}
impl JointBranchMeasure {
    pub(super) fn new(maximum: usize) -> Self {
        Self {
            contexts: BTreeMap::new(),
            context_key: Vec::new(),
            keyed_execution: Weak::new(),
            physical_key: PhysicalKey::default(),
            len: 0,
            maximum,
            projection: None,
            stage: None,
        }
    }

    pub(super) fn retain_bounded(mut self) -> Self {
        self.projection = Some(ProjectionAccumulator {
            escaped: Interval::point(0.0),
            ranked: None,
        });
        self
    }

    pub(super) fn escaped(&self) -> Interval {
        self.projection
            .as_ref()
            .map_or(Interval::point(0.0), |p| p.escaped)
    }

    pub(super) fn is_bounded(&self) -> bool {
        self.projection.is_some()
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

    fn make_projection_room(&mut self, incoming: f64) -> Result<bool> {
        let projection = self
            .projection
            .as_mut()
            .ok_or("missing support projection")?;
        let contexts = &self.contexts;
        let ranked = projection.ranked.get_or_insert_with(|| {
            contexts
                .iter()
                .flat_map(|(context, group)| {
                    group.atoms.iter().map(move |(key, (atom, _))| {
                        ProjectionKey::new(atom.mass, context, key)
                    })
                })
                .collect()
        });
        let lowest = ranked.first().ok_or("zero retained atom capacity")?;
        // The context and physical keys preserve the original tie order.
        if incoming.to_bits() <= lowest.weight {
            projection.escaped = projection.escaped.add(Interval::point(incoming))?;
            return Ok(false);
        }
        let lowest = ranked.pop_first().ok_or("missing lowest projected atom")?;
        let group = self
            .contexts
            .get_mut(&lowest.context)
            .ok_or("missing projection context")?;
        let (evicted, _) = group
            .atoms
            .remove(&lowest.physical)
            .ok_or("missing evicted atom")?;
        projection.escaped = projection.escaped.add(Interval::point(evicted.mass))?;
        if group.atoms.is_empty() {
            self.contexts.remove(&lowest.context);
        }
        self.len -= 1;
        Ok(true)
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
        let has_context = self.contexts.contains_key(self.context_key.as_slice());
        let entries = self.contexts.values().flat_map(|group| {
            group
                .atoms
                .keys()
                .map(|key| (key.as_ref(), group.execution.pending.len()))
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
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid joint branch mass".into());
        }
        if branch.mass == 0.0 {
            return Ok(());
        }
        // Keep unresolved delivery and reconciliation facts, including source
        // gaps and any still missing private quantities. Order is significant.
        canonicalize_pending(&mut branch)?;

        self.physical_key.update(&branch, None)?;
        let execution = &branch.execution;
        // Repeated children that leave execution unchanged need neither a
        // deep clone nor re-encoding of the execution key. Weak identity is
        // ABA-safe and prevents in-place mutation of a cached allocation.
        if self.keyed_execution.as_ptr() != Arc::as_ptr(execution) {
            self.context_key.clear();
            serde_json::to_writer(&mut self.context_key, &ExecutionKey::new(execution))
                .map_err(|e| e.to_string())?;
            self.keyed_execution = Arc::downgrade(execution);
        }

        if let Some(group) = self.contexts.get_mut(self.context_key.as_slice()) {
            // The key is lossless on validated path resources. JSON maps
            // nonfinite numbers to null; fail closed on any invalid collision
            // instead of merging it with a different or absent risk resource.
            if group.execution.path_risk != branch.path_risk {
                return Err("ambiguous path risk identity in posterior key".into());
            }
            if let Some((existing, correction)) = group.atoms.get_mut(&self.physical_key) {
                let previous_mass = existing.mass;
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
                for (old, new) in existing
                    .occurrence_times
                    .iter_mut()
                    .zip(&branch.execution.pending)
                {
                    if new.occurred_at.total_cmp(old).is_lt() {
                        *old = new.occurred_at;
                    }
                }
                let current_mass = existing.mass;
                if previous_mass != current_mass
                    && let Some(ranked) = self.projection.as_mut().and_then(|p| p.ranked.as_mut())
                {
                    let (physical, _) = group
                        .atoms
                        .get_key_value(&self.physical_key)
                        .ok_or("missing merged projected atom")?;
                    if !ranked.remove(&ProjectionKey::new(previous_mass, &group.key, physical)) {
                        return Err("missing projected atom rank".into());
                    }
                    ranked.insert(ProjectionKey::new(current_mass, &group.key, physical));
                }
                return Ok(());
            }
        }
        if self.len == self.maximum {
            if self.projection.is_some() {
                if !self.make_projection_room(branch.mass)? {
                    return Ok(());
                }
            } else {
                return Err(self.capacity_error(&branch));
            }
        }
        let atom = PhysicalAtom {
            mass: branch.mass,
            theta: branch.theta,
            state: branch.state,
            occurrence_times: branch
                .execution
                .pending
                .iter()
                .map(|p| p.occurred_at)
                .collect(),
            accrued_wealth: branch.accrued_wealth,
            covariance: branch.covariance,
            unnotified: branch.unnotified,
        };
        let key = self
            .contexts
            .get_key_value(self.context_key.as_slice())
            .map_or_else(
                || Arc::from(self.context_key.as_slice()),
                |(key, _)| Arc::clone(key),
            );
        let group = self
            .contexts
            .entry(Arc::clone(&key))
            .or_insert_with(|| ConditionalGroup {
                key,
                execution: branch.execution,
                atoms: BTreeMap::new(),
            });
        let physical = Arc::new(self.physical_key.clone());
        if let Some(ranked) = self.projection.as_mut().and_then(|p| p.ranked.as_mut()) {
            ranked.insert(ProjectionKey::new(atom.mass, &group.key, &physical));
        }
        group.atoms.insert(physical, (atom, 0.0));
        self.len += 1;
        Ok(())
    }

    pub(super) fn into_support(self) -> Vec<JointBranch> {
        let mut support = Vec::with_capacity(self.len);
        for ConditionalGroup { execution, atoms, .. } in self.contexts.into_values() {
            let mut clock_variants = BTreeMap::new();
            for (atom, correction) in atoms.into_values() {
                let context = if atom
                    .occurrence_times
                    .iter()
                    .zip(&execution.pending)
                    .all(|(a, p)| a.to_bits() == p.occurred_at.to_bits())
                {
                    Arc::clone(&execution)
                } else {
                    // The key ignores diagnostic clocks, but the persisted data
                    // must not overwrite the history of an unrelated atom.
                    let key = atom
                        .occurrence_times
                        .iter()
                        .map(|time| time.to_bits())
                        .collect::<Vec<_>>();
                    Arc::clone(clock_variants.entry(key).or_insert_with(|| {
                        let mut variant = (*execution).clone();
                        for (p, time) in variant.pending.iter_mut().zip(&atom.occurrence_times) {
                            p.occurred_at = *time;
                        }
                        Arc::new(variant)
                    }))
                };
                support.push(atom.with_execution(context, correction));
            }
        }
        support
    }
}

/// Persist the same sparse support as a context table and indexed atoms.
/// Context indexes are assigned by first use, never by allocation address.
pub(super) mod wire_support {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error as _, ser::Error as _};
    use std::collections::HashMap;

    #[derive(Serialize)]
    struct AtomRef<'a> {
        mass: f64,
        theta: &'a ThetaMeasure,
        state: &'a State,
        execution: usize,
        accrued_wealth: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        covariance: &'a Option<BranchCovariance>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        unnotified: &'a Vec<UnnotifiedPublic>,
    }

    #[derive(Serialize)]
    struct SupportRef<'a> {
        contexts: Vec<&'a JointExecutionContext>,
        atoms: Vec<AtomRef<'a>>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Support {
        contexts: Vec<Arc<JointExecutionContext>>,
        atoms: Vec<JointAtom<usize>>,
    }

    pub(in crate::joint::belief_qvi) fn serialize<S: Serializer>(
        support: &[JointBranch],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut by_address = HashMap::new();
        let mut by_content = HashMap::new();
        let mut contexts = Vec::new();
        let mut atoms = Vec::with_capacity(support.len());
        for atom in support {
            let address = Arc::as_ptr(&atom.execution);
            let execution = if let Some(index) = by_address.get(&address) {
                *index
            } else {
                // Content lookup makes checkpoint and fingerprint independent
                // of whether equal contexts already share an allocation.
                let key = serde_json::to_vec(&*atom.execution).map_err(S::Error::custom)?;
                let index = *by_content.entry(key).or_insert_with(|| {
                    let index = contexts.len();
                    contexts.push(&*atom.execution);
                    index
                });
                by_address.insert(address, index);
                index
            };
            atoms.push(AtomRef {
                mass: atom.mass,
                theta: &atom.theta,
                state: &atom.state,
                execution,
                accrued_wealth: atom.accrued_wealth,
                covariance: &atom.covariance,
                unnotified: &atom.unnotified,
            });
        }
        SupportRef { contexts, atoms }.serialize(serializer)
    }

    pub(in crate::joint::belief_qvi) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<JointBranch>, D::Error> {
        let Support { contexts, atoms } = Support::deserialize(deserializer)?;
        let mut next = 0;
        let mut support = Vec::with_capacity(atoms.len());
        for atom in atoms {
            if atom.execution > next {
                return Err(D::Error::custom(
                    "joint execution context is not ordered by first use",
                ));
            }
            let execution = contexts.get(atom.execution).ok_or_else(|| {
                D::Error::custom("joint atom references a missing execution context")
            })?;
            if atom.execution == next {
                next += 1;
            }
            support.push(JointBranch {
                mass: atom.mass,
                theta: atom.theta,
                state: atom.state,
                execution: Arc::clone(execution),
                accrued_wealth: atom.accrued_wealth,
                covariance: atom.covariance,
                unnotified: atom.unnotified,
            });
        }
        if next != contexts.len() {
            return Err(D::Error::custom("unused joint execution context"));
        }
        Ok(support)
    }
}

#[cfg(test)]
pub(super) fn compact_joint_branches(
    branches: &mut Vec<JointBranch>,
    maximum: usize,
) -> Result<()> {
    let mut measure = JointBranchMeasure::new(maximum);
    for branch in branches.drain(..) {
        measure.insert(branch)?;
    }
    *branches = measure.into_support();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn branch(theta: Vec<f64>) -> JointBranch {
        let theta = ThetaMeasure::new(theta).unwrap();
        let mut state = State {
            mode: 0,
            coordinates: vec![0.0; theta.masses.len()],
        };
        project_theta(&mut state, &theta).unwrap();
        JointBranch {
            mass: 0.5,
            theta,
            state,
            execution: Arc::new(JointExecutionContext {
                path_risk: None,
                pending: vec![PendingNotification {
                    event: 0,
                    phase: 1,
                    occurred_at: 1.0,
                    public_range: None,
                    public_received: false,
                    public_lost: false,
                    completion: None,
                    fills: vec![],
                }],
                order_keys: vec![],
                commands: vec![],
                command_effects: vec![],
                order_priority: vec![],
                next_priority: 0,
            }),
            accrued_wealth: -7.0,
            covariance: None,
            unnotified: vec![],
        }
    }

    #[test]
    fn proportional_histories_do_not_consume_capacity() {
        let mut measure = JointBranchMeasure::new(1);
        for i in (1..=2048).rev() {
            let s = f64::from(i);
            let mut b = branch(vec![3.0 * s, 5.0 * s, 0.0]);
            b.mass = 1.0 / 2048.0;
            b.pending[0].occurred_at = s;
            measure.insert(b).unwrap();
        }
        let branches = measure.into_support();
        assert_eq!(branches.len(), 1);
        let b = &branches[0];
        assert_eq!(b.mass, 1.0);
        assert_eq!(b.theta.masses, [3.0, 5.0, 0.0]);
        assert_eq!(b.pending[0].phase, 1);
        assert_eq!(b.pending[0].occurred_at, 1.0);
        assert_eq!(b.mass * b.accrued_wealth, -7.0);
    }

    #[test]
    fn shared_execution_context_preserves_distinct_physical_atoms() {
        let first = branch(vec![3.0, 5.0]);
        let mut second = first.clone();
        second.state.coordinates[1] = 1.0;
        second.pending[0].occurred_at = 2.0;

        let mut measure = JointBranchMeasure::new(2);
        measure.insert(first).unwrap();
        measure.insert(second).unwrap();
        assert_eq!(measure.contexts.len(), 1);
        let atoms = measure.into_support();
        assert_eq!(atoms.len(), 2);
        assert_eq!(atoms[0].state.coordinates[1], 0.0);
        assert_eq!(atoms[0].pending[0].occurred_at, 1.0);
        assert_eq!(atoms[1].state.coordinates[1], 1.0);
        assert_eq!(atoms[1].pending[0].occurred_at, 2.0);
    }

    #[test]
    fn equal_rounded_probabilities_do_not_equate_exact_risk_guards() {
        let tiny = f64::from_bits(1);
        let a = branch(vec![2.0, 3.0 * tiny]);
        let b = branch(vec![2.0, 4.0 * tiny]);
        assert_eq!(
            a.theta.probabilities().unwrap(),
            b.theta.probabilities().unwrap()
        );
        assert_eq!(
            a.theta
                .compare_expectation(&[0.0, 2.0], 3.0 * tiny)
                .unwrap(),
            Ordering::Less
        );
        assert_eq!(
            b.theta
                .compare_expectation(&[0.0, 2.0], 3.0 * tiny)
                .unwrap(),
            Ordering::Greater
        );
        let mut measure = JointBranchMeasure::new(1);
        measure.insert(a).unwrap();
        assert!(qvi::compute_deadline(&measure.insert(b).unwrap_err()));
        assert_eq!(measure.into_support()[0].mass, 0.5);
    }

    #[test]
    fn dyadic_rays_preserve_subnormals_and_structural_zeros() {
        let tiny = f64::from_bits(1);
        let mut a = Vec::new();
        let mut b = Vec::new();
        theta_ray(&[tiny, 0.0, 2.0 * tiny], &mut a).unwrap();
        theta_ray(&[3.0, 0.0, 6.0], &mut b).unwrap();
        assert_eq!(a, b);
        theta_ray(&[3.0, tiny, 6.0], &mut b).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn distinct_physical_and_delivery_states_fail_closed_at_original_cap() {
        let a = branch(vec![3.0, 5.0]);
        let mut measure = JointBranchMeasure::new(1);
        measure.insert(a.clone()).unwrap();
        let mut candidates = Vec::new();
        for change in [
            |x: &mut JointBranch| x.pending[0].phase += 1,
            |x: &mut JointBranch| x.pending[0].public_range = Some((11, 12)),
            |x: &mut JointBranch| x.accrued_wealth = x.accrued_wealth.next_up(),
            |x: &mut JointBranch| x.state.coordinates[1] = -0.0,
            |x: &mut JointBranch| x.next_priority += 1,
        ] {
            let mut b = a.clone();
            change(&mut b);
            candidates.push(b);
        }
        for b in candidates {
            let error = measure.insert(b).unwrap_err();
            assert!(qvi::compute_deadline(&error));
            assert!(error.contains("distinct posterior branches 2 exceed limit 1"));
        }
        measure.insert(a).unwrap();
        assert_eq!(measure.into_support()[0].mass, 1.0);
    }
}
