//! Materialize the economic and Hawkes rows of one execution state.
//! Destination inventories are supplied by the caller's execution catalog.
use super::{
    JointWealthAttachment, MemoryAttachment, ModeSpec, contract_fills,
};
use crate::joint::{
    belief_qvi::{self, Affine, FlowSpec, MarkedObservation, Mode},
    qvi_runtime::Feature,
};
use crate::{Result, contracts::Contract};

impl ModeSpec {
    pub(in crate::joint) fn materialize(&self) -> Mode {
        self.clone().into_mode()
    }

    pub(in crate::joint) fn into_mode(self) -> Mode {
        Mode {
            resource_rank: self.resource_rank,
            interventions: self.interventions,
            terminal: self.terminal,
            resolved_boundary: self.resolved_boundary,
            flows: self.flows,
        }
    }
}

#[derive(Default)]
pub(in crate::joint) struct Attachments<'a> {
    pub wealth: Vec<(&'a JointWealthAttachment, Option<f64>)>,
    pub memory: Vec<&'a MemoryAttachment>,
}

pub(in crate::joint) struct Compiler<'a> {
    pub dimension: usize,
    pub hidden_states: usize,
    pub features: &'a [Feature],
}

fn flow_mut<'a>(mode: &'a mut Mode, id: &str) -> Result<&'a mut FlowSpec> {
    mode.flows
        .iter_mut()
        .find(|flow| flow.id == id)
        .ok_or_else(|| "compiler attachment names an absent flow".into())
}

fn mark_mut<'a>(flow: &'a mut FlowSpec, label: &str) -> Result<&'a mut MarkedObservation> {
    let marks = match &mut flow.scheduled {
        Some(batch) => &mut batch.observations,
        None => &mut flow.observations,
    };
    marks
        .iter_mut()
        .find(|mark| mark.label == label)
        .ok_or_else(|| "compiler attachment names an absent mark".into())
}

impl Compiler<'_> {
    pub(in crate::joint) fn compile(
        &self,
        mode: &mut Mode,
        contract: Option<&Contract>,
        fees: Option<&crate::contracts::FeeSchedule>,
        rows: Attachments<'_>,
        inventory: impl Fn(usize) -> Result<i64>,
    ) -> Result<()> {
        for (attachment, displacement) in rows.wealth {
            let contract = contract.ok_or("local economics requires explicit contract units")?;
            self.attach_wealth(mode, contract, fees, attachment, displacement, &inventory)?;
        }
        for attachment in rows.memory {
            attach_memory(mode, attachment)?;
        }
        Ok(())
    }

    /// Compile the physical path's rate and self-financing payoff together.
    fn attach_wealth(
        &self,
        mode: &mut Mode,
        contract: &Contract,
        fees: Option<&crate::contracts::FeeSchedule>,
        attachment: &JointWealthAttachment,
        displacement: Option<f64>,
        inventory: impl Fn(usize) -> Result<i64>,
    ) -> Result<()> {
        let tick_lot = contract.notional(contract.units().tick, contract.units().lot)? as f64
            / 10_f64.powi(i32::from(contract.money_decimals));
        if attachment.wealth.tick_lot_value != tick_lot {
            return Err("local economics multiplier or money units mismatch".into());
        }
        if attachment.paths.is_empty() {
            return Err("empty local economics attachment".into());
        }
        let axis = attachment.wealth.mark_axis;
        if axis < self.hidden_states - 1
            || !matches!(
                self.features.get(axis - (self.hidden_states - 1)),
                Some(Feature::MarkPrice)
            )
        {
            return Err(
                "self-financing mark axis must bind authoritative official mark evidence".into(),
            );
        }
        let mark = mark_mut(flow_mut(mode, &attachment.flow)?, &attachment.label)?;
        let mut mark_after = Affine {
            intercept: *mark
                .reset
                .shift
                .get(axis)
                .ok_or("official mark reset missing")?,
            coefficients: vec![0.0; self.dimension],
            nonlinear: vec![],
        };
        mark_after.coefficients[axis] = *mark
            .reset
            .scale
            .get(axis)
            .ok_or("official mark scaling missing")?;
        if !mark.reset.couplings.is_empty() {
            let row = mark
                .reset
                .couplings
                .get(axis)
                .ok_or("official mark reset coupling row missing")?;
            if row.len() != self.dimension {
                return Err("official mark reset coupling dimension mismatch".into());
            }
            for (v, a) in mark_after.coefficients.iter_mut().zip(row) {
                *v += a;
            }
        }
        if let Some(factor) = displacement {
            mark_after.intercept *= factor;
            for coefficient in &mut mark_after.coefficients {
                *coefficient *= factor;
            }
        }
        let zero = |f: &Affine| {
            f.intercept == 0.0 && f.coefficients.iter().all(|v| *v == 0.0) && f.nonlinear.is_empty()
        };
        if mark
            .kernel
            .iter()
            .flatten()
            .chain(mark.wealth.iter().flatten())
            .any(|f| !zero(f))
        {
            return Err("joint physical transition defined twice".into());
        }
        let inventory = (inventory(attachment.mode)?, inventory(mark.reset.mode)?);
        for path in &attachment.paths {
            let fills = contract_fills(fees, &path.fills)?;
            let reward = attachment.wealth.transition_at_inventory(
                self.dimension,
                inventory,
                &mark_after,
                &fills,
                &path.settled_cash,
            )?;
            let rate = mark
                .kernel
                .get_mut(path.source)
                .and_then(|r| r.get_mut(path.destination))
                .ok_or("local path source/destination outside joint schema")?;
            let wealth = mark
                .wealth
                .get_mut(path.source)
                .and_then(|r| r.get_mut(path.destination))
                .ok_or("local reward source/destination outside joint schema")?;
            belief_qvi::combine_transition(rate, wealth, path.weight.clone(), reward)?;
        }
        Ok(())
    }


}

fn attach_memory(mode: &mut Mode, attachment: &MemoryAttachment) -> Result<()> {
    belief_qvi::attach_hawkes_memory(
        flow_mut(mode, &attachment.flow)?,
        &attachment.parameters,
        &attachment.axes,
        &attachment.received_marks,
    )
}
