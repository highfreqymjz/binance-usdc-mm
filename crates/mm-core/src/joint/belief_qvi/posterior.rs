//! Bounded sparse accumulation of the existing joint kernel's target states.
//! This is an exact real-measure quotient, not a distance or a tail cutoff.
use super::*;
use std::collections::BTreeMap;

// Atom iteration and the representative of proportional theta measures affect
// numerical replay and persisted value artifacts, even with no wire change.
pub(super) const KEY_VERSION: &str = "joint-posterior-key-v1";

#[derive(Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalKey {
    mode: usize,
    coordinates: Vec<u64>,
    theta: Vec<(u64, i32)>,
    wealth: u64,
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
}
impl JointBranchMeasure {
    pub(super) fn new(maximum: usize) -> Self {
        Self {
            contexts: BTreeMap::new(),
            context_key: Vec::new(),
            physical_key: PhysicalKey::default(),
            len: 0,
            maximum,
        }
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
            let next_correction = *correction + lost;
            if !next_correction.is_finite() || !(mass + next_correction).is_finite() {
                return Err("joint branch mass overflow".into());
            }
            existing.mass = mass;
            *correction = next_correction;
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
            return Err(format!(
                "{}: belief_qvi:{}: distinct posterior branches {} exceed limit {}",
                qvi::COMPUTE_DEADLINE,
                line!(),
                self.len.saturating_add(1),
                self.maximum,
            )
            .into());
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
