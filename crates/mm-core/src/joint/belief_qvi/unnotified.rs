//! Exchangeable outstanding public receipts, conditional on a physical branch.
//! The generator adds a count after applying the physical mark. Each item in
//! phase p has the same transition and emission rates under the current theta.
//! Counts therefore suffice for these delivery clocks even with correlated
//! Hawkes arrivals. A mark carrying a private leg retains its own identity.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnnotifiedPublic {
    pub label: String,
    pub phase: usize,
    pub count: u32,
}

impl UnnotifiedPublic {
    fn key(&self) -> (&str, usize) {
        (&self.label, self.phase)
    }
    pub(super) fn rate(&self, per_item: f64) -> Result<f64> {
        positive_product(f64::from(self.count), per_item)
    }
}

impl JointBranch {
    pub(super) fn validate_unnotified(&self, law: &JointLaw) -> Result<()> {
        if self.unnotified.windows(2).any(|w| w[0].key() >= w[1].key()) {
            return Err("unordered outstanding public receipt counts".into());
        }
        if self.unnotified.is_empty() {
            return self.check_pending_capacity(law, 0);
        }
        let labels = law.cache.counted_labels.get_or_init(|| {
            law.events
                .iter()
                .filter(|binding| binding.fill_legs.is_empty() && binding.completion.is_none())
                .filter_map(|binding| binding.public_label.clone())
                .collect()
        });
        for group in &self.unnotified {
            if group.count == 0
                || group.phase >= law.delivery.hypotheses[0].initial.len()
                || !labels.contains(&group.label)
            {
                return Err("invalid outstanding public receipt group".into());
            }
        }
        self.check_pending_capacity(law, 0)
    }
    pub(super) fn check_pending_capacity(&self, law: &JointLaw, additional: usize) -> Result<()> {
        let initial = self
            .pending
            .len()
            .checked_add(additional)
            .ok_or(qvi::COMPUTE_DEADLINE)?;
        let total = self
            .unnotified
            .iter()
            .try_fold(initial, |acc, group| acc.checked_add(group.count as usize))
            .ok_or(qvi::COMPUTE_DEADLINE)?;
        if total > law.maximum_pending {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        Ok(())
    }
    pub(super) fn add_public(&mut self, label: &str, phase: usize) -> Result<()> {
        match self
            .unnotified
            .binary_search_by(|group| group.key().cmp(&(label, phase)))
        {
            Ok(at) => {
                let count = &mut self.unnotified[at].count;
                *count = count.checked_add(1).ok_or(qvi::COMPUTE_DEADLINE)?;
            }
            Err(at) => self.unnotified.insert(
                at,
                UnnotifiedPublic {
                    label: label.into(),
                    phase,
                    count: 1,
                },
            ),
        }
        Ok(())
    }
    fn take_public(&mut self, at: usize) -> Result<()> {
        let group = self
            .unnotified
            .get_mut(at)
            .ok_or("missing public receipt group")?;
        group.count = group
            .count
            .checked_sub(1)
            .ok_or("empty public receipt group")?;
        if group.count == 0 {
            self.unnotified.remove(at);
        }
        Ok(())
    }
    pub(super) fn public_clock_rate(&self, phases: &NotificationPhases) -> Result<f64> {
        let mut rate = 0.0;
        for group in &self.unnotified {
            rate += group.rate(phases.public_rates[group.phase])?;
            for (phase, per_item) in phases.transitions[group.phase].iter().enumerate() {
                if phase != group.phase {
                    rate += group.rate(*per_item)?;
                }
            }
        }
        nonnegative_joint(rate)
    }
    /// A covered interval kills mass on emission. For a source gap the same
    /// emission re-enters with one fewer outstanding message. Phase changes
    /// are silent under both observation regimes.
    pub(super) fn advance_public_clocks(
        &self,
        phases: &NotificationPhases,
        dt: f64,
        covered: bool,
        measure: &mut JointBranchMeasure,
    ) -> Result<()> {
        for (at, group) in self.unnotified.iter().enumerate() {
            let mut move_one = |phase: Option<usize>, per_item: f64| -> Result<()> {
                if per_item == 0.0 {
                    return Ok(());
                }
                let mut next = self.clone();
                next.mass =
                    positive_product(self.mass, positive_product(dt, group.rate(per_item)?)?)?;
                next.take_public(at)?;
                if let Some(phase) = phase {
                    next.add_public(&group.label, phase)?;
                }
                measure.insert(next)
            };
            for (phase, rate) in phases.transitions[group.phase].iter().enumerate() {
                if phase != group.phase {
                    move_one(Some(phase), *rate)?;
                }
            }
            if !covered {
                move_one(None, phases.public_rates[group.phase])?;
            }
        }
        Ok(())
    }
}

impl Model {
    /// First emission density by label and phase. The same disintegration
    /// drives actual receipt filtering and the predicted observable row.
    pub(super) fn counted_public_emissions(
        &self,
        law: &JointLaw,
        branch: &JointBranch,
        label: Option<&str>,
        mut emit: impl FnMut(&str, JointBranch) -> Result<()>,
    ) -> Result<()> {
        for (at, group) in branch.unnotified.iter().enumerate() {
            if label.is_some_and(|l| l != group.label) {
                continue;
            }
            let rates = law
                .delivery
                .hypotheses
                .iter()
                .map(|phases| group.rate(phases.public_rates[group.phase]))
                .collect::<Result<Vec<_>>>()?;
            if let Some(mut next) = self.joint_reweight(branch, &rates)? {
                next.take_public(at)?;
                emit(&group.label, next)?;
            }
        }
        Ok(())
    }
}
