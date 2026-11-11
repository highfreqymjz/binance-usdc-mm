//! Compile an observed-mark/local-execution law and its continuation artifact.
//! No full-market latent event or L3 queue reconstruction is accepted here.
use super::{
    belief_qvi::{self, Affine, FlowSpec, Mode, Model, RiskBudget},
    controller::Identity,
    hawkes::{Mark, Parameters},
    qvi, qvi_runtime, value_cache,
};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Each row describes local queue/execution uncertainty conditional on one
/// received joint mark. Wealth belongs to the same row; no independent fill or
/// price predictor is attached after compilation.
pub type Flow = FlowSpec;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeSpec {
    pub resource_rank: u64,
    pub flows: Vec<Flow>,
    pub interventions: Vec<belief_qvi::InterventionSpec>,
    pub terminal: Vec<Affine>,
    pub resolved_boundary: Option<Vec<Affine>>,
}
/// Distinct physical local execution paths that emit the SAME observed label.
/// Their rates and cash/position effects are compiled together, never fitted as
/// independent fill and price returns.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPath {
    pub source: usize,
    pub destination: usize,
    pub weight: Affine,
    pub fills: Vec<super::wealth::FillLeg>,
    pub settled_cash: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointWealthAttachment {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub wealth: super::wealth::LinearWealth,
    pub paths: Vec<LocalPath>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryAttachment {
    pub mode: usize,
    pub flow: String,
    pub parameters: Parameters,
    pub axes: Vec<Vec<usize>>,
    pub received_marks: Vec<(String, usize, Mark)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    pub identity: Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::contracts::Contract>,
    pub feature_version: String,
    pub observation_version: String,
    pub calibration_version: String,
    pub dimension: usize,
    pub hidden_states: usize,
    pub modes: Vec<ModeSpec>,
    pub risk_budgets: Vec<RiskBudget>,
    pub memory: Vec<MemoryAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joint_wealth: Vec<JointWealthAttachment>,
    pub domain: qvi::Domain,
    pub numerical: qvi::Options,
    pub refinement: Option<qvi::Refinement>,
    pub binding: qvi_runtime::Binding,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Compiled {
    pub program_hash: String,
    pub artifact: qvi_runtime::Artifact,
    pub refinement: Option<RefinementReport>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementReport {
    pub rounds: usize,
    pub last_grid_change: Option<f64>,
    pub stabilized: bool,
}
fn flow_mut<'a>(model: &'a mut Model, mode: usize, id: &str) -> Result<&'a mut FlowSpec> {
    model
        .modes
        .get_mut(mode)
        .and_then(|m| m.flows.iter_mut().find(|f| f.id == id))
        .ok_or_else(|| "compiler attachment names an absent mode/flow".into())
}
impl Program {
    pub fn model(&self) -> Result<Model> {
        self.identity.validate()?;
        if self.hidden_states == 0 || self.dimension < self.hidden_states - 1 {
            return Err("invalid joint compiler dimensions".into());
        }
        if let Some(contract) = &self.contract {
            contract.validate()?;
            if !contract.identity.same_market_rules(&self.identity) {
                return Err("local model contract identity mismatch".into());
            }
        }
        let mut model = Model {
            execution_hash: self
                .execution
                .as_ref()
                .map(super::controller::fingerprint)
                .transpose()?,
            identity: self.identity.clone(),
            feature_version: self.feature_version.clone(),
            observation_version: self.observation_version.clone(),
            calibration_version: self.calibration_version.clone(),
            dimension: self.dimension,
            hidden_states: self.hidden_states,
            risk_budgets: self.risk_budgets.clone(),
            modes: self
                .modes
                .iter()
                .map(|mode| Mode {
                    resource_rank: mode.resource_rank,
                    interventions: mode.interventions.clone(),
                    terminal: mode.terminal.clone(),
                    resolved_boundary: mode.resolved_boundary.clone(),
                    flows: mode.flows.clone(),
                })
                .collect(),
        };
        let mut economic_labels = std::collections::BTreeSet::new();
        for attachment in &self.joint_wealth {
            let contract = self
                .contract
                .as_ref()
                .ok_or("local economics requires explicit contract units")?;
            let tick_lot = contract.notional(contract.units().tick, contract.units().lot)? as f64
                / 10_f64.powi(i32::from(contract.money_decimals));
            if attachment.wealth.tick_lot_value != tick_lot {
                return Err("local economics multiplier or money units mismatch".into());
            }
            if attachment.paths.is_empty()
                || !economic_labels.insert((attachment.mode, &attachment.flow, &attachment.label))
            {
                return Err("empty or duplicate local economics attachment".into());
            }
            let axis = attachment.wealth.mark_axis;
            if axis < self.hidden_states - 1
                || !matches!(
                    self.binding.features.get(axis - (self.hidden_states - 1)),
                    Some(qvi_runtime::Feature::MarkPrice)
                )
            {
                return Err(
                    "self-financing mark axis must bind authoritative official mark evidence"
                        .into(),
                );
            }
            let flow = flow_mut(&mut model, attachment.mode, &attachment.flow)?;
            let observations = if let Some(batch) = &mut flow.scheduled {
                &mut batch.observations
            } else {
                &mut flow.observations
            };
            let mark = observations
                .iter_mut()
                .find(|m| m.label == attachment.label)
                .ok_or("local economics label missing")?;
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
            let zero = |f: &Affine| {
                f.intercept == 0.0
                    && f.coefficients.iter().all(|v| *v == 0.0)
                    && f.nonlinear.is_empty()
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
            for path in &attachment.paths {
                let reward = attachment.wealth.transition_affine(
                    self.dimension,
                    (attachment.mode, path.source),
                    (mark.reset.mode, path.destination),
                    &mark_after,
                    &path.fills,
                    path.settled_cash,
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
        }
        for attachment in &self.memory {
            belief_qvi::attach_hawkes_memory(
                flow_mut(&mut model, attachment.mode, &attachment.flow)?,
                &attachment.parameters,
                &attachment.axes,
                &attachment.received_marks,
            )?;
        }
        model.validate()?;
        Ok(model)
    }
    pub fn compile(&self) -> Result<Compiled> {
        if let Some(execution) = &self.execution {
            execution.validate(self)?;
        }
        let model = self.model()?;
        if self.domain.axes.len() != self.dimension
            || self.domain.modes != model.modes.len()
            || self.domain.simplex_prefix != self.hidden_states - 1
        {
            return Err("compiler mesh dimension mismatch".into());
        }
        let (value, refinement) = if let Some(options) = &self.refinement {
            let result = qvi::solve_adaptive(&model, &self.domain, &self.numerical, options)?;
            let report = RefinementReport {
                rounds: result.rounds,
                last_grid_change: result.last_grid_change,
                stabilized: result.stabilized,
            };
            (result.value, Some(report))
        } else {
            (qvi::solve(&model, &self.domain, &self.numerical)?, None)
        };
        let cache_capacity = value.domain.size().unwrap_or(1).clamp(100, 10_000);
        let artifact = qvi_runtime::Artifact {
            execution: self.execution.clone(),
            contract_hash: self
                .contract
                .as_ref()
                .map(super::controller::fingerprint)
                .transpose()?,
            model,
            value,
            binding: self.binding.clone(),
            expires_ns: self.expires_ns,
            maximum_review_seconds: self.maximum_review_seconds,
            value_cache: Some(value_cache::ValueCache::new(cache_capacity)?),
        };
        artifact.validate()?;
        Ok(Compiled {
            program_hash: super::controller::fingerprint(self)?,
            artifact,
            refinement,
        })
    }
}
