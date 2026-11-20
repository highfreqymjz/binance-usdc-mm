//! Bounded sparse accumulation of the existing joint kernel's target states.
//! Only equivalent atoms coalesce. Bounded projection accounts for omitted mass separately.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

// Atom iteration and the representative of proportional theta measures affect
// numerical replay and persisted value artifacts, even with no wire change.
pub(super) const KEY_VERSION: &str = "joint-posterior-key-v7-pgf-derivative-products-cme";

#[derive(Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalKey {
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
    path_risk: Option<crate::risk::PathRiskState>,
    pending: Vec<PendingNotification>,
    order_keys: Vec<Option<JointOrderBinding>>,
    commands: Vec<JointCommandBinding>,
    command_effects: Vec<CommandEffect>,
    order_priority: Vec<Option<u64>>,
    next_priority: u64,
}

struct PhysicalAtom {
    mass: f64,
    theta: ThetaMeasure,
    state: State,
    occurrence_times: Vec<f64>,
    accrued_wealth: f64,
    wealth_is_mean: bool,
    accrued_wealth_bounds: Interval,
    reward_moment: f64,
    reward_correction: f64,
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

pub(super) struct JointBranchMeasure {
    contexts: BTreeMap<Vec<u8>, ConditionalGroup>,
    context_key: Vec<u8>,
    physical_key: PhysicalKey,
    len: usize,
    maximum: usize,
    projection: Option<ProjectionAccumulator>,
    stage: Option<(&'static str, f64)>,
}
struct ProjectionAccumulator {
    escaped: Interval,
}
impl JointBranchMeasure {
    pub(super) fn new(maximum: usize) -> Self {
        Self {
            contexts: BTreeMap::new(),
            context_key: Vec::new(),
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
        });
        self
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
            wealth_is_mean: _,
            accrued_wealth_bounds: _,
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
        // Point conditional laws admit additive reward moments. Preserve
        // historical wealth on Gaussian cells and on every path-risk stratum.
        let additive = covariance.is_none()
            && path_risk.is_none()
            && theta.masses.iter().filter(|mass| **mass > 0.0).count() == 1;
        self.physical_key.wealth = (!additive).then(|| accrued_wealth.to_bits());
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

        if let Some(group) = self.contexts.get_mut(&self.context_key) {
            // The key is lossless on validated path resources. JSON maps
            // nonfinite numbers to null; fail closed on any invalid collision
            // instead of merging it with a different or absent risk resource.
            if group.execution.path_risk != branch.path_risk {
                return Err("ambiguous path risk identity in posterior key".into());
            }
            if let Some((existing, correction)) = group.atoms.get_mut(&self.physical_key) {
                let old_mass = existing.mass + *correction;
                let incoming_reward = branch.mass * branch.accrued_wealth;
                if !incoming_reward.is_finite()
                    || branch.mass != 0.0 && branch.accrued_wealth != 0.0 && incoming_reward == 0.0
                {
                    return Err("additive reward moment outside numeric support".into());
                }
                let total_reward = existing.reward_moment + incoming_reward;
                let reward_lost = if existing.reward_moment.abs() >= incoming_reward.abs() {
                    (existing.reward_moment - total_reward) + incoming_reward
                } else {
                    (incoming_reward - total_reward) + existing.reward_moment
                };
                let reward_correction = existing.reward_correction + reward_lost;
                let total_mass = old_mass + branch.mass;
                let reward_mean = if existing.accrued_wealth == branch.accrued_wealth {
                    existing.accrued_wealth
                } else {
                    (total_reward + reward_correction) / total_mass
                };
                if !total_reward.is_finite()
                    || !reward_correction.is_finite()
                    || !reward_mean.is_finite()
                {
                    return Err("additive reward moment overflow".into());
                }
                let old_weight =
                    Interval::point(existing.mass).add(Interval::point(*correction))?;
                let incoming_weight = Interval::point(branch.mass);
                let reward_bounds = old_weight
                    .mul(existing.accrued_wealth_bounds)?
                    .add(incoming_weight.mul(branch.accrued_wealth_bounds)?)?
                    .div_positive(old_weight.add(incoming_weight)?)?;
                let wealth_is_mean = existing.wealth_is_mean
                    || branch.wealth_is_mean
                    || existing.accrued_wealth != branch.accrued_wealth;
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
                existing.accrued_wealth = reward_mean;
                existing.wealth_is_mean = wealth_is_mean;
                existing.accrued_wealth_bounds = Interval {
                    lower: reward_bounds.lower.min(reward_mean),
                    upper: reward_bounds.upper.max(reward_mean),
                };
                if self.projection.is_some() {
                    // The retained mass is a submeasure. Use the same
                    // conditional reward mean for its represented part.
                    existing.reward_moment = existing.mass * reward_mean;
                    existing.reward_correction = 0.0;
                } else {
                    existing.reward_moment = total_reward;
                    existing.reward_correction = reward_correction;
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
        let reward_moment = branch.mass * branch.accrued_wealth;
        if !reward_moment.is_finite() || branch.accrued_wealth != 0.0 && reward_moment == 0.0 {
            return Err("additive reward moment outside numeric support".into());
        }
        let atom = PhysicalAtom {
            mass: branch.mass,
            theta: branch.theta,
            state: branch.state,
            occurrence_times: branch.pending.iter().map(|p| p.occurred_at).collect(),
            accrued_wealth: branch.accrued_wealth,
            wealth_is_mean: branch.wealth_is_mean,
            accrued_wealth_bounds: branch.accrued_wealth_bounds,
            reward_moment,
            reward_correction: 0.0,
            covariance: branch.covariance,
            unnotified: branch.unnotified,
        };
        let group = self
            .contexts
            .entry(self.context_key.clone())
            .or_insert_with(|| ConditionalGroup {
                execution: ExecutionContext {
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
        JointBelief { blocks }
    }
}

pub(super) fn compact_joint_branches(branches: &mut JointBelief, maximum: usize) -> Result<()> {
    let mut measure = JointBranchMeasure::new(maximum);
    for branch in std::mem::take(branches) {
        measure.insert(branch)?;
    }
    *branches = measure.into_belief();
    Ok(())
}
