//! Compile an observed-mark/local-execution law and its continuation artifact.
//! No full-market latent event or L3 queue reconstruction is accepted here.
use super::{
    belief_qvi::{self, Affine, FlowSpec, Mode, Model, RiskBudget},
    hawkes::{Mark, Parameters},
    identity::Identity,
    qvi, qvi_runtime,
};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Each row describes local queue/execution uncertainty conditional on one
/// received joint mark. Wealth belongs to the same row; no independent fill or
/// price predictor is attached after compilation.
pub type Flow = FlowSpec;

/// Closure used to rebuild a model for error estimation on a domain.
pub type ModelRebuild<'a> = dyn Fn(&qvi::Domain) -> Result<Model> + Sync + 'a;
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
/// - Every terminal value is the close of the position against the mark,
///   u(T, q) = X_close(q) − q·m = −|q| · tick_lot · (c(|q|) + taker rate ·
///   maximum_mark_ticks): the position is swept at the horizon at an
///   average `c(|q|)` ticks per lot from the mark (`close_ticks`, measured
///   on the recorded depth, a conservative quantile) and pays the
///   contract's taker fee. c is nondecreasing in |q| (a larger sweep
///   reaches deeper levels) and the close cost E(k) = k·c(k) is convex in
///   k (both checked: a nondecreasing c alone does not make k·c(k)
///   convex); every reachable |q| needs its entry (no interpolation, no
///   linear default).
/// - A mode with a live order whose remainder can still fill also loses
///   `pending.fill_rate_per_second · pending.confirm_seconds · tick_lot ·
///   max(0, E'(|q + side|) − E'(|q|))` per such order, E'(k) = k·(c(k) +
///   taker · maximum_mark_ticks): the order can fill before the cancel
///   that closes the session is confirmed (design 4.2: residual orders are
///   resolved first), adding one lot at the table's marginal close cost.
///   The fill's passive edge is not credited (conservative). An order at
///   the catalog's inventory edge whose fill would leave the catalog is not
///   reachable (every post template's complete fill stays inside) and adds
///   nothing.
/// - With `margin`, every flow of a mode with q ≠ 0 loses the capital cost
///   `capital_rate_per_second · maintenance(notional(|q|))` (the bracket
///   schedule, `risk::maintenance`, at the upper mark bound), and a mode
///   whose maintenance exceeds `collateral_atoms` is refused: the inventory
///   domain (and the actions reaching it) must shrink below that bracket.
/// - `[minimum_mark_ticks, maximum_mark_ticks]` must cover the release's
///   official mark support (checked at build), so the fee and adverse
///   selection bounds hold online.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeAccounting {
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
    pub drift_bound_ticks_per_second: f64,
    /// Close cost per lot by inventory size, increasing `lots`.
    pub close_ticks: Vec<CloseCost>,
    pub pending: PendingExposure,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<MarginCost>,
    /// Signed lots filled but not yet notified, per catalog mode and joint
    /// hidden index (`execution_lift::ModeLift::unbooked_lots`): the
    /// physical inventory of hidden state h of mode m is the mode's plus
    /// `unbooked_lots[m][h]`, and both the drift bound and the terminal
    /// close are charged on it. Empty: every hidden state holds the mode's
    /// inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbooked_lots: Vec<Vec<i64>>,
}
/// Fills of a live order before the closing cancel is confirmed (see
/// [`EdgeAccounting`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingExposure {
    /// Upper bound of a live order's fill intensity, per second.
    pub fill_rate_per_second: f64,
    /// Time from the closing cancel to its confirmation, seconds.
    pub confirm_seconds: f64,
}
/// Exchange maintenance margin brackets (notional and amounts in money
/// atoms of the contract) and the capital cost of the margin held (see
/// [`EdgeAccounting`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarginCost {
    pub brackets: Vec<crate::risk::Bracket>,
    /// Money per money of maintenance margin per second.
    pub capital_rate_per_second: f64,
    /// Collateral available for maintenance, money atoms.
    pub collateral_atoms: i128,
}
impl EdgeAccounting {
    /// E'(k): close cost of `lots` including the taker fee on the mark
    /// bound, tick·lots.
    pub fn close_with_fee(&self, lots: u64, taker: f64) -> Result<f64> {
        if lots == 0 {
            return Ok(0.0);
        }
        let c = self
            .close_ticks
            .iter()
            .find(|c| c.lots.unsigned_abs() == lots)
            .ok_or_else(|| format!("no close cost for an inventory of {lots} lots"))?;
        Ok(lots as f64 * (c.ticks_per_lot + c.taker_share * taker * self.maximum_mark_ticks))
    }
    // NaN guards read as `!(finite && in range)`; clippy 1.94 (the MSRV)
    // folds them into one long negation.
    #[allow(clippy::nonminimal_bool)]
    fn validate(&self) -> Result<()> {
        let (low, high) = (self.minimum_mark_ticks, self.maximum_mark_ticks);
        let p = &self.pending;
        let total = |c: &CloseCost| c.lots as f64 * c.ticks_per_lot;
        // Convexity of E on consecutive sizes (E(0) = 0 before the first).
        let mut convex = true;
        let mut previous: Option<(f64, f64, f64)> = None; // (lots, E, slope)
        for c in &self.close_ticks {
            let (x0, e0, s0) = previous.unwrap_or((0.0, 0.0, f64::NEG_INFINITY));
            let slope = (total(c) - e0) / (c.lots as f64 - x0);
            convex &= slope >= s0 - 1e-9 * (1.0 + s0.abs());
            previous = Some((c.lots as f64, total(c), slope));
        }
        if !(low.is_finite() && high.is_finite() && low > 0.0 && high >= low)
            || !self.drift_bound_ticks_per_second.is_finite()
            || self.drift_bound_ticks_per_second < 0.0
            || self.close_ticks.iter().any(|c| {
                c.lots <= 0
                    || !c.ticks_per_lot.is_finite()
                    || c.ticks_per_lot < 0.0
                    || !(0.0..=1.0).contains(&c.taker_share)
            })
            || self
                .close_ticks
                .windows(2)
                .any(|w| w[1].lots <= w[0].lots || w[1].ticks_per_lot < w[0].ticks_per_lot)
            || !convex
            || !(p.fill_rate_per_second.is_finite() && p.fill_rate_per_second >= 0.0)
            || !(p.confirm_seconds.is_finite() && p.confirm_seconds >= 0.0)
        {
            return Err("invalid edge accounting".into());
        }
        if let Some(m) = &self.margin {
            if !(m.capital_rate_per_second.is_finite() && m.capital_rate_per_second >= 0.0)
                || m.collateral_atoms < 0
            {
                return Err("invalid margin cost".into());
            }
            crate::risk::maintenance(0, &m.brackets)?;
        }
        Ok(())
    }
}
/// The close of `lots` against the mark (see [`EdgeAccounting`]):
/// `ticks_per_lot` of price cost, and the share `taker_share` of the
/// close paid at the taker fee (1 for a sweep; for a passive exit the
/// probability that it times out and falls back to a sweep).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseCost {
    pub lots: i64,
    pub ticks_per_lot: f64,
    #[serde(default = "one")]
    pub taker_share: f64,
}
fn one() -> f64 {
    1.0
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
    /// where the edge is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_taper: Vec<usize>,
    /// Receding-horizon clock (see [`qvi_runtime::Clock`]): online
    /// decisions are taken at `decision_time` (which must be
    /// `numerical.start`) whatever the kernel clock, and only the slices an
    /// online decision reads are released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<qvi_runtime::Clock>,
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
    HorizonDoubling,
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
    /// Reviews a session of the release may make (its length over the
    /// review bound): the residual budget D is the largest greedy residual
    /// the build measures times this (`Artifact::residual_budget`). Absent,
    /// D is unknown and the release admits no new risk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_reviews: Option<u64>,
    /// States whose released decision is not identified (design 6.4): the
    /// optimal action differs between the queue-position bounds (Front and
    /// Back solves of the same grid). Online, a state whose interpolation
    /// stencil touches one of them takes no new risk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identification: Option<Identification>,
}
/// Unidentified mesh nodes (`Domain` node index) and the evidence file
/// they come from (`compare-queue-bounds`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identification {
    pub unidentified_nodes: Vec<usize>,
    pub evidence_sha256: String,
}
/// Largest |base − other| over `points` at every slice time of `base`:
/// [`qvi::largest_value_change`] without the same-model requirement, for a
/// comparison model that differs from the base only where the comparison
/// says (a moved edge taper, a longer horizon, perturbed parameters).
fn value_change(
    base: &qvi::ValueFunction,
    other: &qvi::ValueFunction,
    points: &[qvi::State],
) -> Result<Option<(f64, usize)>> {
    // Every (slice, point) pair, split across threads (`qvi::split_range`);
    // max and count do not depend on the split.
    let pairs = base.slices.len() * points.len();
    let parts = qvi::split_range(pairs, 128, &|range| {
        let mut largest: f64 = 0.0;
        let mut compared = 0;
        for k in range {
            let slice = &base.slices[k / points.len()];
            let point = &points[k % points.len()];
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
                (Err(a), Err(b)) if a.contains("value support") && b.contains("value support") => {}
                (Err(e), _) | (_, Err(e)) if e.contains("value support") => {
                    return Err(format!(
                        "value support differs at t={} mode {} {:?}: {e}",
                        slice.time, point.mode, point.coordinates
                    ));
                }
                (Err(e), _) | (_, Err(e)) => return Err(e),
            }
        }
        Ok((largest, compared))
    })?;
    let mut largest: f64 = 0.0;
    let mut compared = 0;
    for (part_largest, part_compared) in parts {
        largest = largest.max(part_largest);
        compared += part_compared;
    }
    Ok((compared > 0).then_some((largest, compared)))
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
fn estimate_related_errors(
    artifact: &mut qvi_runtime::Artifact,
    options: &qvi::Options,
    estimation: &ErrorEstimation,
    rebuild: Option<&ModelRebuild<'_>>,
) -> Result<()> {
    if let Some(error) = restricted_errors(artifact, options, estimation, rebuild)? {
        artifact
            .restricted_value
            .as_mut()
            .ok_or("restricted value vanished")?
            .error = error;
    }
    gated_errors(artifact, options, estimation, rebuild)
}
/// The error budget of the artifact's no-new-risk value, when it has one.
fn restricted_errors(
    artifact: &qvi_runtime::Artifact,
    options: &qvi::Options,
    estimation: &ErrorEstimation,
    rebuild: Option<&ModelRebuild<'_>>,
) -> Result<Option<qvi::ErrorBudget>> {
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
                qvi::solve_values(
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
        return Ok(Some(error));
    }
    Ok(None)
}
/// The gated value Û for the artifact's final budgets, with its own budget.
fn gated_errors(
    artifact: &mut qvi_runtime::Artifact,
    options: &qvi::Options,
    estimation: &ErrorEstimation,
    rebuild: Option<&ModelRebuild<'_>>,
) -> Result<()> {
    let review = artifact.maximum_review_seconds;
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
                qvi::solve_values(&gated_model, domain, numerical, None)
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
pub fn estimate_errors_with(
    model: &Model,
    rebuild: &(dyn Fn(&qvi::Domain) -> Result<Model> + Sync),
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
        &|domain, numerical| qvi::solve_values(&rebuild(domain)?, domain, numerical, None),
    )
}
/// An alternative of the released problem a computed declared term
/// re-solves (see `Program::alternatives`): `group` None for the doubled
/// horizon, Some(k) for perturbation group k.
struct Alternative {
    group: Option<usize>,
    program: Program,
}
/// (alternative group, (window change, compared points, scale)).
type GroupChange = (Option<usize>, (f64, usize, f64));
/// An alternative solved (values only): its model, V′ and W′, and the
/// window changes (change, compared points, scale) of the release's V and W
/// against them.
struct Solved {
    group: Option<usize>,
    model: Model,
    domain: qvi::Domain,
    numerical: qvi::Options,
    value: qvi::ValueFunction,
    restricted: Option<qvi::ValueFunction>,
    value_change: (f64, usize, f64),
    restricted_change: Option<(f64, usize, f64)>,
}
impl Solved {
    fn what(&self) -> &'static str {
        if self.group.is_none() {
            "horizon doubling"
        } else {
            "statistical"
        }
    }
}
/// The outcome of one of the independent estimates of
/// [`estimate_model_errors`], run concurrently.
enum Measured {
    /// (largest change, compared points) of a comparison re-solve.
    Change(f64, usize),
    /// The exit bound and the online step change of the value itself.
    Own(Option<qvi::ExitBound>, Option<(f64, usize)>),
}
fn estimate_model_errors(
    model: &(impl qvi::InformationModel + Sync),
    risk_axes: &std::collections::BTreeSet<usize>,
    value: &qvi::ValueFunction,
    options: &qvi::Options,
    maximum_review_seconds: f64,
    estimation: &ErrorEstimation,
    solve_on: &(dyn Fn(&qvi::Domain, &qvi::Options) -> Result<qvi::ValueFunction> + Sync),
) -> Result<qvi::ErrorBudget> {
    use qvi::{ErrorSource, ErrorTerm};
    let richardson = 1.0 / (1.0 - 2_f64.powf(-ASSUMED_CONVERGENCE_ORDER));
    let base = &value.domain;
    let nodes = base.size()?;
    let base_points = base.nodes()?;
    // A comparison re-solve, measured against the value where it is
    // solved (so that its slices are freed as soon as it is measured).
    let change =
        |domain: &qvi::Domain, numerical: &qvi::Options, points: &[qvi::State], what: &str| {
            let other = solve_on(domain, numerical)?;
            let (observed, compared) = value_change(value, &other, points)?.ok_or_else(|| {
                format!("{what} error estimate unavailable: value support changes or is empty")
            })?;
            Ok(Measured::Change(observed, compared))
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
    let refined_points = refined.nodes()?;
    // Time discretization: the step and the CFL number halved, so that a
    // CFL-limited step halves too.
    let mut halved = options.clone();
    halved.time_step /= 2.0;
    halved.cfl /= 2.0;
    halved.maximum_steps = options
        .maximum_steps
        .checked_mul(2)
        .ok_or("halved time step capacity overflow")?;
    // State truncation: widen every axis that is not complete by
    // construction (posterior simplex, path-risk resources).
    let extended_axes: Vec<usize> = (base.simplex_prefix..base.axes.len())
        .filter(|a| !risk_axes.contains(a))
        .collect();
    let wide = if extended_axes.is_empty() {
        None
    } else {
        let mut wide = base.clone();
        wide.maximum_nodes = estimation.maximum_nodes;
        for &a in &extended_axes {
            wide.axes[a] = widened_axis(&wide.axes[a]);
        }
        wide.size()
            .map_err(|e| format!("state truncation error estimate: {e}"))?;
        Some(wide)
    };
    // The re-solves and the value's own estimates are independent: run
    // them concurrently (`qvi::run_tasks`), each solve splitting its steps
    // over whatever threads the budget has left.
    let mut tasks: Vec<qvi::Task<'_, Measured>> = vec![
        Box::new(|| {
            // Plus, for the artificially truncated axes (`truncated_axes`),
            // the exit probability bound times the value amplitude
            // (`qvi::exit_bound`): the widening shows the change of one
            // wider mesh, the exit term bounds the effect of the boundary
            // value on every path that leaves the mesh.
            let exit = qvi::exit_bound(model, value)?;
            // Online step: the hold integral is exact for the released
            // value (see `qvi::ValueFunction::decide`); what splitting the
            // substeps changes is the freezing of time-dependent
            // coefficients, a first-order effect estimated with the same
            // Richardson factor as the time step.
            let online = value.online_step_change(model, maximum_review_seconds)?;
            Ok(Measured::Own(exit, online))
        }),
        Box::new(|| change(&refined, options, &refined_points, "interpolation")),
        Box::new(|| change(base, &halved, &base_points, "time discretization")),
    ];
    if let Some(wide) = &wide {
        tasks.insert(
            1,
            Box::new(|| change(wide, options, &base_points, "state truncation")),
        );
    }
    let mut results = qvi::run_tasks(tasks).into_iter();
    let mut next = || results.next().ok_or("missing error estimate")?;
    let Measured::Own(exit, online) = next()? else {
        return Err("misordered error estimates".into());
    };
    let widened = match wide {
        Some(_) => Some(next()?),
        None => None,
    };
    let Measured::Change(observed, compared) = next()? else {
        return Err("misordered error estimates".into());
    };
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
    let Measured::Change(observed, compared) = next()? else {
        return Err("misordered error estimates".into());
    };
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
    let exit_money = exit.as_ref().map_or(0.0, |e| e.amplitude * e.probability);
    let state_truncation = match widened {
        None => ErrorTerm {
            money: exit_money,
            source: ErrorSource::TruncationExtension {
                extended_axes,
                compared_points: 0,
                observed_change: 0.0,
                factor: TRUNCATION_FACTOR,
                exit,
            },
        },
        Some(Measured::Change(observed, compared)) => ErrorTerm {
            money: TRUNCATION_FACTOR * observed + exit_money,
            source: ErrorSource::TruncationExtension {
                extended_axes,
                compared_points: compared,
                observed_change: observed,
                factor: TRUNCATION_FACTOR,
                exit,
            },
        },
        Some(_) => return Err("misordered error estimates".into()),
    };
    let (observed, compared) =
        online.ok_or("online step error estimate unavailable: no supported state")?;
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
        event_tail: estimation.event_tail.simple("event_tail")?,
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
                .map(super::identity::fingerprint)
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
        accounting.validate()?;
        let (low, high) = (accounting.minimum_mark_ticks, accounting.maximum_mark_ticks);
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
                    if !matches!(feature, Some(qvi_runtime::Feature::QuoteEdge { side }) if *side == fill.side)
                        || fill.lots <= 0
                        || ![-1, 1].contains(&fill.side)
                    {
                        return Err("edge fill must bind the quote edge of its own side".into());
                    }
                    let lots = fill.lots as f64;
                    reward.coefficients[fill.edge_axis] += lots * tick_lot;
                    // Proportional fee on a bound of the fill price
                    // p = mark - side * edge.
                    let r = rate(fill.liquidity);
                    let mark_bound = if r >= 0.0 { high } else { low };
                    reward.intercept -= r * lots * tick_lot * mark_bound;
                    reward.coefficients[fill.edge_axis] +=
                        r * lots * tick_lot * f64::from(fill.side);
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
        // Drift bound and the terminal close, on every mode.
        let taker = rate(super::wealth::Liquidity::Taker).max(0.0);
        let money = 10_f64.powi(i32::from(contract.money_decimals));
        let reach = self
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .map(|c| (c.minimum_inventory_lots, c.maximum_inventory_lots))
            .ok_or("edge wealth requires the execution catalog")?;
        if !accounting.unbooked_lots.is_empty()
            && (accounting.unbooked_lots.len() != model.modes.len()
                || accounting
                    .unbooked_lots
                    .iter()
                    .any(|u| u.len() != self.hidden_states))
        {
            return Err("unbooked lots must be given per mode and hidden state".into());
        }
        for (m, mode) in model.modes.iter_mut().enumerate() {
            let inventory = modes[m].inventory_lots;
            let q = inventory.unsigned_abs() as f64;
            let terminal = Self::terminal_cost(accounting, &modes[m], reach, taker)?;
            // Hidden states holding an unnotified fill: the physical
            // inventory, its close and its drift bound.
            let unbooked = accounting.unbooked_lots.get(m);
            let hidden: Vec<(f64, f64)> = (0..self.hidden_states)
                .map(|h| {
                    let u = unbooked.and_then(|u| u.get(h)).copied().unwrap_or(0);
                    if u == 0 {
                        return Ok((q, terminal));
                    }
                    let held = inventory.checked_add(u).ok_or("inventory overflow")?;
                    let mut physical = modes[m].clone();
                    physical.inventory_lots = held;
                    // The filled side has no live order left.
                    for (side, state) in &mut physical.sides {
                        if i64::from(*side) * u > 0 {
                            *state = super::parametric::SideState::Empty;
                        }
                    }
                    Ok((
                        held.unsigned_abs() as f64,
                        Self::terminal_cost(accounting, &physical, reach, taker)?,
                    ))
                })
                .collect::<Result<_>>()?;
            let capital = match &accounting.margin {
                Some(margin) if inventory != 0 => {
                    let units = contract.units();
                    let price = (high.ceil() as i64)
                        .checked_mul(units.tick)
                        .ok_or("margin price overflow")?;
                    let quantity = inventory
                        .checked_abs()
                        .and_then(|l| l.checked_mul(units.lot))
                        .ok_or("margin quantity overflow")?;
                    let notional = contract.notional(price, quantity)?;
                    let maintenance = crate::risk::maintenance(notional, &margin.brackets)?;
                    if maintenance > margin.collateral_atoms {
                        return Err(format!(
                            "inventory {inventory} lots needs maintenance margin {maintenance} atoms beyond the collateral {}: shrink the inventory domain",
                            margin.collateral_atoms
                        ));
                    }
                    maintenance as f64 / money * margin.capital_rate_per_second
                }
                _ => 0.0,
            };
            for flow in &mut mode.flows {
                for (h, w) in flow.wealth_rate.iter_mut().enumerate() {
                    let q = hidden.get(h).map_or(q, |x| x.0);
                    w.intercept -= q * accounting.drift_bound_ticks_per_second * tick_lot + capital;
                }
            }
            for (h, t) in mode.terminal.iter_mut().enumerate() {
                t.intercept -= tick_lot * hidden.get(h).map_or(terminal, |x| x.1);
            }
        }
        Ok(())
    }
    /// Terminal loss of a catalog mode in tick·lots (see
    /// [`EdgeAccounting`]): the close of its inventory and the expected
    /// marginal close of fills of its live orders before the closing
    /// cancel is confirmed. `reach` is the catalog inventory range.
    pub fn terminal_cost(
        accounting: &EdgeAccounting,
        mode: &super::parametric::CatalogMode,
        reach: (i64, i64),
        taker: f64,
    ) -> Result<f64> {
        let q = mode.inventory_lots;
        let base = accounting.close_with_fee(q.unsigned_abs(), taker)?;
        let mut cost = base;
        for (side, state) in &mode.sides {
            if let super::parametric::SideState::Order {
                total_lots,
                filled_lots,
                ..
            } = state
            {
                if total_lots <= filled_lots {
                    continue;
                }
                // The fill of the order's remainder (the whole order of a
                // whole-order catalog), else of one lot.
                let whole = q
                    .checked_add(i64::from(*side) * (total_lots - filled_lots))
                    .ok_or("inventory overflow")?;
                let next = if whole >= reach.0 && whole <= reach.1 {
                    whole
                } else {
                    q.checked_add(i64::from(*side)).ok_or("inventory overflow")?
                };
                if next < reach.0 || next > reach.1 {
                    continue;
                }
                let marginal =
                    (accounting.close_with_fee(next.unsigned_abs(), taker)? - base).max(0.0);
                cost += accounting.pending.fill_rate_per_second
                    * accounting.pending.confirm_seconds
                    * marginal;
            }
        }
        Ok(cost)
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
    // NaN guards read as `!(finite && in range)`; clippy 1.94 (the MSRV)
    // folds them into one long negation.
    #[allow(clippy::nonminimal_bool)]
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
        let simple = |e: &Estimate| -> Estimate {
            match e {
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
            residual_reviews: estimation.residual_reviews,
            identification: estimation.identification.clone(),
        };
        let program_hash = compiled.program_hash.clone();
        let named = [
            ("action_restriction", &estimation.action_restriction),
            ("belief_compression", &estimation.belief_compression),
            ("statistical", &estimation.statistical),
            ("structural", &estimation.structural),
            ("event_tail", &estimation.event_tail),
        ];
        for (name, estimate) in named {
            match estimate {
                Estimate::Computed {
                    computed: ComputedTerm::HorizonDoubling,
                } if name == "event_tail" => {}
                Estimate::Perturbation { .. } if name == "statistical" => {}
                Estimate::Computed { .. } | Estimate::Perturbation { .. } => {
                    return Err(format!("{name} error cannot be computed that way"));
                }
                _ => {}
            }
        }
        // The computed declared terms re-solve alternatives of the release
        // (the doubled horizon, the moved parameters) and compare on the
        // released window, for each of V, W and U alike: without W's and
        // U's, B_W and B_U stay unknown and the gate never admits new risk.
        let alternatives = self.alternatives(estimation)?;
        // V's budget, W's budget and the alternatives' V′ and W′ read only
        // the compiled artifact: they run concurrently (`qvi::run_tasks`).
        // Results are taken in the sequential order.
        enum Part {
            Budget(qvi::ErrorBudget),
            Restricted(Option<qvi::ErrorBudget>),
            Alternative(Box<Solved>),
        }
        let rebuild = |domain: &qvi::Domain| self.model_on(domain);
        let shared = &compiled;
        let mut tasks: Vec<qvi::Task<'_, Part>> = vec![
            Box::new(|| {
                estimate_errors_with(
                    &shared.artifact.model,
                    &rebuild,
                    &shared.artifact.value,
                    &self.numerical,
                    self.maximum_review_seconds,
                    &declared,
                )
                .map(Part::Budget)
            }),
            Box::new(|| {
                restricted_errors(&shared.artifact, &self.numerical, &declared, Some(&rebuild))
                    .map(Part::Restricted)
            }),
        ];
        for alternative in &alternatives {
            tasks.push(Box::new(|| {
                Self::solve_alternative(alternative, &shared.artifact)
                    .map(|s| Part::Alternative(Box::new(s)))
            }));
        }
        let mut results = qvi::run_tasks(tasks).into_iter();
        let mut next = || results.next().ok_or("missing error estimate")?;
        let Part::Budget(mut budget) = next()? else {
            return Err("misordered error estimates".into());
        };
        let Part::Restricted(restricted) = next()? else {
            return Err("misordered error estimates".into());
        };
        let mut solved = Vec::with_capacity(alternatives.len());
        for _ in &alternatives {
            let Part::Alternative(one) = next()? else {
                return Err("misordered error estimates".into());
            };
            solved.push(*one);
        }
        let value_changes: Vec<_> = solved.iter().map(|s| (s.group, s.value_change)).collect();
        self.computed_terms(
            estimation,
            &program_hash,
            "value",
            &value_changes,
            &mut budget,
        )?;
        budget.validate()?;
        compiled.artifact.value.error = budget;
        if let Some(mut error) = restricted {
            let changes = solved
                .iter()
                .map(|s| {
                    s.restricted_change
                        .map(|c| (s.group, c))
                        .ok_or_else(|| "alternative without its no-new-risk value".to_string())
                })
                .collect::<Result<Vec<_>>>()?;
            self.computed_terms(
                estimation,
                &program_hash,
                "no-new-risk value",
                &changes,
                &mut error,
            )?;
            error.validate()?;
            compiled
                .artifact
                .restricted_value
                .as_mut()
                .ok_or("restricted value vanished")?
                .error = error;
        }
        gated_errors(
            &mut compiled.artifact,
            &self.numerical,
            &declared,
            Some(&rebuild),
        )?;
        // U's computed terms: each alternative's gated value Û′ (its V′ and
        // W′ as tables, the release's admission bound), against Û.
        if let (Some(gated), Some(_)) = (
            &compiled.artifact.gated_value,
            &compiled.artifact.restricted_value,
        ) {
            let artifact = &compiled.artifact;
            let risk = |state: &qvi::State, id: &str| artifact.adds_risk_offline(state.mode, id);
            let risk = &risk;
            let tasks: Vec<qvi::Task<'_, GroupChange>> = solved
                .iter()
                .map(|s| -> qvi::Task<'_, GroupChange> {
                    Box::new(move || {
                        let restricted = s
                            .restricted
                            .as_ref()
                            .ok_or("alternative without its no-new-risk value")?;
                        // V′ and W′ as tables on the released window only,
                        // as the release's V and W are: the gate admits
                        // nothing beyond the window in either problem.
                        let window = |table: &qvi::ValueFunction| {
                            let top = artifact.value.slices[0].time;
                            let mut table = table.clone();
                            table.slices.retain(|slice| slice.time <= top);
                            table
                        };
                        let (value, restricted) = (window(&s.value), window(restricted));
                        let times: Vec<f64> = gated.value.slices.iter().map(|s| s.time).collect();
                        let model = qvi::Gated::new(
                            &s.model,
                            &value,
                            &restricted,
                            gated.admission_bound,
                            artifact.maximum_review_seconds,
                            &artifact.baseline_action,
                            risk,
                        )?;
                        let other =
                            qvi::solve_values(&model, &s.domain, &s.numerical, Some(&times))?;
                        let change = Self::window_change(&gated.value, &other, s.what())?;
                        Ok((s.group, change))
                    })
                })
                .collect();
            let changes = qvi::run_tasks(tasks)
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            let mut error = gated.value.error.clone();
            self.computed_terms(
                estimation,
                &program_hash,
                "gated value",
                &changes,
                &mut error,
            )?;
            error.validate()?;
            compiled
                .artifact
                .gated_value
                .as_mut()
                .ok_or("gated value vanished")?
                .value
                .error = error;
        }
        // D, the session residual budget: the largest greedy residual over
        // the decision-time samples times the declared review count.
        compiled.artifact.residual_budget = match estimation.residual_reviews {
            Some(reviews) => compiled
                .artifact
                .largest_residual()?
                .map(|rho| rho * reviews as f64),
            None => None,
        };
        if let Some(identification) = &estimation.identification {
            compiled.artifact.unidentified = identification.unidentified_nodes.clone();
        }
        compiled.artifact.validate()?;
        Ok(compiled)
    }
    /// Largest value change and its scale (largest |value|) over the
    /// released window, against `other`.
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
    fn positive(amount: f64, scale: f64) -> f64 {
        amount.max(64.0 * f64::EPSILON * scale.max(f64::MIN_POSITIVE))
    }
    /// The alternatives the computed declared terms re-solve: for
    /// `event_tail` = horizon doubling, the program on a horizon twice as
    /// long; for `statistical` = perturbation, the program at the fitted
    /// parameters moved by ±z standard errors (see [`Perturbation`]), group
    /// 0 the fill intensities, group k the mean of the k-th listed axis.
    /// Every alternative keeps all its slices (no receding-horizon clock),
    /// so the released window's times are covered.
    // NaN guards read as `!(finite && in range)`; clippy 1.94 (the MSRV)
    // folds them into one long negation.
    #[allow(clippy::nonminimal_bool)]
    fn alternatives(&self, estimation: &ErrorEstimation) -> Result<Vec<Alternative>> {
        let mut alternatives = Vec::new();
        if matches!(
            estimation.event_tail,
            Estimate::Computed {
                computed: ComputedTerm::HorizonDoubling
            }
        ) {
            if self.clock.is_none() {
                return Err("horizon doubling needs the receding-horizon clock".into());
            }
            let mut long = self.clone();
            long.clock = None;
            long.numerical.end += self.numerical.end - self.numerical.start;
            long.numerical.maximum_steps = long
                .numerical
                .maximum_steps
                .checked_mul(2)
                .ok_or("doubled horizon capacity overflow")?;
            alternatives.push(Alternative {
                group: None,
                program: long,
            });
        }
        let Estimate::Perturbation { perturbation } = &estimation.statistical else {
            return Ok(alternatives);
        };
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
        for sign in [1.0, -1.0] {
            let factor =
                (1.0 + sign * perturbation.z * perturbation.fill_rate_relative_se).max(0.0);
            let mut moved = self.clone();
            moved.clock = None;
            for attachment in &mut moved.edge_wealth {
                for path in &mut attachment.paths {
                    path.weight = times(&path.weight, &constant(factor));
                }
            }
            alternatives.push(Alternative {
                group: Some(0),
                program: moved,
            });
        }
        for (group, (axis, se)) in perturbation.drift_mean_se_ticks.iter().enumerate() {
            for sign in [1.0, -1.0] {
                let delta = sign * perturbation.z * se;
                let mut moved = self.clone();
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
                alternatives.push(Alternative {
                    group: Some(group + 1),
                    program: moved,
                });
            }
        }
        Ok(alternatives)
    }
    /// V′ of `alternative` and, when the release has a no-new-risk value,
    /// W′ (the same restriction, on V′'s slice times), each measured
    /// against the release's on its window. Values only.
    fn solve_alternative(
        alternative: &Alternative,
        artifact: &qvi_runtime::Artifact,
    ) -> Result<Solved> {
        let what = if alternative.group.is_none() {
            "horizon doubling"
        } else {
            "statistical"
        };
        let program = &alternative.program;
        let (model, value, _) = program.compile_value(false)?;
        let value_change = Self::window_change(&artifact.value, &value, what)?;
        let (restricted, restricted_change) = match &artifact.restricted_value {
            Some(released) => {
                let admits =
                    |state: &qvi::State, id: &str| Ok(!artifact.adds_risk_offline(state.mode, id)?);
                let times: Vec<f64> = value.slices.iter().map(|s| s.time).collect();
                let other = qvi::solve_values(
                    &qvi::Restricted {
                        model: &model,
                        admits: &admits,
                    },
                    &program.domain,
                    &program.numerical,
                    Some(&times),
                )?;
                let change = Self::window_change(released, &other, what)?;
                (Some(other), Some(change))
            }
            None => (None, None),
        };
        Ok(Solved {
            group: alternative.group,
            model,
            domain: program.domain.clone(),
            numerical: program.numerical.clone(),
            value,
            restricted,
            value_change,
            restricted_change,
        })
    }
    /// The computed declared terms of one released table (`label`: value,
    /// no-new-risk value or gated value) from its window changes against
    /// the alternatives, (group, (change, compared, scale)), written into
    /// `budget`: `event_tail` (horizon doubling: the change times
    /// TRUNCATION_FACTOR) and `statistical` (perturbation: per group the
    /// larger of the two signs, summed).
    fn computed_terms(
        &self,
        estimation: &ErrorEstimation,
        program_hash: &str,
        label: &str,
        changes: &[GroupChange],
        budget: &mut qvi::ErrorBudget,
    ) -> Result<()> {
        if matches!(
            estimation.event_tail,
            Estimate::Computed {
                computed: ComputedTerm::HorizonDoubling
            }
        ) {
            let (change, compared, scale) = changes
                .iter()
                .find(|(g, _)| g.is_none())
                .map(|(_, c)| *c)
                .ok_or("missing horizon-doubling alternative")?;
            let long = 2.0 * (self.numerical.end - self.numerical.start);
            budget.event_tail = Some(qvi::ErrorTerm {
                money: Self::positive(TRUNCATION_FACTOR * change, scale),
                source: qvi::ErrorSource::Declared {
                    evidence_sha256: program_hash.to_owned(),
                    description: format!(
                        "computed by compile_release: horizon {} s re-solved on {long} s; \
                         largest {label} change on the released decision window {change:e} \
                         over {compared} points, times {TRUNCATION_FACTOR} (each further \
                         doubling assumed to change at most half as much); evidence is the \
                         program hash; re-checked by rebuilding",
                        self.numerical.end - self.numerical.start,
                    ),
                },
            });
        }
        if let Estimate::Perturbation { perturbation } = &estimation.statistical {
            let groups = 1 + perturbation.drift_mean_se_ticks.len();
            let mut largest = vec![0.0_f64; groups];
            let mut scale: f64 = 0.0;
            for (group, (c, _, s)) in changes {
                if let Some(group) = group {
                    largest[*group] = largest[*group].max(*c);
                    scale = scale.max(*s);
                }
            }
            let mut total = 0.0;
            let mut parts = Vec::new();
            total += largest[0];
            parts.push(format!(
                "fill intensity ±{}·{}: {:e}",
                perturbation.z, perturbation.fill_rate_relative_se, largest[0]
            ));
            for (k, (axis, se)) in perturbation.drift_mean_se_ticks.iter().enumerate() {
                let group = largest[k + 1];
                total += group;
                parts.push(format!(
                    "mean of axis {axis} ±{}·{se}: {group:e}",
                    perturbation.z
                ));
            }
            budget.statistical = Some(qvi::ErrorTerm {
                money: Self::positive(total, scale),
                source: qvi::ErrorSource::Declared {
                    evidence_sha256: perturbation.evidence_sha256.clone(),
                    description: format!(
                        "computed by compile_release: re-solved at the fitted parameters moved \
                         by z standard errors, largest {label} change on the released window \
                         per group summed ({}); {}; re-checked by rebuilding",
                        parts.join("; "),
                        perturbation.description
                    ),
                },
            });
        }
        Ok(())
    }
    /// The checked model and its solved value (with the adaptive refinement
    /// report): what [`Program::compile`] releases, without the restricted
    /// value it adds for the gate. The statistical perturbation compares
    /// values only, so it solves only this, without the policy
    /// (`record_policy` false: `qvi::solve_values`).
    fn compile_value(
        &self,
        record_policy: bool,
    ) -> Result<(Model, qvi::ValueFunction, Option<RefinementReport>)> {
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
        let (mut value, refinement) = if let Some(options) = &self.refinement {
            let result = qvi::solve_adaptive(&model, &self.domain, &self.numerical, options)?;
            let report = RefinementReport {
                rounds: result.rounds,
                last_grid_change: result.last_grid_change,
                stabilized: result.stabilized,
            };
            (result.value, Some(report))
        } else {
            (
                if record_policy {
                    qvi::solve(&model, &self.domain, &self.numerical, None)?
                } else {
                    qvi::solve_values(&model, &self.domain, &self.numerical, None)?
                },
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
        Ok((model, value, refinement))
    }
    /// Compile with every error term unknown (an offline artifact that cannot
    /// add risk). Releases go through [`Program::compile_release`].
    pub fn compile(&self) -> Result<Compiled> {
        let (model, value, refinement) = self.compile_value(true)?;
        let mut artifact = qvi_runtime::Artifact {
            execution: self.execution.clone(),
            contract_hash: self
                .contract
                .as_ref()
                .map(super::identity::fingerprint)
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
            clock: self.clock.clone(),
            residual_budget: None,
            unidentified: Vec::new(),
            identity_cache: std::sync::OnceLock::new(),
            model_hash_cache: std::sync::OnceLock::new(),
            propagation_cache: std::sync::OnceLock::new(),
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
            program_hash: super::identity::fingerprint(self)?,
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
