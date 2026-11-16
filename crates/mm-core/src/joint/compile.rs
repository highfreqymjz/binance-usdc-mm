//! Compile an observed-mark/local-execution law and its continuation artifact.
//! No full-market latent event or L3 queue reconstruction is accepted here.
use super::{
    belief_qvi::{self, Affine, FlowSpec, Mode, Model, RiskBudget},
    controller::Identity,
    hawkes::{Mark, Parameters},
    qvi, qvi_runtime,
};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Each row describes local queue/execution uncertainty conditional on one
/// received joint mark. Wealth belongs to the same row; no independent fill or
/// price predictor is attached after compilation.
pub type Flow = FlowSpec;

/// Closure used to rebuild a model for error estimation on a domain.
pub type ModelRebuild<'a> = dyn Fn(&qvi::Domain) -> Result<Model> + 'a;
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
/// One fill leg of an [`EdgeWealthAttachment`]: `lots` of the order on
/// `side` fill at the order's own price. Its gain against the official
/// mark is `lots * x[edge_axis]` ticks, where the axis is bound to
/// [`qvi_runtime::Feature::QuoteEdge`] of the same side, i.e.
/// `side * (mark - order price)`: the fill is booked at the price of the
/// order that filled, not at a template price axis.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeFill {
    pub liquidity: super::wealth::Liquidity,
    pub side: i8,
    pub lots: i64,
    pub edge_axis: usize,
    /// Ticks the filled order's edge lies beyond the axis (a ladder order
    /// `rank · ladder_ticks` behind the side's first: its edge is the
    /// axis plus this). 0 for the order the axis prices.
    #[serde(default, skip_serializing_if = "is_zero_ticks")]
    pub edge_offset_ticks: i64,
}
fn is_zero_ticks(v: &i64) -> bool {
    *v == 0
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgePath {
    pub source: usize,
    pub destination: usize,
    pub weight: Affine,
    pub fills: Vec<EdgeFill>,
}
/// Own fills of one observed label, valued in mark-relative coordinates
/// (no absolute price axis). The self-financing gain of a path is
/// `tick_lot * Σ lots * x[edge_axis]`, less the contract's proportional fee
/// on an upper bound of the fill price (`maximum_mark_ticks - side * edge`
/// for a nonnegative rate, the minimum for a rebate), plus the adverse
/// selection revaluation of the whole post-fill inventory
/// `q' * side * displacement_bp / 10^4 * mark` at whichever end of
/// `[minimum_mark_ticks, maximum_mark_ticks]` is worse for the strategy.
/// Inventories come from the execution catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeWealthAttachment {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub paths: Vec<EdgePath>,
}
/// Mark-relative accounting of an edge-wealth program.
///
/// - Every flow of every mode loses `|q| * drift_bound * tick_lot` per
///   second: the official mark drift is not known in sign, so its bound is
///   charged against whatever the position is.
/// - Every terminal value loses `|q| * tick_lot * (exit_ticks + taker
///   rate * maximum_mark_ticks)`: the position is closed at the horizon by
///   crossing `exit_ticks` from the mark and paying the contract's taker
///   fee.
/// - `[minimum_mark_ticks, maximum_mark_ticks]` must cover the release's
///   official mark support (checked at build), so the fee and adverse
///   selection bounds hold online.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeAccounting {
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
    pub drift_bound_ticks_per_second: f64,
    pub exit_ticks: f64,
    /// The terminal disposal's failure branch (final design §4.2): with
    /// this declared probability the exit at T fails or is delayed and the
    /// position is closed `failed_exit_ticks` from the mark instead.
    /// Liquidation and ADL remain outside (stated in the release caveats).
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub failed_exit_probability: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub failed_exit_ticks: f64,
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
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
    /// Joint latent/parameter hypotheses represented by the posterior simplex.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<super::belief_qvi::HiddenHypothesis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_qualifications: Vec<qvi_runtime::ActionQualification>,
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
    /// Own fills valued in mark-relative coordinates (see
    /// [`EdgeWealthAttachment`]); requires the execution catalog and
    /// `edge_accounting`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_wealth: Vec<EdgeWealthAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_accounting: Option<EdgeAccounting>,
    /// Axes whose drift and variance are multiplied by a factor that is
    /// exactly 0 at both ends of the axis in the value domain and 1 up to
    /// rounding at every other node (see [`edge_taper`]). An artificial
    /// truncation edge with a diffusion otherwise has no supported
    /// generator and the unsupported region grows inward by one cell per
    /// step. The taper follows the domain: the widened solve of the
    /// truncation error moves it out with the axis, so that error measures
    /// where the edge is: a sensitivity, not a certificate, so a release
    /// with any taper has an unknown state-truncation term.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_taper: Vec<usize>,
    /// Receding-horizon clock (see [`qvi_runtime::Clock`]): online
    /// decisions are taken at `decision_time` (which must be
    /// `numerical.start`) whatever the kernel clock, and only the slices an
    /// online decision reads are released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<qvi_runtime::Clock>,
    /// The action domain the evidence supports (`qvi_runtime::
    /// ActionSupportManifest`), copied into the artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_support: Option<qvi_runtime::ActionSupportManifest>,
}
/// Multiplier of the drift and variance of axis `axis` that is 0 exactly
/// at `low` and `high` and `g / (g + eps)` elsewhere, with
/// `g = ((x - low)(high - x))^2` and `eps = (1e-6 (high - low)^2)^2`: at a
/// node one cell `h` inside, `1 - factor < (1e-6 (high-low) / h)^2`. It is
/// positive outside `[low, high]` too, so a solve on a wider domain never
/// sees a negative variance.
pub fn edge_taper(axis: usize, low: f64, high: f64, dimension: usize) -> Result<Affine> {
    if !(low.is_finite() && high.is_finite() && high > low) || axis >= dimension {
        return Err("invalid edge taper axis".into());
    }
    let linear = |intercept: f64, slope: f64| {
        let mut coefficients = vec![0.0; dimension];
        coefficients[axis] = slope;
        Affine {
            intercept,
            coefficients,
            nonlinear: vec![],
        }
    };
    let product = |left: Affine, right: Affine, intercept: f64| Affine {
        intercept,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![belief_qvi::Nonlinear::Product {
            left: Box::new(left),
            right: Box::new(right),
        }],
    };
    let width = high - low;
    let eps = (1e-6 * width * width).powi(2);
    let p = product(linear(-low, 1.0), linear(high, -1.0), 0.0);
    let g = product(p.clone(), p.clone(), 0.0);
    let denominator = product(p.clone(), p, eps);
    Ok(Affine {
        intercept: 0.0,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![belief_qvi::Nonlinear::Quotient {
            numerator: Box::new(g),
            denominator: Box::new(denominator),
        }],
    })
}
fn times(f: &Affine, factor: &Affine) -> Affine {
    let zero =
        f.intercept == 0.0 && f.coefficients.iter().all(|v| *v == 0.0) && f.nonlinear.is_empty();
    if zero {
        return f.clone();
    }
    Affine {
        intercept: 0.0,
        coefficients: vec![0.0; f.coefficients.len()],
        nonlinear: vec![belief_qvi::Nonlinear::Product {
            left: Box::new(f.clone()),
            right: Box::new(factor.clone()),
        }],
    }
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
    #[cfg(any(feature = "offline-model-tools", test))]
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
/// How one error term the solver cannot obtain from mesh changes is
/// obtained. Untagged in JSON: a [`DeclaredBound`] object, or
/// `{"unknown": "<why>"}`, or `{"computed": "horizon_doubling"}`, or
/// `{"perturbation": {...}}`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Estimate {
    /// A positive bound with its evidence (data set, report).
    Declared(DeclaredBound),
    /// Not estimable from the evidence at hand: the term stays unknown in
    /// the release, and the decision gate then admits no new risk.
    Unknown { unknown: String },
    /// Computed by [`Program::compile_release`] (only `event_tail` of a
    /// receding-horizon program): the same model re-solved on a horizon
    /// twice as long, compared over the released decision window; money =
    /// `TRUNCATION_FACTOR` × the largest change (each further doubling is
    /// assumed to change the value by at most half the previous change).
    Computed { computed: ComputedTerm },
    /// Computed by [`Program::compile_release`] (only `statistical`): the
    /// model re-solved with its fitted parameters moved by `z` standard
    /// errors (see [`Perturbation`]).
    Perturbation { perturbation: Perturbation },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputedTerm {
    /// Receding horizon: the same model on a horizon twice as long.
    HorizonDoubling,
    /// Fixed absolute T (`event_tail`): no horizon is truncated; the term
    /// is each value's own multi-event step bound
    /// (`qvi::ValueFunction::multi_event_bound`), for V̂, Ŵ and Û alike.
    MultiEventStep,
}
/// Parameter-uncertainty re-solves of the statistical error term. Each
/// direction is one re-solve: every own-fill path weight of the edge wealth
/// scaled by `1 ± z * fill_rate_relative_se`, and for each listed axis the
/// mean of its mean-reverting drift `c0 + c1 x` (c1 < 0) moved by
/// `± z * se`. The term is the sum over the parameter groups of the larger
/// of the two directions' largest value change on the released window
/// (first order, the groups treated as adding up). `evidence_sha256` names
/// the fit report the standard errors come from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Perturbation {
    pub z: f64,
    pub fill_rate_relative_se: f64,
    #[serde(default)]
    pub drift_mean_se_ticks: Vec<(usize, f64)>,
    pub evidence_sha256: String,
    pub description: String,
}
// Dispatched on the key, not untagged: with serde_json's
// `arbitrary_precision` an untagged enum cannot read a number.
impl<'de> Deserialize<'de> for Estimate {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error;
        let value = serde_json::Value::deserialize(d)?;
        let object = value
            .as_object()
            .ok_or_else(|| D::Error::custom("error estimate must be an object"))?;
        let one = |key: &str| object.len() == 1 && object.contains_key(key);
        if one("unknown") {
            let unknown =
                serde_json::from_value(value["unknown"].clone()).map_err(D::Error::custom)?;
            Ok(Estimate::Unknown { unknown })
        } else if one("computed") {
            let computed =
                serde_json::from_value(value["computed"].clone()).map_err(D::Error::custom)?;
            Ok(Estimate::Computed { computed })
        } else if one("perturbation") {
            let perturbation =
                serde_json::from_value(value["perturbation"].clone()).map_err(D::Error::custom)?;
            Ok(Estimate::Perturbation { perturbation })
        } else {
            Ok(Estimate::Declared(
                serde_json::from_value(value).map_err(D::Error::custom)?,
            ))
        }
    }
}
impl From<DeclaredBound> for Estimate {
    fn from(bound: DeclaredBound) -> Self {
        Estimate::Declared(bound)
    }
}
impl Estimate {
    /// The term when it needs no re-solve: declared, or unknown (None).
    #[cfg(any(feature = "offline-model-tools", test))]
    fn simple(&self, name: &str) -> Result<Option<qvi::ErrorTerm>> {
        match self {
            Estimate::Declared(bound) => Ok(Some(bound.term())),
            Estimate::Unknown { unknown } => {
                if unknown.trim().is_empty() {
                    return Err(format!("unknown {name} error needs its reason"));
                }
                Ok(None)
            }
            Estimate::Computed { .. } | Estimate::Perturbation { .. } => Err(format!(
                "computed {name} error is only available through Program::compile_release"
            )),
        }
    }
}
/// Inputs of the release error budget. The numerical terms are computed by
/// re-solving the model; these are the ones that cannot be.
///
/// - `statistical`: parameter estimation error. A data-based release
///   re-solves at the fitted parameters' confidence bounds
///   ([`Estimate::Perturbation`]).
/// - `structural`: model misspecification (law outside the model family).
/// - `action_restriction`: value lost by restricting the action set.
/// - `belief_compression`: value lost by the finite hidden-state belief.
/// - `event_tail`: error from the unbounded number of events in the horizon;
///   for a receding-horizon release the horizon doubling
///   ([`Estimate::Computed`]).
///
/// A term without evidence is [`Estimate::Unknown`], never a guessed
/// number: the release then builds, and its gate admits no new risk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorEstimation {
    /// Node cap for the refined, halved-step and widened comparison solves.
    pub maximum_nodes: usize,
    pub action_restriction: Estimate,
    pub belief_compression: Estimate,
    pub statistical: Estimate,
    pub structural: Estimate,
    pub event_tail: Estimate,
}

/// Largest |base − other| over `points` at every slice time of `base`:
/// [`qvi::largest_value_change`] without the same-model requirement, for a
/// comparison model that differs from the base only where the comparison
/// says (a moved edge taper, a longer horizon, perturbed parameters).
#[cfg(any(feature = "offline-model-tools", test))]
fn value_change(
    base: &qvi::ValueFunction,
    other: &qvi::ValueFunction,
    points: &[qvi::State],
) -> Result<Option<(f64, usize)>> {
    let mut largest: f64 = 0.0;
    let mut compared = 0;
    for slice in &base.slices {
        for point in points {
            let a = base.value(slice.time, point, &base.model_version);
            let b = other.value(slice.time, point, &other.model_version);
            match (a, b) {
                (Ok(a), Ok(b)) => {
                    let d = (a - b).abs();
                    if !d.is_finite() {
                        return Err("nonfinite value change".into());
                    }
                    largest = largest.max(d);
                    compared += 1;
                }
                (Err(a), Err(b))
                    if qvi::outside_value_support(&a) && qvi::outside_value_support(&b) => {}
                (Err(e), _) | (_, Err(e)) if qvi::outside_value_support(&e) => {
                    return Err(format!(
                        "value support differs at t={} mode {} {:?}: {e}",
                        slice.time, point.mode, point.coordinates
                    ));
                }
                (Err(e), _) | (_, Err(e)) => return Err(e),
            }
        }
    }
    Ok((compared > 0).then_some((largest, compared)))
}
/// Error budget of `value` (a solution of `model` under `options`, decided
/// online with review bound `maximum_review_seconds`): the numerical terms
/// re-solve the same model, the online step term re-evaluates the online
/// hold values with split substeps, the others are declared.
#[cfg(any(feature = "offline-model-tools", test))]
pub fn estimate_errors(
    model: &Model,
    value: &qvi::ValueFunction,
    options: &qvi::Options,
    maximum_review_seconds: f64,
    estimation: &ErrorEstimation,
) -> Result<qvi::ErrorBudget> {
    estimate_errors_with(
        model,
        &|_| Ok(model.clone()),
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
#[cfg(any(feature = "offline-model-tools", test))]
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
    estimate_related_errors(artifact, options, estimation, None)
}
#[cfg(any(feature = "offline-model-tools", test))]
fn estimate_related_errors(
    artifact: &mut qvi_runtime::Artifact,
    options: &qvi::Options,
    estimation: &ErrorEstimation,
    rebuild: Option<&ModelRebuild<'_>>,
) -> Result<()> {
    let review = artifact.maximum_review_seconds;
    let rebuilt = |domain: &qvi::Domain| -> Result<Model> {
        match rebuild {
            Some(build) => build(domain),
            None => Ok(artifact.model.clone()),
        }
    };
    if let Some(restricted) = &artifact.restricted_value {
        let admits =
            |state: &qvi::State, id: &str| Ok(!artifact.adds_risk_offline(state.mode, id)?);
        let model = qvi::Restricted {
            model: &artifact.model,
            admits: &admits,
        };
        let risk_axes = artifact.model.risk_budgets.iter().map(|b| b.axis).collect();
        let error = estimate_model_errors(
            &model,
            &risk_axes,
            restricted,
            options,
            review,
            estimation,
            &|domain, numerical| {
                let rebuilt = rebuilt(domain)?;
                qvi::solve(
                    &qvi::Restricted {
                        model: &rebuilt,
                        admits: &admits,
                    },
                    domain,
                    numerical,
                    None,
                )
            },
        )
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
    // The ranking table's rate bounds now include Û (review of #130).
    if artifact.far_horizon.is_some() {
        artifact.far_horizon = Some(qvi_runtime::FarHorizon::from_values(
            &artifact.value,
            artifact.restricted_value.as_ref(),
            artifact.gated_value.as_ref().map(|u| &u.value),
        )?);
    }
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
            &|domain, numerical| {
                let rebuilt = match rebuild {
                    Some(build) => build(domain)?,
                    None => artifact.model.clone(),
                };
                let gated_model = qvi::Gated::new(
                    &rebuilt,
                    &artifact.value,
                    restricted,
                    gated.admission_bound,
                    review,
                    &artifact.baseline_action,
                    &risk,
                )?;
                qvi::solve(&gated_model, domain, numerical, None)
            },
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
/// Rebuild the physical model on numerical domains whose boundary may
/// define coefficients (for example a tapered quote edge).
#[cfg(any(feature = "offline-model-tools", test))]
pub fn estimate_errors_with(
    model: &Model,
    rebuild: &dyn Fn(&qvi::Domain) -> Result<Model>,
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
        &|domain, numerical| qvi::solve(&rebuild(domain)?, domain, numerical, None),
    )
}
#[cfg(any(feature = "offline-model-tools", test))]
fn estimate_model_errors(
    model: &impl qvi::InformationModel,
    risk_axes: &std::collections::BTreeSet<usize>,
    value: &qvi::ValueFunction,
    options: &qvi::Options,
    maximum_review_seconds: f64,
    estimation: &ErrorEstimation,
    solve_on: &dyn Fn(&qvi::Domain, &qvi::Options) -> Result<qvi::ValueFunction>,
) -> Result<qvi::ErrorBudget> {
    use qvi::{ErrorSource, ErrorTerm};
    let richardson = 1.0 / (1.0 - 2_f64.powf(-ASSUMED_CONVERGENCE_ORDER));
    let base = &value.domain;
    let nodes = base.size()?;
    let base_points = base.nodes()?;
    let change = |other: &qvi::ValueFunction, points: &[qvi::State], what: &str| {
        value_change(value, other, points)?.ok_or_else(|| {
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
    let fine = solve_on(&refined, options)?;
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
    let finer = solve_on(base, &halved)?;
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
            wide.axes[a] = widened_axis(&wide.axes[a]);
        }
        wide.size()
            .map_err(|e| format!("state truncation error estimate: {e}"))?;
        let widened = solve_on(&wide, options)?;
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
        action_restriction: estimation.action_restriction.simple("action_restriction")?,
        belief_compression: estimation.belief_compression.simple("belief_compression")?,
        statistical: estimation.statistical.simple("statistical")?,
        structural: estimation.structural.simple("structural")?,
        event_tail: match &estimation.event_tail {
            Estimate::Computed {
                computed: ComputedTerm::MultiEventStep,
            } => {
                let scale = value
                    .slices
                    .iter()
                    .flat_map(|s| s.value.iter().zip(&s.supported))
                    .filter(|(_, ok)| **ok)
                    .fold(0.0_f64, |m, (v, _)| m.max(v.abs()));
                let bound = value.multi_event_bound;
                Some(ErrorTerm {
                    money: bound.max(64.0 * f64::EPSILON * scale.max(f64::MIN_POSITIVE)),
                    source: ErrorSource::MultiEventStep { bound },
                })
            }
            other => other.simple("event_tail")?,
        },
        online_step: Some(online_step),
    };
    budget.validate()?;
    Ok(budget)
}
/// Axes the truncation estimate widens: every axis that is not complete
/// by construction (posterior simplex, path-risk resources).
pub fn truncated_axes(model: &Model, domain: &qvi::Domain) -> Vec<usize> {
    let risk_axes: std::collections::BTreeSet<_> =
        model.risk_budgets.iter().map(|b| b.axis).collect();
    (domain.simplex_prefix..domain.axes.len())
        .filter(|a| !risk_axes.contains(a))
        .collect()
}
/// `axis` widened on both sides by a quarter of its cells (at least one),
/// with the spacing of its edge cells.
pub fn widened_axis(axis: &[f64]) -> Vec<f64> {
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
    next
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
type EdgeDisplacements<'a> = std::collections::BTreeMap<(usize, &'a str, &'a str), (i8, f64)>;
impl Program {
    pub fn model(&self) -> Result<Model> {
        self.model_on(&self.domain)
    }
    /// The model on `domain`: [`Program::model`] unless an edge taper
    /// follows the domain's axis ends.
    pub fn model_on(&self, domain: &qvi::Domain) -> Result<Model> {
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
            hypotheses: self.hypotheses.clone(),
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
        let (displacement, edge_displacement) = self.adverse_selection_factors(&model)?;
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
        self.attach_edge_wealth(&mut model, &edge_displacement)?;
        for attachment in &self.memory {
            belief_qvi::attach_hawkes_memory(
                flow_mut(&mut model, attachment.mode, &attachment.flow)?,
                &attachment.parameters,
                &attachment.axes,
                &attachment.received_marks,
            )?;
        }
        for &axis in &self.edge_taper {
            let values = domain
                .axes
                .get(axis)
                .ok_or("edge taper axis outside the domain")?;
            if axis < self.hidden_states - 1 || values.len() < 2 {
                return Err("edge taper on a posterior or degenerate axis".into());
            }
            let factor = edge_taper(axis, values[0], values[values.len() - 1], self.dimension)?;
            for mode in &mut model.modes {
                for flow in &mut mode.flows {
                    flow.drift[axis] = times(&flow.drift[axis], &factor);
                    flow.variance[axis] = times(&flow.variance[axis], &factor);
                    // A common factor moving this axis slows as a whole, so
                    // its coordinates keep moving together.
                    for common in &mut flow.factors {
                        if common.loadings[axis] != 0.0 {
                            common.variance = times(&common.variance, &factor);
                        }
                    }
                }
            }
        }
        model.validate()?;
        Ok(model)
    }
    /// Execution catalog modes (inventories) of an edge-wealth program.
    fn catalog_modes(&self) -> Result<Vec<super::parametric::CatalogMode>> {
        let catalog = self
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .ok_or("edge wealth requires the execution catalog")?;
        let contract = self
            .contract
            .as_ref()
            .ok_or("edge wealth requires the contract units")?;
        let modes = catalog.modes(contract.units().lot)?;
        if modes.len() != self.modes.len() {
            return Err("edge wealth: program modes are not the execution catalog".into());
        }
        Ok(modes)
    }
    /// Compiles [`Program::edge_wealth`] and [`Program::edge_accounting`]
    /// into the model (see [`EdgeWealthAttachment`]).
    fn attach_edge_wealth(
        &self,
        model: &mut Model,
        displacement: &EdgeDisplacements<'_>,
    ) -> Result<()> {
        if self.edge_wealth.is_empty() && self.edge_accounting.is_none() {
            return Ok(());
        }
        let accounting = self
            .edge_accounting
            .as_ref()
            .ok_or("edge wealth requires edge_accounting")?;
        let (low, high) = (accounting.minimum_mark_ticks, accounting.maximum_mark_ticks);
        if !(low.is_finite() && high.is_finite() && low > 0.0 && high >= low)
            || !accounting.drift_bound_ticks_per_second.is_finite()
            || accounting.drift_bound_ticks_per_second < 0.0
            || !accounting.exit_ticks.is_finite()
            || accounting.exit_ticks < 0.0
        {
            return Err("invalid edge accounting".into());
        }
        let contract = self
            .contract
            .as_ref()
            .ok_or("edge wealth requires the contract")?;
        let schedule = contract
            .fee_schedule
            .as_ref()
            .ok_or("edge wealth requires the contract fee schedule")?;
        let rate = |liquidity: super::wealth::Liquidity| {
            let millibp = match liquidity {
                super::wealth::Liquidity::Maker => schedule.maker_fee_millibp,
                super::wealth::Liquidity::Taker => schedule.taker_fee_millibp,
            };
            millibp as f64 / crate::contracts::FEE_RATE_DENOMINATOR as f64
        };
        let tick_lot = contract.notional(contract.units().tick, contract.units().lot)? as f64
            / 10_f64.powi(i32::from(contract.money_decimals));
        let modes = self.catalog_modes()?;
        let dimension = self.dimension;
        let mut seen = std::collections::BTreeSet::new();
        for attachment in &self.edge_wealth {
            if attachment.paths.is_empty()
                || !seen.insert((attachment.mode, &attachment.flow, &attachment.label))
                || self.joint_wealth.iter().any(|a| {
                    a.mode == attachment.mode
                        && a.flow == attachment.flow
                        && a.label == attachment.label
                })
            {
                return Err("empty or duplicate edge wealth attachment".into());
            }
            let flow = flow_mut(model, attachment.mode, &attachment.flow)?;
            let observations = if let Some(batch) = &mut flow.scheduled {
                &mut batch.observations
            } else {
                &mut flow.observations
            };
            let mark = observations
                .iter_mut()
                .find(|m| m.label == attachment.label)
                .ok_or("edge wealth label missing")?;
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
            let q = modes[attachment.mode].inventory_lots;
            let q_next = modes
                .get(mark.reset.mode)
                .ok_or("edge wealth destination outside the catalog")?
                .inventory_lots;
            for path in &attachment.paths {
                let mut reward = Affine {
                    intercept: 0.0,
                    coefficients: vec![0.0; dimension],
                    nonlinear: vec![],
                };
                let mut moved = 0i64;
                for fill in &path.fills {
                    let feature = fill
                        .edge_axis
                        .checked_sub(self.hidden_states - 1)
                        .and_then(|i| self.binding.features.get(i));
                    if !matches!(feature, Some(qvi_runtime::Feature::QuoteEdge { side, .. }) if *side == fill.side)
                        || fill.lots <= 0
                        || ![-1, 1].contains(&fill.side)
                    {
                        return Err("edge fill must bind the quote edge of its own side".into());
                    }
                    let lots = fill.lots as f64;
                    if fill.edge_offset_ticks < 0 {
                        return Err("edge fill offset behind the axis must be nonnegative".into());
                    }
                    let offset = fill.edge_offset_ticks as f64;
                    reward.coefficients[fill.edge_axis] += lots * tick_lot;
                    reward.intercept += lots * tick_lot * offset;
                    // Proportional fee on a bound of the fill price
                    // p = mark - side * edge.
                    let r = rate(fill.liquidity);
                    let mark_bound = if r >= 0.0 { high } else { low };
                    reward.intercept -= r * lots * tick_lot * mark_bound;
                    reward.coefficients[fill.edge_axis] +=
                        r * lots * tick_lot * f64::from(fill.side);
                    reward.intercept += r * lots * tick_lot * f64::from(fill.side) * offset;
                    moved = moved
                        .checked_add(i64::from(fill.side) * fill.lots)
                        .ok_or("edge wealth inventory overflow")?;
                }
                if q.checked_add(moved) != Some(q_next) {
                    return Err("edge wealth path and catalog inventory transition disagree".into());
                }
                if let Some((side, bp)) = displacement.get(&(
                    attachment.mode,
                    attachment.flow.as_str(),
                    attachment.label.as_str(),
                )) {
                    let per_mark = q_next as f64 * f64::from(*side) * bp / 10_000.0 * tick_lot;
                    reward.intercept += (per_mark * low).min(per_mark * high);
                }
                let rate_entry = mark
                    .kernel
                    .get_mut(path.source)
                    .and_then(|r| r.get_mut(path.destination))
                    .ok_or("edge path source/destination outside joint schema")?;
                let wealth = mark
                    .wealth
                    .get_mut(path.source)
                    .and_then(|r| r.get_mut(path.destination))
                    .ok_or("edge reward source/destination outside joint schema")?;
                if attachment.paths.len() == 1 {
                    // One path on an empty transition: its rate and its
                    // reward (the intensity-weighted mean of one path is
                    // the path's own reward).
                    *rate_entry = path.weight.clone();
                    *wealth = reward;
                } else {
                    belief_qvi::combine_transition(
                        rate_entry,
                        wealth,
                        path.weight.clone(),
                        reward,
                    )?;
                }
            }
        }
        // Drift bound and the terminal close, on every mode. The close at
        // T counts every live and in-flight order as possibly filling
        // during its cancel (`edge_close_out_costs`).
        let closes = self.edge_close_out_costs()?;
        for (m, mode) in model.modes.iter_mut().enumerate() {
            let q = modes[m].inventory_lots.unsigned_abs() as f64;
            for flow in &mut mode.flows {
                for w in &mut flow.wealth_rate {
                    w.intercept -= q * accounting.drift_bound_ticks_per_second * tick_lot;
                }
            }
            for t in &mut mode.terminal {
                t.intercept -= closes[m];
            }
        }
        Ok(())
    }
    /// Money of one tick on one lot.
    pub fn edge_tick_lot(&self) -> Result<f64> {
        let contract = self
            .contract
            .as_ref()
            .ok_or("edge wealth requires the contract")?;
        Ok(
            contract.notional(contract.units().tick, contract.units().lot)? as f64
                / 10_f64.powi(i32::from(contract.money_decimals)),
        )
    }
    /// Close-out cost at T of every catalog mode (review of #132, item 7):
    /// the worst reachable inventory — the inventory plus every remaining
    /// bid or minus every remaining ask, a pending amend at its larger
    /// quantity, a held post at the largest size — closed by a taker exit
    /// `exit_ticks` from the mark at the contract's taker fee at the mark's
    /// upper bound. Live and in-flight orders may fill while their cancel
    /// is in flight, so the position closed is not only the current one.
    pub fn edge_close_out_costs(&self) -> Result<Vec<f64>> {
        use super::parametric::{CommandKind, OrderPending, SideState};
        use crate::engine::CommandStatus;
        let accounting = self
            .edge_accounting
            .as_ref()
            .ok_or("edge wealth requires edge_accounting")?;
        let contract = self
            .contract
            .as_ref()
            .ok_or("edge wealth requires the contract")?;
        let schedule = contract
            .fee_schedule
            .as_ref()
            .ok_or("edge wealth requires the contract fee schedule")?;
        let taker = (schedule.taker_fee_millibp as f64
            / crate::contracts::FEE_RATE_DENOMINATOR as f64)
            .max(0.0);
        let tick_lot = self.edge_tick_lot()?;
        let largest = self
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .and_then(|c| c.order_lots.iter().copied().max())
            .unwrap_or(0);
        self.catalog_modes()?
            .iter()
            .map(|mode| {
                let (mut bids, mut asks) = (0_i64, 0_i64);
                for (side, state) in &mode.sides {
                    let open = match state {
                        SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Amend { new_total_lots, .. },
                            ..
                        } => (*total_lots).max(*new_total_lots) - filled_lots,
                        SideState::Order {
                            total_lots,
                            filled_lots,
                            ..
                        } => total_lots - filled_lots,
                        SideState::Orphan(CommandKind::Post, CommandStatus::Waiting) => largest,
                        _ => 0,
                    };
                    if *side > 0 {
                        bids += open;
                    } else {
                        asks += open;
                    }
                }
                let q = mode.inventory_lots;
                let worst = q.abs().max((q + bids).abs()).max((q - asks).abs()) as f64;
                let p = accounting.failed_exit_probability;
                if !(0.0..=1.0).contains(&p)
                    || !(accounting.failed_exit_ticks.is_finite()
                        && accounting.failed_exit_ticks >= 0.0
                        && (p == 0.0 || accounting.failed_exit_ticks >= accounting.exit_ticks))
                {
                    return Err("invalid failed-exit branch".into());
                }
                // Conservative worst-case bound: we cannot bound the true
                // post-T joint price/fill/liquidation path, so use the
                // failure-branch ticks rather than an expected value that
                // presumes a calibrated failure probability we cannot validate
                // from public data alone (§4.2, §6.5).
                let exit = accounting.failed_exit_ticks.max(accounting.exit_ticks);
                Ok(worst * tick_lot * (exit + taker * accounting.maximum_mark_ticks))
            })
            .collect()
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
    #[allow(clippy::type_complexity)]
    fn adverse_selection_factors(
        &self,
        model: &Model,
    ) -> Result<(
        std::collections::BTreeMap<(usize, &str, &str), f64>,
        EdgeDisplacements<'_>,
    )> {
        let mut factors = std::collections::BTreeMap::new();
        let mut edge = EdgeDisplacements::new();
        let Some(adverse) = &self.adverse_selection else {
            return Ok((factors, edge));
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
            .position(|f| matches!(f, qvi_runtime::Feature::MarkPrice));
        for reset in &adverse.resets {
            let factor = 1.0 + f64::from(reset.side) * reset.displacement_bp / 10_000.0;
            if !matches!(reset.side, 1 | -1)
                || !reset.displacement_bp.is_finite()
                || !(factor > 0.0 && factor.is_finite())
            {
                return Err("invalid adverse selection reset".into());
            }
            if self
                .edge_wealth
                .iter()
                .any(|a| a.mode == reset.mode && a.flow == reset.flow && a.label == reset.label)
            {
                if edge
                    .insert(
                        (reset.mode, reset.flow.as_str(), reset.label.as_str()),
                        (reset.side, reset.displacement_bp),
                    )
                    .is_some()
                {
                    return Err("duplicate adverse selection reset".into());
                }
                continue;
            }
            let axis = self.hidden_states - 1
                + feature.ok_or("adverse selection needs the official mark feature")?;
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
        Ok((factors, edge))
    }
    /// A release that can send commands books adverse selection for every
    /// maker fill: each joint wealth attachment with a maker leg needs a
    /// reset of its (mode, flow, label) on the side of its maker legs.
    #[cfg(feature = "offline-model-tools")]
    fn check_adverse_selection_coverage(&self) -> Result<()> {
        if self.modes.iter().all(|m| m.interventions.is_empty()) {
            return Ok(());
        }
        let resets = self
            .adverse_selection
            .as_ref()
            .map(|a| a.resets.as_slice())
            .unwrap_or_default();
        let joint = self.joint_wealth.iter().map(|a| {
            let sides: std::collections::BTreeSet<i8> = a
                .paths
                .iter()
                .flat_map(|p| &p.fills)
                .filter(|f| matches!(f.liquidity, Some(super::wealth::Liquidity::Maker)))
                .map(|f| f.side)
                .collect();
            (a.mode, &a.flow, &a.label, sides)
        });
        let edge = self.edge_wealth.iter().map(|a| {
            let sides: std::collections::BTreeSet<i8> = a
                .paths
                .iter()
                .flat_map(|p| &p.fills)
                .filter(|f| matches!(f.liquidity, super::wealth::Liquidity::Maker))
                .map(|f| f.side)
                .collect();
            (a.mode, &a.flow, &a.label, sides)
        });
        for (mode, flow, label, sides) in joint.chain(edge) {
            if sides.is_empty() {
                continue;
            }
            let reset = resets
                .iter()
                .find(|r| r.mode == mode && &r.flow == flow && &r.label == label);
            match reset {
                Some(r) if sides.len() == 1 && sides.contains(&r.side) => {}
                Some(_) => {
                    return Err(format!(
                        "adverse selection reset side differs from the maker fills of {label}"
                    ));
                }
                None => {
                    return Err(format!(
                        "release that can send commands lacks adverse selection for maker fill label {label}"
                    ));
                }
            }
        }
        Ok(())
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
            if self.clock.is_some() {
                return Err(
                    "risk-capable release requires a fixed absolute terminal T, not a rolling clock"
                        .into(),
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
            for qualification in &artifact.action_qualifications {
                if qualification.valid_from_ns as f64 / 1_000_000_000.0 > self.numerical.start
                    || qualification.valid_until_ns < self.expires_ns
                {
                    return Err(format!(
                        "action qualification {}:{} does not cover the value window through T",
                        qualification.mode, qualification.action_id
                    ));
                }
            }
            let terminal = artifact
                .value
                .slices
                .first()
                .ok_or("risk-capable release has no terminal value slice")?
                .time;
            if terminal != self.expires_ns as f64 / 1_000_000_000.0 {
                return Err(
                    "risk-capable release terminal value slice must equal its absolute authorization expiry"
                        .into(),
                );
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
    #[cfg(feature = "offline-model-tools")]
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
        self.check_risk_release(&compiled.artifact)?;
        let simple = |e: &Estimate| -> Estimate {
            match e {
                // Computed by every value's own error estimate.
                Estimate::Computed {
                    computed: ComputedTerm::MultiEventStep,
                } => e.clone(),
                Estimate::Computed { .. } | Estimate::Perturbation { .. } => Estimate::Unknown {
                    unknown: "computed below".into(),
                },
                other => other.clone(),
            }
        };
        let declared = ErrorEstimation {
            maximum_nodes: estimation.maximum_nodes,
            action_restriction: simple(&estimation.action_restriction),
            belief_compression: simple(&estimation.belief_compression),
            statistical: simple(&estimation.statistical),
            structural: simple(&estimation.structural),
            event_tail: simple(&estimation.event_tail),
        };
        let mut budget = estimate_errors_with(
            &compiled.artifact.model,
            &|domain| self.model_on(domain),
            &compiled.artifact.value,
            &self.numerical,
            self.maximum_review_seconds,
            &declared,
        )?;
        let program_hash = compiled.program_hash.clone();
        let named = [
            ("action_restriction", &estimation.action_restriction),
            ("belief_compression", &estimation.belief_compression),
            ("statistical", &estimation.statistical),
            ("structural", &estimation.structural),
            ("event_tail", &estimation.event_tail),
        ];
        for (name, estimate) in named {
            let term = match estimate {
                Estimate::Computed {
                    computed: ComputedTerm::MultiEventStep,
                } if name == "event_tail" => continue,
                Estimate::Computed {
                    computed: ComputedTerm::HorizonDoubling,
                } if name == "event_tail" => Some(self.horizon_doubling(&compiled, &program_hash)?),
                Estimate::Perturbation { perturbation } if name == "statistical" => {
                    Some(self.parameter_perturbation(&compiled, perturbation)?)
                }
                Estimate::Computed { .. } | Estimate::Perturbation { .. } => {
                    return Err(format!("{name} error cannot be computed that way"));
                }
                _ => continue,
            };
            match name {
                "statistical" => budget.statistical = term,
                _ => budget.event_tail = term,
            }
        }
        // A tapered axis stops at its mesh ends by construction: its exit
        // probability is zero only because of the taper, so the truncation
        // term is not an evidence-backed certificate (review of #132, item
        // 2). Unknown for V̂, Ŵ and Û alike.
        let tapered = !self.edge_taper.is_empty();
        if tapered {
            budget.state_truncation = None;
        }
        budget.validate()?;
        compiled.artifact.value.error = budget;
        estimate_related_errors(
            &mut compiled.artifact,
            &self.numerical,
            &declared,
            Some(&|domain| self.model_on(domain)),
        )?;
        if tapered {
            if let Some(w) = &mut compiled.artifact.restricted_value {
                w.error.state_truncation = None;
            }
            if let Some(u) = &mut compiled.artifact.gated_value {
                u.value.error.state_truncation = None;
            }
        }
        compiled.artifact.validate()?;
        Ok(compiled)
    }
    /// Largest value change and its scale (largest |value|) over the
    /// released window, against `other`.
    #[cfg(feature = "offline-model-tools")]
    fn window_change(
        value: &qvi::ValueFunction,
        other: &qvi::ValueFunction,
        what: &str,
    ) -> Result<(f64, usize, f64)> {
        let points = value.domain.nodes()?;
        let (change, compared) = value_change(value, other, &points)?.ok_or_else(|| {
            format!("{what} error estimate unavailable: value support changes or is empty")
        })?;
        let scale = value
            .slices
            .iter()
            .flat_map(|s| s.value.iter().zip(&s.supported))
            .filter(|(_, ok)| **ok)
            .fold(0.0_f64, |m, (v, _)| m.max(v.abs()));
        Ok((change, compared, scale))
    }
    /// A positive amount: `amount`, or the rounding level of the values
    /// when the measured change is exactly zero (a declared term must be
    /// positive; zero would read as an unknown written as zero).
    #[cfg(feature = "offline-model-tools")]
    fn positive(amount: f64, scale: f64) -> f64 {
        amount.max(64.0 * f64::EPSILON * scale.max(f64::MIN_POSITIVE))
    }
    /// `event_tail` of a receding-horizon program: re-solve on a horizon
    /// twice as long and compare on the released window.
    #[cfg(feature = "offline-model-tools")]
    fn horizon_doubling(&self, compiled: &Compiled, program_hash: &str) -> Result<qvi::ErrorTerm> {
        if self.clock.is_none() {
            // A fixed-T window ends at T itself: no horizon is truncated,
            // but that does not make the step's multi-event error vanish
            // (review of #131): that is `ComputedTerm::MultiEventStep`.
            return Err(
                "fixed absolute T: event_tail is computed as multi_event_step, not horizon doubling"
                    .into(),
            );
        }
        let mut long = self.numerical.clone();
        long.end += self.numerical.end - self.numerical.start;
        long.maximum_steps = long
            .maximum_steps
            .checked_mul(2)
            .ok_or("doubled horizon capacity overflow")?;
        let longer = qvi::solve(&compiled.artifact.model, &self.domain, &long, None)?;
        let (change, compared, scale) =
            Self::window_change(&compiled.artifact.value, &longer, "horizon doubling")?;
        Ok(qvi::ErrorTerm {
            money: Self::positive(TRUNCATION_FACTOR * change, scale),
            source: qvi::ErrorSource::Declared {
                evidence_sha256: program_hash.to_owned(),
                description: format!(
                    "computed by compile_release: horizon {} s re-solved on {} s; largest value \
                     change on the released decision window {change:e} over {compared} points, \
                     times {TRUNCATION_FACTOR} (each further doubling assumed to change at most \
                     half as much); evidence is the program hash; re-checked by rebuilding",
                    self.numerical.end - self.numerical.start,
                    long.end - long.start
                ),
            },
        })
    }
    /// `statistical`: re-solves at the fitted parameters moved by `z`
    /// standard errors (see [`Perturbation`]).
    #[cfg(feature = "offline-model-tools")]
    fn parameter_perturbation(
        &self,
        compiled: &Compiled,
        perturbation: &Perturbation,
    ) -> Result<qvi::ErrorTerm> {
        let hex = perturbation.evidence_sha256.len() == 64
            && perturbation
                .evidence_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit());
        if !hex
            || !(perturbation.z.is_finite() && perturbation.z > 0.0)
            || !(perturbation.fill_rate_relative_se.is_finite()
                && perturbation.fill_rate_relative_se >= 0.0)
            || perturbation
                .drift_mean_se_ticks
                .iter()
                .any(|(a, se)| *a >= self.dimension || !(se.is_finite() && *se >= 0.0))
            || perturbation.description.trim().is_empty()
            || self.edge_wealth.is_empty()
        {
            return Err("invalid statistical perturbation".into());
        }
        let constant = |c: f64| Affine {
            intercept: c,
            coefficients: vec![0.0; self.dimension],
            nonlinear: vec![],
        };
        let mut total = 0.0;
        let mut scale: f64 = 0.0;
        let mut parts = Vec::new();
        // Group 1: fill intensities.
        let mut group = 0.0_f64;
        for sign in [1.0, -1.0] {
            let factor =
                (1.0 + sign * perturbation.z * perturbation.fill_rate_relative_se).max(0.0);
            let mut moved = self.clone();
            // Every slice, so the base window's times are all covered.
            moved.clock = None;
            for attachment in &mut moved.edge_wealth {
                for path in &mut attachment.paths {
                    path.weight = times(&path.weight, &constant(factor));
                }
            }
            let other = moved.value_only()?;
            let (c, _, s) = Self::window_change(&compiled.artifact.value, &other, "statistical")?;
            group = group.max(c);
            scale = scale.max(s);
        }
        total += group;
        parts.push(format!(
            "fill intensity ±{}·{}: {group:e}",
            perturbation.z, perturbation.fill_rate_relative_se
        ));
        // Group 2 and on: the mean of each listed mean-reverting axis.
        for (axis, se) in &perturbation.drift_mean_se_ticks {
            let mut group = 0.0_f64;
            for sign in [1.0, -1.0] {
                let delta = sign * perturbation.z * se;
                let mut moved = self.clone();
                moved.clock = None;
                // Every slice, so the base window's times are all covered.
                moved.clock = None;
                for mode in &mut moved.modes {
                    for flow in &mut mode.flows {
                        let drift = &mut flow.drift[*axis];
                        let slope = drift.coefficients[*axis];
                        if slope < 0.0 {
                            drift.intercept -= slope * delta;
                        }
                    }
                }
                let other = moved.value_only()?;
                let (c, _, s) =
                    Self::window_change(&compiled.artifact.value, &other, "statistical")?;
                group = group.max(c);
                scale = scale.max(s);
            }
            total += group;
            parts.push(format!(
                "mean of axis {axis} ±{}·{se}: {group:e}",
                perturbation.z
            ));
        }
        Ok(qvi::ErrorTerm {
            money: Self::positive(total, scale),
            source: qvi::ErrorSource::Declared {
                evidence_sha256: perturbation.evidence_sha256.clone(),
                description: format!(
                    "computed by compile_release: re-solved at the fitted parameters moved by \
                     z standard errors, largest value change on the released window per group \
                     summed ({}); {}; re-checked by rebuilding",
                    parts.join("; "),
                    perturbation.description
                ),
            },
        })
    }
    /// The value of `model` (this program's) on its domain and options:
    /// adaptive refinement when declared, the receding clock's released
    /// slices only when it has one. Shared by `compile` and the error-term
    /// re-solves, which need the value alone.
    #[cfg(feature = "offline-model-tools")]
    fn solved(&self, model: &Model) -> Result<(qvi::ValueFunction, Option<RefinementReport>)> {
        let (mut value, refinement) = if let Some(options) = &self.refinement {
            let result = qvi::solve_adaptive(model, &self.domain, &self.numerical, options)?;
            let report = RefinementReport {
                rounds: result.rounds,
                last_grid_change: result.last_grid_change,
                stabilized: result.stabilized,
            };
            (result.value, Some(report))
        } else {
            (
                qvi::solve(model, &self.domain, &self.numerical, None)?,
                None,
            )
        };
        if let Some(clock) = &self.clock {
            // Only the slices an online decision reads: from the decision
            // time (the earliest slice) to the first slice at least one
            // review bound later.
            if clock.decision_time != self.numerical.start
                || !(self.maximum_review_seconds.is_finite() && self.maximum_review_seconds > 0.0)
                || self.numerical.end - self.numerical.start < self.maximum_review_seconds
            {
                return Err(
                    "receding-horizon clock must decide at numerical.start, with a horizon of at \
                     least maximum_review_seconds"
                        .into(),
                );
            }
            let reach = clock.decision_time + self.maximum_review_seconds;
            let keep = value
                .slices
                .iter()
                .rposition(|s| s.time >= reach)
                .ok_or("receding-horizon clock: no slice covers the review bound")?;
            value.slices.drain(..keep);
        }
        Ok((value, refinement))
    }
    /// The value function alone (no no-new-risk or gated value): what an
    /// error-term re-solve compares with the released value. A moved
    /// program's full compile would also solve its gate baselines, which the
    /// comparison never reads, at the same cost and memory again.
    #[cfg(feature = "offline-model-tools")]
    pub fn value_only(&self) -> Result<qvi::ValueFunction> {
        let model = self.model()?;
        Ok(self.solved(&model)?.0)
    }
    /// A positive error term from re-solving `variants` (programs that
    /// differ from this one only in the assumption the term measures:
    /// queue position, latency, a wider action set) and comparing each with
    /// `base`, the released value, over its whole window: the largest
    /// change over the variants. Every variant is solved on all slices so
    /// the base window's times are covered.
    #[cfg(feature = "offline-model-tools")]
    pub fn resolve_change(
        &self,
        base: &qvi::ValueFunction,
        variants: &[Program],
        what: &str,
    ) -> Result<f64> {
        if variants.is_empty() {
            return Err(format!("{what}: no variant to re-solve"));
        }
        let (mut change, mut scale) = (0.0_f64, 0.0_f64);
        for variant in variants {
            let mut moved = variant.clone();
            moved.clock = None;
            let other = moved.value_only()?;
            let (c, _, s) = Self::window_change(base, &other, what)?;
            change = change.max(c);
            scale = scale.max(s);
        }
        Ok(Self::positive(change, scale))
    }
    /// Compile with every error term unknown (an offline artifact that cannot
    /// add risk). Releases go through [`Program::compile_release`].
    #[cfg(feature = "offline-model-tools")]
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
        if self.refinement.is_some() && (!self.edge_taper.is_empty() || self.clock.is_some()) {
            return Err(
                "adaptive refinement moves the domain an edge taper or clock is tied to".into(),
            );
        }
        let (value, refinement) = self.solved(&model)?;
        let mut artifact = qvi_runtime::Artifact {
            execution: self.execution.clone(),
            contract_hash: self
                .contract
                .as_ref()
                .map(super::controller::fingerprint)
                .transpose()?,
            model,
            action_qualifications: self.action_qualifications.clone(),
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
            clock: self.clock.clone(),
            far_horizon: None,
            action_support: self.action_support.clone(),
            identity_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
            qualified_cache: std::sync::OnceLock::new(),
        };
        // The gate's no-new-risk baseline (T06 defect 2): the same problem
        // with only the actions that add no risk, solved on the released
        // mesh. Not needed when no action can add risk (it would be the
        // value itself and the gate never consults it).
        if artifact.can_add_risk()? {
            artifact.restricted_value = Some(artifact.solve_restricted(&self.numerical)?);
        }
        // A fixed-T release carries the certified long-run rate bounds that
        // admit decisions before its window (`qvi_runtime::FarHorizon`).
        if artifact.clock.is_none() {
            artifact.far_horizon = Some(qvi_runtime::FarHorizon::from_values(
                &artifact.value,
                artifact.restricted_value.as_ref(),
                None,
            )?);
        }
        artifact.validate()?;
        Ok(Compiled {
            program_hash: super::controller::fingerprint(self)?,
            artifact,
            refinement,
        })
    }
}
#[cfg(test)]
mod estimate_serde_tests {
    use super::*;
    #[test]
    fn every_estimate_form_round_trips() {
        let p = serde_json::json!({"perturbation": {"z": 2.0, "fill_rate_relative_se": 0.01,
            "drift_mean_se_ticks": [[0, 0.06]], "evidence_sha256": "f".repeat(64), "description": "d"}});
        let e: std::result::Result<Estimate, _> = serde_json::from_value(p.clone());
        let direct: std::result::Result<Perturbation, _> =
            serde_json::from_value(p["perturbation"].clone());
        assert!(direct.is_ok(), "{direct:?}");
        assert!(e.is_ok(), "{e:?}");
        // From bytes too (arbitrary_precision numbers).
        let bytes = serde_json::to_vec(&p).unwrap();
        let read: Estimate = serde_json::from_slice(&bytes).unwrap();
        assert!(matches!(read, Estimate::Perturbation { .. }));
        let declared = br#"{"money": 1e-3, "evidence_sha256": "ab", "description": "d"}"#;
        let read: Estimate = serde_json::from_slice(declared).unwrap();
        assert!(matches!(read, Estimate::Declared(_)));
        assert!(serde_json::from_slice::<Estimate>(br#"{"money": 1}"#).is_err());
    }
}
