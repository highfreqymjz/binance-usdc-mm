//! Branch-local physical resource accounting. Receipt conditioning only
//! transports this state; a delayed notification never books its fill twice.
use super::*;
use crate::risk::{PathInterval, PathRiskContract, PathRiskInitial, PathRiskState};

pub(super) fn initial(
    law: &JointLaw,
    value: Option<PathRiskInitial>,
) -> Result<Option<PathRiskState>> {
    match (&law.path_risk, value) {
        (None, None) => Ok(None),
        (Some(contract), Some(value)) => Ok(Some(PathRiskState::new(contract, value)?)),
        _ => Err("joint path risk contract and initial resources must both be supplied".into()),
    }
}

fn contract_state<'a>(
    law: &'a JointLaw,
    branch: &'a mut JointBranch,
) -> Result<Option<(&'a PathRiskContract, &'a mut PathRiskState)>> {
    match (&law.path_risk, &mut branch.path_risk) {
        (None, None) => Ok(None),
        (Some(contract), Some(state)) => Ok(Some((contract, state))),
        _ => Err("joint path risk contract and branch resources disagree".into()),
    }
}

pub(super) fn quantity(law: &JointLaw, mode: usize) -> Result<i64> {
    law.catalog
        .get(mode)
        .ok_or("joint risk physical mode absent")?
        .inventory_lots
        .checked_mul(law.lot_atoms)
        .ok_or_else(|| "joint risk physical quantity overflow".into())
}

impl JointBranch {
    pub(super) fn advance_path(
        &mut self,
        law: &JointLaw,
        end: f64,
        wealth_delta: f64,
    ) -> Result<()> {
        self.advance_path_interval(law, end, PathInterval::point(wealth_delta))
    }
    pub(super) fn advance_path_interval(
        &mut self,
        law: &JointLaw,
        end: f64,
        wealth_delta: PathInterval,
    ) -> Result<()> {
        if let Some((contract, state)) = contract_state(law, self)? {
            let mut next = state.clone();
            if end > next.at_seconds || wealth_delta != PathInterval::point(0.0) {
                next.mark_wealth_unknown();
            }
            next.advance_segment(contract, end, wealth_delta)?;
            *state = next;
        }
        Ok(())
    }
    pub(super) fn physical_path_jump(&mut self, law: &JointLaw, wealth_delta: f64) -> Result<()> {
        let mode = self.state.mode;
        if let Some((contract, state)) = contract_state(law, self)? {
            // This is the fallback for a reset without a physical enclosure,
            // not proof of a receipt-only transition. Even at unchanged
            // quantity and zero numerical wealth delta, the reset could move
            // the mark or change margin. Drop both anchors and latch Unknown
            // in the same transactional resource update.
            let mut next = state.clone();
            next.mark_wealth_unknown();
            next.apply_physical_jump(
                contract,
                quantity(law, mode)?,
                PathInterval::point(wealth_delta),
                None,
            )?;
            *state = next;
        }
        Ok(())
    }
    /// Transport a proved pre-jump tube through the actual affine reset and
    /// enclose its actual wealth expression. Slot/command projections that
    /// differ from this reset require a separate map and remain Unknown.
    pub(super) fn physical_path_reset(
        &mut self,
        law: &JointLaw,
        source: &JointBranch,
        reset: &Reset,
        wealth: &Affine,
        numerical_wealth: f64,
    ) -> Result<()> {
        use super::enclosure::FieldEnclosure;
        let Some(initial) = source.path_risk.as_ref() else {
            return self.physical_path_jump(law, numerical_wealth);
        };
        if initial.quantity_atoms != quantity(law, source.state.mode)? {
            return Err("physical reset source inventory disagrees with path resources".into());
        }
        let prefix = self.theta.probabilities()?.len() - 1;
        let dimension = source.state.coordinates.len();
        if prefix > dimension || self.state.coordinates.len() != dimension {
            return Err("physical reset tube dimension mismatch".into());
        }
        if !initial.has_physical_coordinate_support()
            || self.path_risk.as_ref() != Some(initial)
            || initial.physical_coordinate_tube.is_some()
                && initial
                    .physical_coordinate_reference
                    .as_ref()
                    .is_none_or(|reference| {
                        reference.len() != dimension
                            || reference[prefix..] != source.state.coordinates[prefix..]
                    })
        {
            return self.physical_path_jump(law, numerical_wealth);
        }
        let mut coordinates = initial.physical_coordinate_tube.clone().unwrap_or_else(|| {
            source
                .state
                .coordinates
                .iter()
                .copied()
                .map(PathInterval::point)
                .collect()
        });
        if coordinates.len() != dimension {
            return Err("physical reset tube dimension mismatch".into());
        }
        for axis in 0..prefix {
            coordinates[axis] = PathInterval::point(source.state.coordinates[axis]);
        }
        let FieldEnclosure::Known(wealth_delta) = wealth.enclose(&coordinates)? else {
            return self.physical_path_jump(law, numerical_wealth);
        };
        // joint_point selects the destination theta before applying Reset;
        // wealth is evaluated on the source theta, as in the joint operator.
        let mut point_source = source.state.clone();
        for axis in 0..prefix {
            coordinates[axis] = PathInterval::point(self.state.coordinates[axis]);
            point_source.coordinates[axis] = self.state.coordinates[axis];
        }
        let point_destination = reset.apply(&point_source)?;
        if point_destination.mode != self.state.mode
            || point_destination.coordinates[prefix..] != self.state.coordinates[prefix..]
        {
            return self.physical_path_jump(law, numerical_wealth);
        }
        let image = reset.enclose(&coordinates)?;
        let quantity = quantity(law, self.state.mode)?;
        let reference = self.state.coordinates.clone();
        if let Some((contract, state)) = contract_state(law, self)? {
            state.apply_physical_jump(contract, quantity, wealth_delta, None)?;
            state.physical_coordinate_tube = Some(image.coordinates);
            state.physical_coordinate_reference = Some(reference);
            state.physical_coordinate_tube_unknown = false;
        }
        Ok(())
    }
    pub(super) fn validate_path(&self, law: &JointLaw, time: f64) -> Result<()> {
        match (&law.path_risk, &self.path_risk) {
            (None, None) => Ok(()),
            (Some(contract), Some(state)) => {
                state.validate(contract)?;
                if state.at_seconds != time
                    || state.quantity_atoms != quantity(law, self.state.mode)?
                {
                    return Err("joint path risk clock or physical inventory disagrees".into());
                }
                Ok(())
            }
            _ => Err("joint path risk contract and branch resources disagree".into()),
        }
    }
}
