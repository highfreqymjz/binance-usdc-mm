//! Compile an observed-mark/local-execution law and its continuation artifact.
//! No full-market latent event or L3 queue reconstruction is accepted here.
use super::{
    belief_qvi::{self, Affine, FlowSpec, Model, RiskBudget},
    controller::Identity,
    qvi_runtime,
};
use crate::Result;
use serde::{Deserialize, Serialize};

pub(super) mod mode;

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
    /// Cash jump settled on this physical path. Funding uses the signed
    /// `-q*M*F` affine form when a settlement path is present.
    pub settled_cash: Affine,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointWealthAttachment {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    /// The execution catalog supplies the source and destination inventories.
    pub wealth: super::wealth::LinearWealth,
    pub paths: Vec<LocalPath>,
}
/// Official mark support declared by the release program.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeAccounting {
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// Fixed absolute origin for all numerical times in the compiled release.
    pub time_origin_ns: u64,
    pub joint: qvi_runtime::JointRuntime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    pub identity: Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::contracts::Contract>,
    /// Declared fee assumption of a no-account public Shadow
    /// (`Generator::declared_fee_schedule`): the model values fills at it
    /// only when `contract` has no account schedule. Not part of the
    /// contract or of `contract_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_fee_schedule: Option<crate::contracts::FeeSchedule>,
    pub feature_version: String,
    pub observation_version: String,
    pub calibration_version: String,
    pub dimension: usize,
    pub hidden_states: usize,
    /// Joint latent/parameter hypotheses represented by the posterior simplex.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<super::belief_qvi::HiddenHypothesis>,
    pub action_evidence_summaries: Vec<qvi_runtime::ActionEvidenceSummary>,
    pub modes: Vec<ModeSpec>,
    pub risk_budgets: Vec<RiskBudget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joint_wealth: Vec<JointWealthAttachment>,
    pub binding: qvi_runtime::Binding,
    /// The action every online candidate is paired against (see
    /// `qvi_runtime::Artifact::baseline_action`). Declared, never guessed.
    pub baseline_action: String,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_accounting: Option<EdgeAccounting>,
    /// The action domain the evidence supports (`qvi_runtime::
    /// ActionSupportManifest`), copied into the artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_support: Option<qvi_runtime::ActionSupportManifest>,
}
/// Fill legs with their proportional fee rate taken from the contract's fee
/// schedule (maker or taker by the leg's liquidity role). A leg that states
/// another rate, has no role, or books a negative fixed fee is refused, and
/// so is any fill without a fee schedule: the model's fees must be the
/// contract's. The schedule (with its version) is inside the contract
/// fingerprint, so the artifact identity changes with it.
/// Fill legs priced at the model's valuation fees (`Program::valuation_fees`).
fn contract_fills(
    fees: Option<&crate::contracts::FeeSchedule>,
    fills: &[super::wealth::FillLeg],
) -> Result<Vec<super::wealth::FillLeg>> {
    if fills.is_empty() {
        return Ok(Vec::new());
    }
    let schedule = fees.ok_or("model fills require an account fee schedule or a declared Shadow assumption")?;
    fills
        .iter()
        .map(|fill| {
            let millibp = match fill.liquidity {
                Some(super::wealth::Liquidity::Maker) => schedule.maker_fee_millibp,
                Some(super::wealth::Liquidity::Taker) => schedule.taker_fee_millibp,
                None => return Err("model fill leg lacks its liquidity role".into()),
            };
            let rate = millibp as f64 / crate::contracts::FEE_RATE_DENOMINATOR as f64;
            if fill
                .fee_rate
                .is_some_and(|r| r.is_nan() || (r - rate).abs() > 1e-15 * rate.abs().max(1e-6))
            {
                return Err("model fill fee rate differs from the contract fee schedule".into());
            }
            if !fill.fee.is_finite() || fill.fee < 0.0 {
                return Err("model fill books a negative or invalid fixed fee".into());
            }
            let mut fill = fill.clone();
            fill.fee_rate = Some(rate);
            Ok(fill)
        })
        .collect()
}

impl Program {
    /// Fees the model values fills and exits at: the contract's account
    /// schedule, or else the declared Shadow assumption, validated.
    pub fn valuation_fees(&self) -> Result<&crate::contracts::FeeSchedule> {
        let contract = self.contract.as_ref().ok_or("model fees require the contract")?;
        match (&contract.fee_schedule, &self.declared_fee_schedule) {
            (Some(account), None) => Ok(account),
            (None, Some(declared)) => {
                declared.validate()?;
                if declared.instrument != contract.identity.instrument
                    || declared.account != contract.identity.account
                {
                    return Err("declared Shadow fee assumption names another contract".into());
                }
                Ok(declared)
            }
            (Some(_), Some(_)) => Err("an account fee schedule leaves no room for a declared assumption".into()),
            (None, None) => Err("model fees need an account schedule or a declared Shadow assumption".into()),
        }
    }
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
        let compiler = mode::Compiler {
            dimension: self.dimension,
            hidden_states: self.hidden_states,
            features: &self.binding.features,
        };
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
            hypotheses: self.hypotheses.clone(),
            risk_budgets: self.risk_budgets.clone(),
            // From the feature types of the binding, not from the release.
            truncated_axes: qvi_runtime::truncated_axes(&self.binding, self.hidden_states),
            modes: self
                .modes
                .iter()
                .map(|spec| spec.materialize().into())
                .collect(),
        };
        let joint = &self.joint;
        let tick = self
            .contract
            .as_ref()
            .ok_or("joint model lacks actual price-unit contract")?
            .units()
            .tick;
        if !(1..=9_007_199_254_740_991).contains(&joint.price_atoms_per_tick)
            || joint.price_atoms_per_tick != tick
        {
            return Err("joint price atoms per tick differ from actual contract units".into());
        }
        let axes: Vec<_> = self
            .binding
            .features
            .iter()
            .enumerate()
            .filter_map(|(axis, feature)| {
                matches!(feature, qvi_runtime::Feature::MarkPrice)
                    .then_some(axis + self.hidden_states - 1)
            })
            .collect();
        match &joint.mark_wealth {
            Some(mark) => {
                mark.validate(&model)?;
                if axes != [mark.mark_axis] || mark.tick_lot_value != self.edge_tick_lot()? {
                    return Err("joint continuous wealth differs from official mark or actual contract units".into());
                }
                for attachment in &self.joint_wealth {
                    if attachment.wealth.mark_axis != mark.mark_axis
                        || attachment.wealth.tick_lot_value != mark.tick_lot_value
                    {
                        return Err(
                            "point and continuous physical inventory wealth contracts differ"
                                .into(),
                        );
                    }
                }
            }
            None if !axes.is_empty()
                || joint
                    .law
                    .catalog
                    .iter()
                    .any(|mode| mode.inventory_lots != 0) =>
            {
                return Err(
                    "joint mark/position support requires continuous mark wealth".into(),
                );
            }
            None => {}
        }
        let mut attachments = (0..model.modes.len())
            .map(|_| mode::Attachments::default())
            .collect::<Vec<_>>();
        let mut economic_labels = std::collections::BTreeSet::new();
        for attachment in &self.joint_wealth {
            let key = (
                attachment.mode,
                attachment.flow.as_str(),
                attachment.label.as_str(),
            );
            if !economic_labels.insert(key) {
                return Err("duplicate local economics attachment".into());
            }
            attachments
                .get_mut(attachment.mode)
                .ok_or("local economics mode absent")?
                .wealth
                .push(attachment);
        }
        drop(economic_labels);
        let inventory = |index| {
            joint.mark_wealth.as_ref()
                .and_then(|_| joint.law.catalog.get(index))
                .map(|state: &super::parametric::CatalogMode| state.inventory_lots)
                .ok_or_else(|| "local wealth path outside joint execution catalog".into())
        };
        let fees = self.valuation_fees().ok();
        for (mode, rows) in model.modes.iter_mut().zip(attachments) {
            compiler.compile(mode, self.contract.as_ref(), fees, rows, &inventory)?;
        }
        model.validate()?;
        Ok(model)
    }
    /// Money of one tick on one lot.
    fn edge_tick_lot(&self) -> Result<f64> {
        let contract = self
            .contract
            .as_ref()
            .ok_or("edge wealth requires the contract")?;
        Ok(
            contract.notional(contract.units().tick, contract.units().lot)? as f64
                / 10_f64.powi(i32::from(contract.money_decimals)),
        )
    }
    /// What a release that can add risk must carry (final design §4.2,
    /// §6.4, §9.4): an explicit joint b(Z,Theta) hypothesis set, structured
    /// execution modes, a fixed absolute terminal T (no rolling clock) whose
    /// value slice is the authorization expiry, and any released per-action
    /// own-order qualification covering the value window through T. The
    /// same check runs when the release is built and when a
    /// service installs it (`ModelRelease::admit`). Nothing to check for a
    /// release whose actions add no risk.
    pub fn check_risk_release(&self, artifact: &qvi_runtime::Artifact) -> Result<()> {
        if artifact.can_add_risk()? {
            if !artifact.model.joint_parameter_belief_ready() {
                return Err(
                    "risk-capable release requires an explicit joint b(Z,Theta) hypothesis set"
                        .into(),
                );
            }
            if !artifact
                .execution
                .as_ref()
                .and_then(|execution| execution.catalog.as_ref())
                .is_some_and(super::parametric::Catalog::structured)
            {
                return Err(
                    "risk-capable release requires calibrated structured execution modes".into(),
                );
            }
            // Per-action real own-order qualification is decided per
            // candidate at run time (`ReadinessCertificate::action`): a risk
            // action without one is `ModelUnavailable`, never sent, and the
            // release still carries its value so Shadow can show the
            // unidentified candidate (final design §6.4, §9.4). A
            // qualification that is released must cover the value window
            // from its start, so it cannot lapse inside the solved horizon
            // before T.
            if self.expires_ns == 0 {
                return Err("risk-capable release has zero authorization expiry".into());
            }
            for qualification in &artifact.action_evidence_summaries {
                if qualification.valid_from_ns
                    > artifact.model_deadline_ns(artifact.value_start()?)?
                    || qualification.valid_until_ns < self.expires_ns
                {
                    return Err(format!(
                        "action qualification {}:{} does not cover the value window through T",
                        qualification.mode, qualification.action_id
                    ));
                }
            }
            let terminal = artifact.value_terminal_time()?;
            if terminal != artifact.model_time(self.expires_ns)? {
                return Err(
                    "risk-capable release terminal value slice must equal its absolute authorization expiry"
                        .into(),
                );
            }
        }
        Ok(())
    }
    /// A release must also state, for every feature the service observes,
    /// how the received value relates to the model's own propagation
    /// (`binding.observation`). An implicit exact prediction with
    /// zero tolerance, halts on the first real book or mark update, so it is
    /// never implied for a release.
    pub fn compile_release(&self) -> Result<qvi_runtime::Artifact> {
        let observed = self.binding.features.iter().any(|f| {
            !matches!(
                f,
                qvi_runtime::Feature::ObservedMemory { .. }
                    | qvi_runtime::Feature::RemainingRequests
                    | qvi_runtime::Feature::RiskBudget { .. }
            )
        });
        // A release that can send a command names its modes through the
        // parametric execution catalog: the historical signature hashes every
        // order ever placed (ids, absolute prices), so the first fill leaves
        // the released modes and the model halts.
        if self.modes.iter().any(|m| !m.interventions.is_empty())
            && self
                .execution
                .as_ref()
                .and_then(|e| e.catalog.as_ref())
                .is_none()
        {
            return Err(
                "a release that can send commands must declare the parametric execution catalog"
                    .into(),
            );
        }
        if observed && self.binding.observation.len() != self.binding.features.len() {
            return Err(
                "release must declare an observation rule (Conditioned or Predicted) for every bound feature"
                    .into(),
            );
        }
        if self.expires_ns == 0 {
            return Err("release requires a fixed absolute authorization T".into());
        }
        super::build_stage::enter("ArtifactAssemble");
        if let Some(execution) = &self.execution {
            execution.validate(self)?;
        }
        let model = self.model()?;
        let mut artifact = qvi_runtime::Artifact::new(qvi_runtime::ArtifactData {
            flat_wait_certificate: None,
            time_origin_ns: self.time_origin_ns,
            joint: self.joint.clone(),
            execution: self.execution.clone(),
            contract_hash: self
                .contract
                .as_ref()
                .map(super::controller::fingerprint)
                .transpose()?,
            model,
            action_evidence_summaries: self.action_evidence_summaries.clone(),
            binding: self.binding.clone(),
            baseline_action: self.baseline_action.clone(),
            expires_ns: self.expires_ns,
            maximum_review_seconds: self.maximum_review_seconds,
            action_support: self.action_support.clone(),
            lineage: None,
        });
        let runtime = &artifact.joint;
        artifact.model.validate_live_joint(&runtime.law, &runtime.rooted_window.seed)?;
        super::build_stage::enter("ArtifactValidate");
        artifact.validate()?;
        super::build_stage::enter("CompileContinuation");
        if let Some(coefficients) = artifact.compile_flat_continuation()? {
            artifact.flat_wait_certificate = Some(coefficients);
        }
        super::build_stage::enter("ReleaseValidate");
        self.check_risk_release(&artifact)?;
        artifact.validate()?;
        Ok(artifact)
    }
}
