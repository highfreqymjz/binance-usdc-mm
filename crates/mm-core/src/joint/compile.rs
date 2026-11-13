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
/// Adverse selection of one own-fill label (audit C3): the self-financing
/// wealth of the fill is booked against the mark displaced to
/// `mark * (1 + side * displacement_bp / 10^4)` (see
/// `joint::adverse_selection`), i.e. the post-fill reset of the mark used
/// to value the fill. `displacement_bp` is the conservative
/// (worst-horizon lower bound) displacement of the estimate's from-fill
/// table for the cell of the fill, positive in the order's favour; it is
/// written by `calibrate-release` from the estimate, not by hand.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdverseSelectionReset {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    /// Side of the own fill the label reports: 1 our bid, -1 our ask.
    pub side: i8,
    pub displacement_bp: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdverseSelection {
    /// sha256 of the estimate file (it names its data set); carried into
    /// the artifact and checked against the kernel's fee gate table.
    pub estimate_sha256: String,
    pub resets: Vec<AdverseSelectionReset>,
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
    /// Post-fill mark displacement of own fills. Required for every maker
    /// fill of a release that can send commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adverse_selection: Option<AdverseSelection>,
    pub domain: qvi::Domain,
    pub numerical: qvi::Options,
    pub refinement: Option<qvi::Refinement>,
    pub binding: qvi_runtime::Binding,
    /// The action every online candidate is paired against (see
    /// `qvi_runtime::Artifact::baseline_action`). Declared, never guessed.
    pub baseline_action: String,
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
/// Assumed convergence order p of the monotone scheme, in mesh width and in
/// time step. One halving then changes the error by the factor 2^-p, and the
/// error of the coarser solution is estimated as
/// |coarse − fine| / (1 − 2^-p) (Richardson). p = 1/2 is the order monotone
/// schemes are known to reach for nonsmooth HJB solutions, the conservative
/// end; a smoother problem converges faster and is then over-estimated.
pub const ASSUMED_CONVERGENCE_ORDER: f64 = 0.5;
/// Factor on the change seen when the truncated axes are widened once: it
/// assumes each further widening changes the value by at most half the
/// previous one (geometric decay with ratio 1/2), so the total is at most
/// twice the first change. This is an assumption, not a proof.
pub const TRUNCATION_FACTOR: f64 = 2.0;
/// Each truncated axis is widened on both sides by a quarter of its cells
/// (at least one), with the spacing of its edge cells.
const TRUNCATION_EXTENSION_FRACTION: f64 = 0.25;

/// A release-declared bound for an error the solver cannot compute.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredBound {
    /// Money, strictly positive (a declared zero is refused).
    pub money: f64,
    /// sha256 of the evidence (data set, report) the bound comes from.
    pub evidence_sha256: String,
    pub description: String,
}
impl DeclaredBound {
    fn term(&self) -> qvi::ErrorTerm {
        qvi::ErrorTerm {
            money: self.money,
            source: qvi::ErrorSource::Declared {
                evidence_sha256: self.evidence_sha256.clone(),
                description: self.description.clone(),
            },
        }
    }
}
/// Inputs of the release error budget. The numerical terms are computed by
/// re-solving the model; these are the ones that cannot be.
///
/// - `statistical`: parameter estimation error. With held-out data it is the
///   held-out value error; without any, the release must still declare a
///   conservative bound with its reasoning (there is no default).
/// - `structural`: model misspecification (law outside the model family).
/// - `action_restriction`: value lost by restricting the action set.
/// - `belief_compression`: value lost by the finite hidden-state belief.
/// - `event_tail`: error from the unbounded number of events in the horizon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorEstimation {
    /// Node cap for the refined, halved-step and widened comparison solves.
    pub maximum_nodes: usize,
    pub action_restriction: DeclaredBound,
    pub belief_compression: DeclaredBound,
    pub statistical: DeclaredBound,
    pub structural: DeclaredBound,
    pub event_tail: DeclaredBound,
}
/// Error budget of `value` (a solution of `model` under `options`, decided
/// online with review bound `maximum_review_seconds`): the numerical terms
/// re-solve the same model, the online step term re-evaluates the online
/// hold values with split substeps, the others are declared.
pub fn estimate_errors(
    model: &Model,
    value: &qvi::ValueFunction,
    options: &qvi::Options,
    maximum_review_seconds: f64,
    estimation: &ErrorEstimation,
) -> Result<qvi::ErrorBudget> {
    let risk_axes = model.risk_budgets.iter().map(|b| b.axis).collect();
    estimate_model_errors(
        model,
        &risk_axes,
        value,
        options,
        maximum_review_seconds,
        estimation,
    )
}
/// The release error budgets of `artifact`: that of its value
/// ([`estimate_errors`]) and, when it carries one, that of its no-new-risk
/// restricted value, estimated the same way on the restricted problem
/// (refined mesh, halved step, widened axes, split online substeps; the
/// declared terms are the release's). What `Program::compile_release`
/// attaches.
pub fn estimate_release_errors(
    artifact: &mut qvi_runtime::Artifact,
    options: &qvi::Options,
    estimation: &ErrorEstimation,
) -> Result<()> {
    let review = artifact.maximum_review_seconds;
    artifact.value.error = estimate_errors(
        &artifact.model,
        &artifact.value,
        options,
        review,
        estimation,
    )?;
    if let Some(restricted) = &artifact.restricted_value {
        let admits =
            |state: &qvi::State, id: &str| Ok(!artifact.adds_risk_offline(state.mode, id)?);
        let model = qvi::Restricted {
            model: &artifact.model,
            admits: &admits,
        };
        let risk_axes = artifact.model.risk_budgets.iter().map(|b| b.axis).collect();
        let error =
            estimate_model_errors(&model, &risk_axes, restricted, options, review, estimation)
                .map_err(|e| format!("restricted value: {e}"))?;
        artifact
            .restricted_value
            .as_mut()
            .ok_or("restricted value vanished")?
            .error = error;
    }
    // The gated value Û depends on the gate bound B_V + B_W, so it is
    // solved once both budgets are final (`qvi::Gated`); with either
    // unknown there is none and the gate admits no new risk.
    artifact.gated_value = artifact.solve_gated(options)?;
    // Û's own budget B_U, by the same estimates on the gated problem
    // (refined mesh, halved step, widened axes, split online substeps; the
    // declared terms are the release's). It bounds |Û − U|, not the value
    // of the policy greedy for Û: that also loses the one-step residual of
    // every review, which the online decision certifies per review (see
    // `qvi::Gated`); while B_U is unknown the gate admits no new risk.
    if let (Some(gated), Some(restricted)) = (&artifact.gated_value, &artifact.restricted_value) {
        let risk = |state: &qvi::State, id: &str| artifact.adds_risk_offline(state.mode, id);
        let model = qvi::Gated::new(
            &artifact.model,
            &artifact.value,
            restricted,
            gated.admission_bound,
            review,
            &artifact.baseline_action,
            &risk,
        )?;
        let risk_axes = artifact.model.risk_budgets.iter().map(|b| b.axis).collect();
        let error = estimate_model_errors(
            &model,
            &risk_axes,
            &gated.value,
            options,
            review,
            estimation,
        )
        .map_err(|e| format!("gated value: {e}"))?;
        artifact
            .gated_value
            .as_mut()
            .ok_or("gated value vanished")?
            .value
            .error = error;
    }
    Ok(())
}
fn estimate_model_errors(
    model: &impl qvi::InformationModel,
    risk_axes: &std::collections::BTreeSet<usize>,
    value: &qvi::ValueFunction,
    options: &qvi::Options,
    maximum_review_seconds: f64,
    estimation: &ErrorEstimation,
) -> Result<qvi::ErrorBudget> {
    use qvi::{ErrorSource, ErrorTerm};
    let richardson = 1.0 / (1.0 - 2_f64.powf(-ASSUMED_CONVERGENCE_ORDER));
    let base = &value.domain;
    let nodes = base.size()?;
    let base_points = base.nodes()?;
    let change = |other: &qvi::ValueFunction, points: &[qvi::State], what: &str| {
        qvi::largest_value_change(value, other, points)?.ok_or_else(|| {
            format!("{what} error estimate unavailable: value support changes or is empty")
        })
    };
    // Interpolation: every axis refined at its midpoints.
    let mut refined = base.clone();
    for axis in &mut refined.axes {
        *axis = qvi::refine_axis(axis)?;
    }
    refined.maximum_nodes = estimation.maximum_nodes;
    let refined_nodes = refined
        .size()
        .map_err(|e| format!("interpolation error estimate: {e}"))?;
    let fine = qvi::solve(model, &refined, options)?;
    let (observed, compared) = change(&fine, &refined.nodes()?, "interpolation")?;
    let interpolation = ErrorTerm {
        money: richardson * observed,
        source: ErrorSource::GridRefinement {
            nodes,
            refined_nodes,
            compared_points: compared,
            observed_change: observed,
            factor: richardson,
        },
    };
    // Time discretization: the step and the CFL number halved, so that a
    // CFL-limited step halves too.
    let mut halved = options.clone();
    halved.time_step /= 2.0;
    halved.cfl /= 2.0;
    halved.maximum_steps = options
        .maximum_steps
        .checked_mul(2)
        .ok_or("halved time step capacity overflow")?;
    let finer = qvi::solve(model, base, &halved)?;
    let (observed, compared) = change(&finer, &base_points, "time discretization")?;
    let time_discretization = ErrorTerm {
        money: richardson * observed,
        source: ErrorSource::TimeStepHalving {
            time_step: halved.time_step,
            cfl: halved.cfl,
            compared_points: compared,
            observed_change: observed,
            factor: richardson,
        },
    };
    // State truncation: widen every axis that is not complete by
    // construction (posterior simplex, path-risk resources).
    let extended_axes: Vec<usize> = (base.simplex_prefix..base.axes.len())
        .filter(|a| !risk_axes.contains(a))
        .collect();
    // Plus, for the artificially truncated axes (`truncated_axes`), the
    // exit probability bound times the value amplitude (`qvi::exit_bound`):
    // the widening shows the change of one wider mesh, the exit term bounds
    // the effect of the boundary value on every path that leaves the mesh.
    let exit = qvi::exit_bound(model, value)?;
    let exit_money = exit.as_ref().map_or(0.0, |e| e.amplitude * e.probability);
    let state_truncation = if extended_axes.is_empty() {
        ErrorTerm {
            money: exit_money,
            source: ErrorSource::TruncationExtension {
                extended_axes,
                compared_points: 0,
                observed_change: 0.0,
                factor: TRUNCATION_FACTOR,
                exit,
            },
        }
    } else {
        let mut wide = base.clone();
        wide.maximum_nodes = estimation.maximum_nodes;
        for &a in &extended_axes {
            let axis = &wide.axes[a];
            let n = axis.len();
            let cells = ((n - 1) as f64 * TRUNCATION_EXTENSION_FRACTION)
                .ceil()
                .max(1.0) as usize;
            let low = axis[1] - axis[0];
            let high = axis[n - 1] - axis[n - 2];
            let mut next: Vec<f64> = (1..=cells)
                .rev()
                .map(|k| axis[0] - k as f64 * low)
                .collect();
            next.extend_from_slice(axis);
            next.extend((1..=cells).map(|k| axis[n - 1] + k as f64 * high));
            wide.axes[a] = next;
        }
        wide.size()
            .map_err(|e| format!("state truncation error estimate: {e}"))?;
        let widened = qvi::solve(model, &wide, options)?;
        let (observed, compared) = change(&widened, &base_points, "state truncation")?;
        ErrorTerm {
            money: TRUNCATION_FACTOR * observed + exit_money,
            source: ErrorSource::TruncationExtension {
                extended_axes,
                compared_points: compared,
                observed_change: observed,
                factor: TRUNCATION_FACTOR,
                exit,
            },
        }
    };
    // Online step: the hold integral is exact for the released value (see
    // `qvi::ValueFunction::decide`); what splitting the substeps changes is
    // the freezing of time-dependent coefficients, a first-order effect
    // estimated with the same Richardson factor as the time step.
    let (observed, compared) = value
        .online_step_change(model, maximum_review_seconds)?
        .ok_or("online step error estimate unavailable: no supported state")?;
    let online_step = ErrorTerm {
        money: richardson * observed,
        source: ErrorSource::OnlineStepHalving {
            maximum_review_seconds,
            compared_points: compared,
            observed_change: observed,
            factor: richardson,
        },
    };
    let budget = qvi::ErrorBudget {
        interpolation: Some(interpolation),
        time_discretization: Some(time_discretization),
        state_truncation: Some(state_truncation),
        action_restriction: Some(estimation.action_restriction.term()),
        belief_compression: Some(estimation.belief_compression.term()),
        statistical: Some(estimation.statistical.term()),
        structural: Some(estimation.structural.term()),
        event_tail: Some(estimation.event_tail.term()),
        online_step: Some(online_step),
    };
    budget.validate()?;
    Ok(budget)
}
/// Fill legs with their proportional fee rate taken from the contract's fee
/// schedule (maker or taker by the leg's liquidity role). A leg that states
/// another rate, has no role, or books a negative fixed fee is refused, and
/// so is any fill without a fee schedule: the model's fees must be the
/// contract's. The schedule (with its version) is inside the contract
/// fingerprint, so the artifact identity changes with it.
fn contract_fills(
    contract: &crate::contracts::Contract,
    fills: &[super::wealth::FillLeg],
) -> Result<Vec<super::wealth::FillLeg>> {
    if fills.is_empty() {
        return Ok(Vec::new());
    }
    let schedule = contract
        .fee_schedule
        .as_ref()
        .ok_or("model fills require the contract fee schedule")?;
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
            // From the feature types of the binding, not from the release.
            truncated_axes: qvi_runtime::truncated_axes(&self.binding, self.hidden_states),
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
        let displacement = self.adverse_selection_factors(&model)?;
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
            // Adverse selection: the fill is valued against the displaced
            // mark (see `AdverseSelectionReset`).
            if let Some(factor) = displacement.get(&(
                attachment.mode,
                attachment.flow.as_str(),
                attachment.label.as_str(),
            )) {
                mark_after.intercept *= factor;
                for v in &mut mark_after.coefficients {
                    *v *= factor;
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
                let fills = contract_fills(contract, &path.fills)?;
                let reward = attachment.wealth.transition_affine(
                    self.dimension,
                    (attachment.mode, path.source),
                    (mark.reset.mode, path.destination),
                    &mark_after,
                    &fills,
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
    /// Mark factor `1 + side * displacement_bp / 10^4` of each adverse
    /// selection reset, keyed by (mode, flow, label). The label must exist
    /// with a joint wealth attachment, and the template's reset of the
    /// official mark there must be the identity (scale 1, shift 0, no
    /// coupling): the displacement is defined once.
    ///
    /// The factor values the fill (its self-financing wealth) against the
    /// displaced mark; the mark coordinate itself is not jumped. The mark
    /// is an observed feature (conditioned on the received official mark
    /// at the next batch), and a jump from the lower edge of the mark axis
    /// would leave the value support.
    fn adverse_selection_factors(
        &self,
        model: &Model,
    ) -> Result<std::collections::BTreeMap<(usize, &str, &str), f64>> {
        let mut factors = std::collections::BTreeMap::new();
        let Some(adverse) = &self.adverse_selection else {
            return Ok(factors);
        };
        let hex = adverse.estimate_sha256.len() == 64
            && adverse
                .estimate_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex {
            return Err("adverse selection estimate hash must be a sha256".into());
        }
        let feature = self
            .binding
            .features
            .iter()
            .position(|f| matches!(f, qvi_runtime::Feature::MarkPrice))
            .ok_or("adverse selection needs the official mark feature")?;
        let axis = self.hidden_states - 1 + feature;
        for reset in &adverse.resets {
            let factor = 1.0 + f64::from(reset.side) * reset.displacement_bp / 10_000.0;
            if !matches!(reset.side, 1 | -1)
                || !reset.displacement_bp.is_finite()
                || !(factor > 0.0 && factor.is_finite())
            {
                return Err("invalid adverse selection reset".into());
            }
            if !self
                .joint_wealth
                .iter()
                .any(|a| a.mode == reset.mode && a.flow == reset.flow && a.label == reset.label)
            {
                return Err("adverse selection reset names a label without joint wealth".into());
            }
            let flow = model
                .modes
                .get(reset.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == reset.flow))
                .ok_or("adverse selection names an absent mode/flow")?;
            let observations = flow
                .scheduled
                .as_ref()
                .map_or(&flow.observations, |b| &b.observations);
            let mark = observations
                .iter()
                .find(|m| m.label == reset.label)
                .ok_or("adverse selection label missing")?;
            let coupled = mark
                .reset
                .couplings
                .get(axis)
                .is_some_and(|row| row.iter().any(|v| *v != 0.0));
            if mark.reset.scale.get(axis) != Some(&1.0)
                || mark.reset.shift.get(axis) != Some(&0.0)
                || coupled
            {
                return Err(
                    "adverse selection label's mark reset is not the identity: displacement defined twice"
                        .into(),
                );
            }
            if factors
                .insert(
                    (reset.mode, reset.flow.as_str(), reset.label.as_str()),
                    factor,
                )
                .is_some()
            {
                return Err("duplicate adverse selection reset".into());
            }
        }
        Ok(factors)
    }
    /// A release that can send commands books adverse selection for every
    /// maker fill: each joint wealth attachment with a maker leg needs a
    /// reset of its (mode, flow, label) on the side of its maker legs.
    fn check_adverse_selection_coverage(&self) -> Result<()> {
        if self.modes.iter().all(|m| m.interventions.is_empty()) {
            return Ok(());
        }
        let resets = self
            .adverse_selection
            .as_ref()
            .map(|a| a.resets.as_slice())
            .unwrap_or_default();
        for attachment in &self.joint_wealth {
            let sides: std::collections::BTreeSet<i8> = attachment
                .paths
                .iter()
                .flat_map(|p| &p.fills)
                .filter(|f| matches!(f.liquidity, Some(super::wealth::Liquidity::Maker)))
                .map(|f| f.side)
                .collect();
            if sides.is_empty() {
                continue;
            }
            let reset = resets.iter().find(|r| {
                r.mode == attachment.mode
                    && r.flow == attachment.flow
                    && r.label == attachment.label
            });
            match reset {
                Some(r) if sides.len() == 1 && sides.contains(&r.side) => {}
                Some(_) => {
                    return Err(format!(
                        "adverse selection reset side differs from the maker fills of {}",
                        attachment.label
                    ));
                }
                None => {
                    return Err(format!(
                        "release that can send commands lacks adverse selection for maker fill label {}",
                        attachment.label
                    ));
                }
            }
        }
        Ok(())
    }
    /// The release path: compile, then attach the error budget estimated by
    /// [`estimate_errors`]. Every term is then known and carries its source.
    ///
    /// A release must also state, for every feature the service observes,
    /// how the received value relates to the model's own propagation
    /// (`binding.observation`). The legacy default, an exact prediction with
    /// zero tolerance, halts on the first real book or mark update, so it is
    /// never implied for a release.
    pub fn compile_release(&self, estimation: &ErrorEstimation) -> Result<Compiled> {
        let observed = self.binding.features.iter().any(|f| {
            !matches!(
                f,
                qvi_runtime::Feature::ObservedMemory { .. }
                    | qvi_runtime::Feature::RemainingRequests
                    | qvi_runtime::Feature::RiskBudget { .. }
            )
        });
        // A release that can send a command names its modes through the
        // parametric execution catalog: the legacy signature hashes every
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
        self.check_adverse_selection_coverage()?;
        let mut compiled = self.compile()?;
        estimate_release_errors(&mut compiled.artifact, &self.numerical, estimation)?;
        compiled.artifact.validate()?;
        Ok(compiled)
    }
    /// Compile with every error term unknown (an offline artifact that cannot
    /// add risk). Releases go through [`Program::compile_release`].
    pub fn compile(&self) -> Result<Compiled> {
        if let Some(execution) = &self.execution {
            execution.validate(self)?;
        }
        let model = self.model()?;
        // The online decision only reviews scheduled batches no longer than
        // the review bound; a longer one would be in the offline action set
        // but never online.
        if model
            .modes
            .iter()
            .flat_map(|m| &m.flows)
            .filter_map(|f| f.scheduled.as_ref())
            .any(|b| b.interval.is_nan() || b.interval > self.maximum_review_seconds)
        {
            return Err(
                "scheduled batch interval exceeds maximum_review_seconds: online and offline action sets would differ"
                    .into(),
            );
        }
        // A scheduled batch law advances the coordinates by their known
        // drift to `before` and values its reward there, booking
        // q'·m'(before) − q·m(before) (critic finding, belief_qvi.rs:607).
        // A drift of a price axis over the interval would move the held
        // position's value by q·(m(before) − m(start)), which no term books
        // (the batch law refuses a wealth rate), so it is refused.
        let offset = self.hidden_states.saturating_sub(1);
        for flow in model.modes.iter().flat_map(|m| &m.flows) {
            if flow.scheduled.is_none() {
                continue;
            }
            for (axis, drift) in flow.drift.iter().enumerate().skip(offset) {
                let priced = matches!(
                    self.binding.features.get(axis - offset),
                    Some(
                        qvi_runtime::Feature::MarkPrice
                            | qvi_runtime::Feature::Reference
                            | qvi_runtime::Feature::BestBid
                            | qvi_runtime::Feature::BestAsk
                            | qvi_runtime::Feature::SlotPrice { .. }
                            | qvi_runtime::Feature::OrderPrice { .. }
                    )
                );
                if priced
                    && (drift.intercept != 0.0
                        || drift.coefficients.iter().any(|c| *c != 0.0)
                        || !drift.nonlinear.is_empty())
                {
                    return Err(
                        "scheduled batch law drifts a price axis: the holding value change is not booked"
                            .into(),
                    );
                }
            }
        }
        // The continuous half (critic finding, belief_qvi.rs:607): the
        // self-financing wealth W = cash + q·m·u is booked at jumps as
        // q'·m' − q·m; between jumps a drift b_m of the official mark moves
        // it at the rate dW/dt = q_i·u·b_m(x) in hidden state i, which only
        // the flow's own wealth_rate_i could carry. The compiler cannot tell
        // that term apart from the other terms of wealth_rate_i (holding
        // cost, funding), so a continuous flow that drifts the mark axis of
        // a joint wealth attachment in a mode whose inventory is not zero in
        // every hidden state is refused, as the scheduled law is.
        for attachment in &self.joint_wealth {
            let axis = attachment.wealth.mark_axis;
            for (k, mode) in model.modes.iter().enumerate() {
                let held = attachment
                    .wealth
                    .inventory
                    .get(k)
                    .is_some_and(|row| row.iter().any(|q| *q != 0));
                if !held {
                    continue;
                }
                for flow in mode.flows.iter().filter(|f| f.scheduled.is_none()) {
                    let drifts = flow.drift.get(axis).is_some_and(|b| {
                        b.intercept != 0.0
                            || b.coefficients.iter().any(|c| *c != 0.0)
                            || !b.nonlinear.is_empty()
                    });
                    if drifts {
                        return Err(
                            "continuous flow drifts the mark axis of a held position: the holding value change q*b_m*u is not booked"
                                .into(),
                        );
                    }
                }
            }
        }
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
        let mut artifact = qvi_runtime::Artifact {
            execution: self.execution.clone(),
            contract_hash: self
                .contract
                .as_ref()
                .map(super::controller::fingerprint)
                .transpose()?,
            model,
            value,
            restricted_value: None,
            gated_value: None,
            binding: self.binding.clone(),
            baseline_action: self.baseline_action.clone(),
            adverse_selection_sha256: self
                .adverse_selection
                .as_ref()
                .map(|a| a.estimate_sha256.clone()),
            expires_ns: self.expires_ns,
            maximum_review_seconds: self.maximum_review_seconds,
            value_cache: Some(value_cache::ValueCache::new(cache_capacity)?),
        };
        // The gate's no-new-risk baseline (T06 defect 2): the same problem
        // with only the actions that add no risk, solved on the released
        // mesh. Not needed when no action can add risk (it would be the
        // value itself and the gate never consults it).
        if artifact.can_add_risk()? {
            artifact.restricted_value = Some(artifact.solve_restricted(&self.numerical)?);
        }
        artifact.validate()?;
        Ok(Compiled {
            program_hash: super::controller::fingerprint(self)?,
            artifact,
            refinement,
        })
    }
}
