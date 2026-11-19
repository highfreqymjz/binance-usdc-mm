//! Bounded sparse accumulation of the existing joint kernel's target states.
//! Exact key coalescence with a separate, conditional moment projection at capacity.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

// Atom iteration and the representative of proportional theta measures affect
// numerical replay and persisted value artifacts, even with no wire change.
pub(super) const KEY_VERSION: &str = "joint-posterior-key-v3-public-counts";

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

/// Borrow the ordered execution/risk context, excluding only diagnostics.
/// The context is interned within a measure, so distinct physical atoms with
/// the same pending/order/risk context share its key allocation. The emitted
/// posterior still owns its original branch data and has the same wire schema.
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

pub(super) struct JointBranchMeasure {
    contexts: BTreeMap<Vec<u8>, BTreeMap<PhysicalKey, (JointBranch, f64)>>,
    context_key: Vec<u8>,
    physical_key: PhysicalKey,
    len: usize,
    maximum: usize,
    projection: Option<ProjectionAccumulator>,
    stage: Option<(&'static str, f64)>,
    /// Coordinates a moment-preserving merge may average (`gaussian`).
    /// Empty: distinct branches are never merged.
    moment_axes: Vec<usize>,
}
struct ProjectionAccumulator {
    escaped: Interval,
    // Lower bound on the smallest represented weight currently retained.
    // Exact-key accumulation can only increase weights.
    floor: f64,
}
impl JointBranchMeasure {
    pub(super) fn new(maximum: usize) -> Self {
        Self::with_moment_axes(maximum, Vec::new())
    }
    pub(super) fn with_moment_axes(maximum: usize, moment_axes: Vec<usize>) -> Self {
        Self {
            contexts: BTreeMap::new(),
            context_key: Vec::new(),
            physical_key: PhysicalKey::default(),
            len: 0,
            maximum,
            projection: None,
            stage: None,
            moment_axes,
        }
    }

    pub(super) fn retain_bounded(mut self) -> Self {
        self.projection = Some(ProjectionAccumulator {
            escaped: Interval::point(0.0),
            floor: 0.0,
        });
        self.moment_axes.clear();
        self
    }

    pub(super) fn escaped(&self) -> Interval {
        self.projection.as_ref().map_or(Interval::point(0.0), |p| p.escaped)
    }

    pub(super) fn is_bounded(&self) -> bool {
        self.projection.is_some()
    }

    pub(super) fn escape(&mut self, mass: Interval) -> Result<()> {
        let projection = self.projection.as_mut().ok_or_else(|| {
            format!("{}: joint row exceeds retained notification support", qvi::COMPUTE_DEADLINE)
        })?;
        projection.escaped = projection.escaped.add(mass)?;
        Ok(())
    }

    fn make_projection_room(&mut self, incoming: f64) -> Result<bool> {
        let projection = self.projection.as_mut().ok_or("missing support projection")?;
        if incoming > projection.floor {
            let (context, key, weight) = self.contexts.iter()
                .flat_map(|(context, group)| group.iter().map(move |(key, (atom, correction))| {
                    (context, key, atom.mass + correction)
                }))
                .min_by(|a, b| a.2.total_cmp(&b.2))
                .ok_or("zero retained atom capacity")?;
            projection.floor = weight;
            if incoming > weight {
                let context = context.clone();
                let key = key.clone();
                let group = self.contexts.get_mut(&context).ok_or("missing projection context")?;
                let (evicted, correction) = group.remove(&key).ok_or("missing evicted atom")?;
                projection.escaped = projection.escaped.add(
                    Interval::point(evicted.mass).add(Interval::point(correction))?,
                )?;
                if group.is_empty() {
                    self.contexts.remove(&context);
                }
                self.len -= 1;
                return Ok(true);
            }
        }
        projection.escaped = projection.escaped.add(Interval::point(incoming))?;
        Ok(false)
    }

    pub(super) fn at_stage(mut self, stage: &'static str, time: f64) -> Self {
        self.stage = Some((stage, time));
        self
    }

    /// Summarize the support reached at the first rejected insertion. The
    /// marginals overlap and cannot identify an unenumerated remainder.
    #[cold]
    fn capacity_error(&self, incoming: &JointBranch, projection_attempted: bool) -> String {
        let mut modes = BTreeSet::new();
        let mut coordinates = BTreeSet::new();
        let mut thetas = BTreeSet::new();
        let mut covariances = BTreeSet::new();
        let mut wealth = BTreeSet::new();
        let mut public_measures = BTreeSet::new();
        let mut pending_max = 0;
        let mut public_labels: BTreeMap<&str, (usize, u32)> = BTreeMap::new();
        let has_context = self.contexts.contains_key(&self.context_key);
        let entries = self
            .contexts
            .values()
            .flat_map(|group| group.iter().map(|(key, (branch, _))| (key, branch)));
        for (key, branch) in entries.chain(std::iter::once((&self.physical_key, incoming))) {
            modes.insert(key.mode);
            coordinates.insert(key.coordinates.as_slice());
            thetas.insert(key.theta.as_slice());
            covariances.insert(key.covariance.as_slice());
            wealth.insert(key.wealth);
            public_measures.insert(key.unnotified.as_slice());
            pending_max = pending_max.max(branch.pending.len());
            for item in &branch.unnotified {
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
            "{}: {stage} distinct posterior branches {} exceed limit {} ctx={contexts} x={} pub={} theta={} cov={} mode={} wealth={} pending_max={pending_max} projected={projection_attempted} labels={}",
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

    /// At capacity: replace the branches that share one discrete context
    /// (pending notifications, orders, commands, mode, theta ray, path-risk
    /// absence and every non-moment coordinate) by one branch with their
    /// total mass, mass-weighted mean and wealth, and the covariance
    /// Σ wᵢ (Pᵢ + (xᵢ − m)(xᵢ − m)ᵀ). No mass and no pending event is
    /// dropped; the first two moments of the group are exact. The shape of
    /// the mixture inside a context is projected on those moments, and the
    /// correlation of wealth with the averaged coordinates is not kept.
    fn collapse(&mut self) -> Result<bool> {
        let before = self.len;
        let axes = std::mem::take(&mut self.moment_axes);
        let mut parts: BTreeMap<(Vec<u8>, usize, Vec<(u64, i32)>, Vec<u64>), Vec<JointBranch>> =
            BTreeMap::new();
        let mut single = Vec::new();
        for (context, group) in std::mem::take(&mut self.contexts) {
            for (key, (mut branch, correction)) in group {
                // Fold the compensated low-order mass in, as `into_branches`.
                branch.mass += correction;
                if branch.path_risk.is_some() || !branch.unnotified.is_empty() {
                    single.push(branch);
                    continue;
                }
                let fixed = key
                    .coordinates
                    .iter()
                    .enumerate()
                    .filter(|(axis, _)| !axes.contains(axis))
                    .map(|(_, bits)| *bits)
                    .collect();
                parts
                    .entry((context.clone(), key.mode, key.theta, fixed))
                    .or_default()
                    .push(branch);
            }
        }
        let mut rebuilt = Self::new(usize::MAX);
        for branch in single {
            rebuilt.insert(branch)?;
        }
        for (_, mut members) in parts {
            if members.len() == 1 {
                rebuilt.insert(members.pop().ok_or("empty posterior part")?)?;
                continue;
            }
            let total: f64 = members.iter().map(|b| b.mass).sum();
            if !total.is_finite() || total <= 0.0 {
                return Err("invalid posterior part mass".into());
            }
            let mut union: Vec<usize> = members
                .iter()
                .flat_map(|b| b.covariance.iter().flat_map(|c| c.axes.iter().copied()))
                .collect();
            for axis in &axes {
                let first = members[0].state.coordinates[*axis];
                if members.iter().any(|b| b.state.coordinates[*axis] != first) {
                    union.push(*axis);
                }
            }
            union.sort_unstable();
            union.dedup();
            let k = union.len();
            let mut mean = vec![0.0; k];
            let mut wealth = 0.0;
            for b in &members {
                let w = b.mass / total;
                for (i, axis) in union.iter().enumerate() {
                    mean[i] += w * b.state.coordinates[*axis];
                }
                wealth += w * b.accrued_wealth;
            }
            let mut values = vec![0.0; k * k];
            for b in &members {
                let w = b.mass / total;
                let own = b.covariance.as_ref().map(|c| c.on(&union));
                for i in 0..k {
                    let di = b.state.coordinates[union[i]] - mean[i];
                    for j in 0..k {
                        let dj = b.state.coordinates[union[j]] - mean[j];
                        values[i * k + j] +=
                            w * (own.as_ref().map_or(0.0, |p| p[i * k + j]) + di * dj);
                    }
                }
            }
            let heaviest = members
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.mass.total_cmp(&b.1.mass))
                .map(|(i, _)| i)
                .ok_or("empty posterior part")?;
            let mut merged = members.swap_remove(heaviest);
            for other in &members {
                for (old, new) in merged.pending.iter_mut().zip(&other.pending) {
                    if new.occurred_at.total_cmp(&old.occurred_at).is_lt() {
                        old.occurred_at = new.occurred_at;
                    }
                }
            }
            merged.mass = total;
            merged.accrued_wealth = wealth;
            for (i, axis) in union.iter().enumerate() {
                merged.state.coordinates[*axis] = mean[i];
            }
            merged.covariance = BranchCovariance::finish(union, values)?;
            rebuilt.insert(merged)?;
        }
        self.contexts = rebuilt.contexts;
        self.len = rebuilt.len;
        self.moment_axes = axes;
        Ok(self.len < before)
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
        branch.pending.retain(pending_notification_unresolved);
        if branch.pending.iter().any(|p| !p.occurred_at.is_finite()) {
            return Err("nonfinite pending occurrence time in posterior key".into());
        }

        let JointBranch {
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
            covariance,
            unnotified,
        } = &branch;
        if !accrued_wealth.is_finite() || coordinates.iter().any(|x| !x.is_finite()) {
            return Err("nonfinite physical coordinate or wealth in posterior key".into());
        }
        self.physical_key.mode = *mode;
        self.physical_key.coordinates.clear();
        self.physical_key
            .coordinates
            .extend(coordinates.iter().map(|x| x.to_bits()));
        theta_ray(&theta.masses, &mut self.physical_key.theta)?;
        self.physical_key.wealth = accrued_wealth.to_bits();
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
        self.context_key.clear();
        serde_json::to_writer(
            &mut self.context_key,
            &ExecutionKey {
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

        if let Some((existing, correction)) = self
            .contexts
            .get_mut(&self.context_key)
            .and_then(|group| group.get_mut(&self.physical_key))
        {
            // The key is lossless on validated path resources. JSON maps
            // nonfinite numbers to null; fail closed on any invalid collision
            // instead of merging it with a different or absent risk resource.
            if existing.path_risk != branch.path_risk {
                return Err("ambiguous path risk identity in posterior key".into());
            }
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
                    (lower, Interval::point(mass - lower).add(Interval::point(lost))?)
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
            for (old, new) in existing.pending.iter_mut().zip(branch.pending) {
                if new.occurred_at.total_cmp(&old.occurred_at).is_lt() {
                    old.occurred_at = new.occurred_at;
                }
            }
            return Ok(());
        }
        if self.len == self.maximum {
            if self.projection.is_some() {
                if !self.make_projection_room(branch.mass)? {
                    return Ok(());
                }
            } else {
                let projection_attempted = !self.moment_axes.is_empty();
                if projection_attempted && self.collapse()? {
                    return self.insert(branch);
                }
                return Err(self.capacity_error(&branch, projection_attempted));
            }
        }
        let group = if let Some(group) = self.contexts.get_mut(&self.context_key) {
            group
        } else {
            self.contexts.entry(self.context_key.clone()).or_default()
        };
        group.insert(self.physical_key.clone(), (branch, 0.0));
        self.len += 1;
        Ok(())
    }

    pub(super) fn into_branches(self) -> Vec<JointBranch> {
        let mut branches = Vec::with_capacity(self.len);
        for group in self.contexts.into_values() {
            branches.extend(group.into_values().map(|(mut branch, correction)| {
                branch.mass += correction;
                branch
            }));
        }
        branches
    }
}

pub(super) fn compact_joint_branches(
    branches: &mut Vec<JointBranch>,
    maximum: usize,
) -> Result<()> {
    let mut measure = JointBranchMeasure::new(maximum);
    for branch in branches.drain(..) {
        measure.insert(branch)?;
    }
    *branches = measure.into_branches();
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
            path_risk: None,
            state,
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
        let branches = measure.into_branches();
        assert_eq!(branches.len(), 1);
        let b = &branches[0];
        assert_eq!(b.mass, 1.0);
        assert_eq!(b.theta.masses, [3.0, 5.0, 0.0]);
        assert_eq!(b.pending[0].phase, 1);
        assert_eq!(b.pending[0].occurred_at, 1.0);
        assert_eq!(b.mass * b.accrued_wealth, -7.0);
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
        assert_eq!(measure.into_branches()[0].mass, 0.5);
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
        assert_eq!(measure.into_branches()[0].mass, 1.0);
    }
}
