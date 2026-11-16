//! Release builder (final design §5–§7, §9; #96, #110): generates the whole
//! joint program of a Binance USDⓈ-M USDC perpetual from the venue rules in
//! the contract, an explicit evaluation mandate ([`Generator`]) and the
//! market laws fitted on the instance's own real evidence, so no
//! `ReleaseBuild` is written by hand. It runs inside `calibrate-release`
//! (a calibration `Plan` with `generate`), so `verify-release --dataset
//! --plan` recomputes the same fits, the same program and the same
//! qualifications. Offline; never sends anything.
//!
//! # Model
//!
//! - Execution: `levels` order slots per side, one order size, inventory
//!   within ±`maximum_inventory_lots`, reachable modes under the sequential
//!   policy (`Catalog::sequential_modes`: at most one command in flight per
//!   side). A transition that physically happens (a fill, a command
//!   receipt) and leaves the catalog is an error: the catalog is closed by
//!   construction. A command whose destination is outside is not offered.
//! - Coordinates: one mark-relative price axis per order rank and side
//!   (`Feature::QuoteEdge { side, rank }`), conditioned on every batch, and
//!   the Hawkes memory of buy and sell aggressor trades, propagated by the
//!   model. Every live own order's edge moves only with the official mark:
//!   one common factor (`FlowSpec::factors`, loading `side` on each live
//!   order's axis, the fitted diffusion of the recorded mark), so the price
//!   differences of own orders stay fixed between their events. An empty
//!   rank is the side's best edge (fitted Ornstein–Uhlenbeck law).
//! - Market events: public trades of each aggressor side in the schema's
//!   quantity bins, a marked Hawkes process fitted on the training part.
//! - Own execution (not identified by public data, §6.3): one aggressive
//!   trade fills, in one jump, every live resting order of the side it hits
//!   whose declared queue-ahead threshold its quantity passes (shared
//!   sweep: inventory changes once, every fill is booked once). Command
//!   delays are declared priors. No action qualification is written: a
//!   release built from public data is diagnostic (Readiness blocks new
//!   risk) until real own-order evidence qualifies its actions.
//! - Errors: statistical by parameter perturbation; belief compression
//!   (queue ahead at 0 and twice the prior), structural (delays halved and
//!   doubled) and action restriction (posting one tick behind the touch
//!   added) by re-solving variants; every term computed.
use crate::{
    Result,
    release_calibration::{
        HawkesChannelPlan, HawkesPlan, MarkQuantity, Plan, Report, hawkes_request,
        label_mark_quantities, split_time,
    },
    training_export::{Dataset, Spec},
};
use mm_core::{
    contracts::{Contract, ModelRecovery, ReleaseBuild, SupportDomain},
    engine::CommandStatus,
    joint::{
        belief_qvi::{
            Affine, FactorSpec, FlowSpec, HiddenHypothesis, InterventionSpec, MarkedObservation,
            Nonlinear, Reset, RiskBudget,
        },
        compile::{
            AdverseSelection, AdverseSelectionReset, EdgeAccounting, EdgeFill, EdgePath,
            EdgeWealthAttachment, ErrorEstimation, Estimate, MemoryAttachment, ModeSpec, Program,
        },
        control::Plan as CommandPlan,
        fitting::{self, DiffusionRequest},
        hawkes::{EventKind, Mark, MarkContext, Parameters},
        numeric::FitOptions,
        parametric::{
            Catalog, CatalogMode, CommandKind, Execution, OrderPending, Price, SideState, Slot,
            Template, TemplateAction, TemplateCommand, WealthLink, execution_label,
        },
        qvi::{Domain, Options, State},
        qvi_runtime::{Binding, Feature, FeatureObservation},
        wealth::Liquidity,
    },
    observation::Schema,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The one flow of every mode: the market runs while the model waits.
pub const FLOW: &str = "market";

/// The evaluation mandate and declared priors of a generated release. For
/// a Shadow it is observation-only and grants no authority; a Real
/// authorization is separate and explicit (final design §4.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generator {
    /// The service contract (venue rules, units, fee schedule).
    pub contract: Contract,
    /// Absolute authorization end T (ns); the value window is
    /// `[T - window_seconds, T]`, earlier decisions use the far-horizon
    /// bounds.
    pub expires_ns: u64,
    pub window_seconds: f64,
    pub time_step_seconds: f64,
    pub maximum_steps: usize,
    pub maximum_review_seconds: f64,
    /// Order slots per side.
    pub levels: usize,
    /// Order sizes (lots) a post, an amend or a reduce may use.
    pub order_lots: Vec<i64>,
    pub maximum_inventory_lots: i64,
    /// Price offsets (ticks from the touch, 0 joins it, negative behind)
    /// a post may use.
    pub post_offsets: Vec<i64>,
    pub edge_points: usize,
    pub memory_points: usize,
    /// Book levels per side of the depth imbalance the Hawkes baseline
    /// conditions on (`Feature::DepthImbalance`), and its mesh points.
    pub imbalance_levels: usize,
    pub imbalance_points: usize,
    pub maximum_nodes: usize,
    pub holdout_fraction: f64,
    /// Sampling scale (s) of the edges' mean-reverting fit.
    pub edge_sampling_seconds: f64,
    /// Declared priors, not identified by public data: market volume ahead
    /// of the order of each rank (lots, nondecreasing; own orders at better
    /// ranks are added on top), command delays (s), the one-way delay
    /// (s, at most the receipt delay) after which a sent command takes
    /// effect at the venue, and the post-fill mark displacement (bp,
    /// positive in the order's favour).
    pub queue_ahead_lots: Vec<i64>,
    pub prepare_seconds: f64,
    pub send_seconds: f64,
    pub receipt_seconds: f64,
    pub activation_seconds: f64,
    /// Declared bound (s) on an own fill's private notification after the
    /// public trade that caused it; checked online (a later one is a model
    /// fault).
    pub fill_notification_seconds: f64,
    /// Largest share (0..1) an own order may hold of the book level it
    /// joins inside the supported action domain (§5.3).
    pub maximum_level_share: f64,
    /// Ticks between a side's consecutive own orders (final design §1.4,
    /// §19.2: the scale representation). A side's first order is placed from
    /// the book's best; each later one exactly this far behind the previous,
    /// so all of them are priced from one axis per side (the first order's
    /// edge) and the value domain does not grow with the levels.
    pub ladder_ticks: i64,
    /// A1–D2 review, B1: the allowed spacings (ticks) of each later order
    /// of a side behind the previous one. Every spacing vector (d_1, …,
    /// d_{L−1}) over this set is an execution state (`SideState::Order::
    /// gap_ticks`), priced from the side's one axis. Empty: `[ladder_ticks]`.
    #[serde(default)]
    pub ladder_spacings: Vec<i64>,
    /// The joint belief over own-execution parameters (review of #132,
    /// item 4): a finite grid of hypotheses θ_i, each scaling the declared
    /// queue-ahead and command delays, with its prior weight. They are the
    /// hidden states of the information model: the online filter updates
    /// b(θ) from own fills, no-fill survival and receipt times through the
    /// same kernels the QVI values (static parameters, no transitions).
    pub hypotheses: Vec<ExecutionHypothesis>,
    /// Cells of the posterior simplex lattice (with more than one
    /// hypothesis).
    pub posterior_cells: usize,
    /// Delegated path-loss budget (money) of the release and its mesh
    /// points (review of #132, item 7): a persistent resource r every own
    /// fill consumes by its adverse-selection bound; at T the close-out of
    /// the worst reachable inventory must fit in what is left. Set by the
    /// user's mandate, never inferred.
    pub loss_budget: f64,
    pub loss_points: usize,
    /// Authorized protective reduce: ticks its reduce-only IOC limit
    /// crosses beyond the side's own best price (the mandate's exit
    /// aggressiveness, declared, never estimated).
    pub reduce_cross_ticks: i64,
    /// The venue's next funding settlement (ns, Binance premiumIndex
    /// `nextFundingTime`): the authorization must end before it, so no
    /// funding cash flow falls inside the solved problem.
    pub next_funding_ns: u64,
    pub displacement_bp: f64,
    pub exit_ticks: f64,
    /// Declared failure branch of the terminal exit: its probability and
    /// the ticks from the mark the position is closed at after a failed or
    /// delayed exit (final design §4.2).
    pub failed_exit_probability: f64,
    pub failed_exit_ticks: f64,
    pub drift_bound_ticks_per_second: f64,
    /// z of the statistical perturbation.
    pub z: f64,
    pub recovery: ModelRecovery,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    pub schema: Schema,
    /// Official mark variance (ticks²/s) from the fitted edge law: scales the
    /// edge OU diffusion under each hypothesis.
    #[serde(default)]
    pub mark_variance: f64,
    /// Jacobi depth-imbalance law (κ, θ, σ²): scales the imbalance axis under
    /// each hypothesis.
    #[serde(default)]
    pub imbalance: (f64, f64, f64),
}
/// One own-execution parameter hypothesis (see `Generator::hypotheses`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionHypothesis {
    pub id: String,
    /// Multiplies every rank's declared market volume ahead.
    pub queue_multiplier: f64,
    /// Multiplies every declared command delay (prepare, send, receipt,
    /// activation).
    pub delay_multiplier: f64,
    /// Multiplies the official mark variance used for the edge OU
    /// dynamics, capturing uncertainty in mark dispersion that changes
    /// fill/wealth ordering.
    pub mark_variance_multiplier: f64,
    /// Multiplies the Jacobi depth-imbalance law's reversion strength and
    /// diffusion, capturing uncertainty in the imbalance axis that affects
    /// action ordering.
    pub imbalance_multiplier: f64,
    pub prior: f64,
}
impl Generator {
    fn validate(&self) -> Result<()> {
        let mut ids = std::collections::BTreeSet::new();
        let total: f64 = self.hypotheses.iter().map(|h| h.prior).sum();
        if self.hypotheses.is_empty()
            || self.hypotheses.iter().any(|h| {
                h.id.is_empty()
                    || !ids.insert(h.id.clone())
                    || !(h.queue_multiplier.is_finite() && h.queue_multiplier >= 0.0)
                    || !(h.delay_multiplier.is_finite() && h.delay_multiplier > 0.0)
                    || !(h.mark_variance_multiplier.is_finite() && h.mark_variance_multiplier > 0.0)
                    || !(h.imbalance_multiplier.is_finite() && h.imbalance_multiplier > 0.0)
                    || !(h.prior.is_finite() && h.prior > 0.0)
            })
            || (total - 1.0).abs() > 1e-9
            // B3: the hidden effectiveness bits make the posterior a simplex
            // even with one hypothesis.
            || self.posterior_cells == 0
        {
            return Err("invalid execution hypotheses".into());
        }
        let positive = |x: f64| x.is_finite() && x > 0.0;
        if self.levels == 0
            || self.order_lots.is_empty()
            || self.order_lots.iter().any(|l| *l <= 0)
            || self.order_lots.windows(2).any(|w| w[0] >= w[1])
            || self.maximum_inventory_lots <= 0
            || self.post_offsets.is_empty()
            || self.queue_ahead_lots.len() != self.levels
            || self.queue_ahead_lots.windows(2).any(|w| w[0] > w[1])
            || self.queue_ahead_lots.iter().any(|a| *a < 0)
            || self.edge_points < 2
            || self.memory_points < 2
            || self.imbalance_levels == 0
            || self.imbalance_points < 2
            || !positive(self.window_seconds)
            || !positive(self.time_step_seconds)
            || !positive(self.maximum_review_seconds)
            || !positive(self.edge_sampling_seconds)
            || ![
                self.prepare_seconds,
                self.send_seconds,
                self.receipt_seconds,
            ]
            .into_iter()
            .all(positive)
            || !positive(self.activation_seconds)
            || !positive(self.fill_notification_seconds)
            || !(self.maximum_level_share > 0.0 && self.maximum_level_share <= 1.0)
            || self.ladder_ticks < 1
            || self.spacings().iter().any(|d| *d < 1)
            || {
                let mut d = self.spacings();
                d.sort_unstable();
                d.dedup();
                d.len() != self.spacings().len()
            }
            || self.activation_seconds > self.receipt_seconds
            // Every finite trade bin is one quantity (edges 2, 3, …, K): the
            // swept volume and the memory jump are then exact; only the
            // geometric tail (≥ K) has a representative quantity.
            || self.schema.trade_lots.first() != Some(&2)
            || self.schema.trade_lots.windows(2).any(|w| w[1] != w[0] + 1)
            || !self.displacement_bp.is_finite()
            || !(self.exit_ticks.is_finite() && self.exit_ticks >= 0.0)
            || !(0.0..=1.0).contains(&self.failed_exit_probability)
            || !(self.failed_exit_ticks.is_finite() && self.failed_exit_ticks >= self.exit_ticks)
            || !(self.drift_bound_ticks_per_second.is_finite()
                && self.drift_bound_ticks_per_second >= 0.0)
            || !positive(self.z)
            || self.schema.trade_lots.is_empty()
            || self.expires_ns == 0
            || (self.expires_ns as f64 / 1e9) <= self.window_seconds
            || self.reduce_cross_ticks < 1
            || !positive(self.loss_budget)
            || self.loss_points < 2
            || self.next_funding_ns <= self.expires_ns
        {
            return Err("invalid release generator".into());
        }
        Ok(())
    }
    /// Hidden states and the posterior coordinates in front of the
    /// features. A1–D2 review, B3: the effectiveness of an unacknowledged
    /// command is a hidden execution state, not the time average r/(a + r)
    /// (P(live | sent t ago, no receipt) = 1 − e^(−t/a) depends on the
    /// command's age). Each state k is (hypothesis θ_i, bid bit, ask bit):
    /// a side's bit is 1 once its in-flight place or cancel has taken effect
    /// at the venue (hidden transition at rate 1/a), and 0 whenever the
    /// side has no such command (canonical, `canonical`). The sweep fills a
    /// latent order exactly when its state says it is live, so a public
    /// trade with no own fill moves the posterior toward "not yet live".
    fn hidden(&self) -> usize {
        self.hypotheses.len() * 4
    }
    /// The hypothesis of hidden state `k`.
    fn hypothesis_of(k: usize) -> usize {
        k / 4
    }
    /// Effectiveness bit of `side`'s in-flight command in hidden state `k`.
    fn latent_bit(k: usize, side: i8) -> bool {
        if side > 0 { k & 2 != 0 } else { k & 1 != 0 }
    }
    fn with_bit(k: usize, side: i8, bit: bool) -> usize {
        let mask = if side > 0 { 2 } else { 1 };
        if bit { k | mask } else { k & !mask }
    }
    /// Hidden state `k` in `mode`: the bit of a side with no in-flight place
    /// or cancel is cleared (it describes nothing).
    fn canonical(k: usize, mode: &CatalogMode) -> usize {
        let mut out = k;
        for side in [1i8, -1] {
            if !latent_side(mode, side) {
                out = Self::with_bit(out, side, false);
            }
        }
        out
    }
    fn offset(&self) -> usize {
        self.hidden() - 1
    }
    fn dimension(&self) -> usize {
        self.offset() + 6
    }
    /// Axis of the path-loss resource (`Feature::RiskBudget { index: 0 }`).
    fn loss_axis(&self) -> usize {
        self.offset() + 5
    }
    /// The one price axis of `side` (its first own order's edge, or the
    /// book's best edge while it has none); every rank is priced from it,
    /// rank `r` at `r · ladder_ticks` behind (`EdgeFill::edge_offset_ticks`).
    fn edge_axis(&self, side: i8, _rank: usize) -> usize {
        self.offset() + if side > 0 { 0 } else { 1 }
    }
    /// The allowed spacings of a side's later orders (B1).
    fn spacings(&self) -> Vec<i64> {
        if self.ladder_spacings.is_empty() {
            vec![self.ladder_ticks]
        } else {
            self.ladder_spacings.clone()
        }
    }
    fn buy_memory(&self) -> usize {
        self.offset() + 2
    }
    fn sell_memory(&self) -> usize {
        self.offset() + 3
    }
    /// Axis of the book's depth imbalance (`Feature::DepthImbalance`).
    fn imbalance_axis(&self) -> usize {
        self.offset() + 4
    }
    /// Index of an axis among the bound features (the dataset's columns).
    fn feature_index(&self, axis: usize) -> usize {
        axis - self.offset()
    }
    /// The generator under hypothesis `h`: its queue-ahead, delays, mark
    /// variance and imbalance dynamics.
    fn under(&self, h: &ExecutionHypothesis) -> Generator {
        let mut g = self.clone();
        for a in &mut g.queue_ahead_lots {
            *a = (*a as f64 * h.queue_multiplier).round() as i64;
        }
        g.prepare_seconds *= h.delay_multiplier;
        g.send_seconds *= h.delay_multiplier;
        g.receipt_seconds *= h.delay_multiplier;
        g.activation_seconds *= h.delay_multiplier;
        g.mark_variance *= h.mark_variance_multiplier;
        g.imbalance.1 *= h.imbalance_multiplier;
        g.imbalance.2 *= h.imbalance_multiplier;
        g
    }
    /// The prior posterior coordinates p_0, …, p_{4H−2}: each hypothesis'
    /// prior on its state with no command in effect (the flat mode has
    /// none in flight), 0 on the others.
    fn prior_coordinates(&self) -> Vec<f64> {
        (0..self.offset())
            .map(|k| {
                if k % 4 == 0 {
                    self.hypotheses[Self::hypothesis_of(k)].prior
                } else {
                    0.0
                }
            })
            .collect()
    }
    /// The posterior simplex lattice axes.
    fn posterior_axes(&self) -> Vec<Vec<f64>> {
        let c = self.posterior_cells.max(1);
        (0..self.offset())
            .map(|_| (0..=c).map(|k| k as f64 / c as f64).collect())
            .collect()
    }
    /// The bound coordinates, in axis order.
    pub fn features(&self) -> Vec<Feature> {
        let mut features = Vec::new();
        for side in [1i8, -1] {
            features.push(Feature::QuoteEdge { side, rank: 0 });
        }
        features.push(Feature::ObservedMemory {
            channel: 0,
            basis: 0,
        });
        features.push(Feature::ObservedMemory {
            channel: 1,
            basis: 0,
        });
        features.push(Feature::DepthImbalance {
            levels: self.imbalance_levels,
        });
        features.push(Feature::RiskBudget { index: 0 });
        features
    }
    fn observation(&self) -> Vec<FeatureObservation> {
        let mut rules = vec![FeatureObservation::Conditioned; 2];
        rules.push(FeatureObservation::Predicted { tolerance: 0.0 });
        rules.push(FeatureObservation::Predicted { tolerance: 0.0 });
        rules.push(FeatureObservation::Conditioned);
        rules.push(FeatureObservation::Predicted { tolerance: 0.0 });
        rules
    }
    fn catalog(&self) -> Result<Catalog> {
        let mut sides = vec![1i8; self.levels];
        sides.extend(vec![-1i8; self.levels]);
        let mut catalog = Catalog {
            sides,
            order_lots: self.order_lots.clone(),
            minimum_inventory_lots: -self.maximum_inventory_lots,
            maximum_inventory_lots: self.maximum_inventory_lots,
            structured_modes: vec![],
            gaps: if self.levels > 1 {
                self.spacings()
            } else {
                vec![]
            },
        };
        catalog.structured_modes = catalog.sequential_modes()?;
        Ok(catalog)
    }
    /// Identity of the declared post-fill displacement prior the release
    /// books its own fills with (`compile::AdverseSelection`).
    pub fn displacement_estimate_sha256(&self) -> Result<String> {
        fingerprint(&("declared-displacement-prior", self.displacement_bp))
    }
    /// The kernel's fee-gate table for this release: it names the same
    /// estimate and has no cell, so the quote gate withholds every quote
    /// (no own-order displacement has been measured). Installed into the
    /// service config beside the release.
    pub fn gate_table(&self) -> Result<mm_core::joint::adverse_selection::GateTable> {
        let table = mm_core::joint::adverse_selection::GateTable {
            estimate_sha256: self.displacement_estimate_sha256()?,
            bins: mm_core::joint::adverse_selection::GateBins {
                imbalance_permille: vec![],
                spread_cap: self.support.maximum_spread_ticks.max(1),
            },
            cells: vec![],
        };
        table.validate()?;
        Ok(table)
    }
    /// Execution modes and value-domain nodes of the generated release.
    pub fn size(&self) -> Result<(usize, usize)> {
        self.validate()?;
        let modes = self.catalog()?.modes(self.contract.units().lot)?.len();
        let per_mode = self
            .edge_points
            .checked_pow(2)
            .and_then(|e| e.checked_mul(self.memory_points * self.memory_points))
            .and_then(|e| e.checked_mul(self.imbalance_points))
            .and_then(|e| e.checked_mul(self.loss_points))
            .and_then(|e| {
                // Simplex lattice points: C(c + H − 1, H − 1).
                let (c, k) = (self.posterior_cells.max(1), self.offset());
                let mut lattice = 1usize;
                for i in 0..k {
                    lattice = lattice.checked_mul(c + k - i)? / (i + 1);
                }
                e.checked_mul(lattice)
            })
            .ok_or("value domain size overflow")?;
        Ok((
            modes,
            modes
                .checked_mul(per_mode)
                .ok_or("value domain size overflow")?,
        ))
    }
    /// The export spec of the instance's evidence for this generator: the
    /// features the release binds, conditioned from the flat prior.
    pub fn spec(&self) -> Result<Spec> {
        self.validate()?;
        let catalog = self.catalog()?;
        let lot = self.contract.units().lot;
        let modes = catalog.modes(lot)?;
        let flat = flat_mode(&modes)?;
        Ok(Spec {
            features: self.features(),
            observation: self.observation(),
            initial: State {
                mode: flat,
                coordinates: {
                    let mut x = vec![0.0; self.dimension()];
                    x[..self.offset()].copy_from_slice(&self.prior_coordinates());
                    x[self.loss_axis()] = self.loss_budget;
                    x
                },
            },
            initial_flow: FLOW.into(),
            support: self.support.clone(),
            maximum_market_age_ns: self.maximum_market_age_ns,
            schema: Some(self.schema.clone()),
            batch_labels: None,
        })
    }
}

fn flat_mode(modes: &[CatalogMode]) -> Result<usize> {
    modes
        .iter()
        .position(|m| m.inventory_lots == 0 && m.sides.iter().all(|(_, s)| *s == SideState::Empty))
        .ok_or_else(|| "catalog has no flat mode".into())
}
fn constant(value: f64, dimension: usize) -> Affine {
    Affine {
        intercept: value,
        coefficients: vec![0.0; dimension],
        nonlinear: vec![],
    }
}
fn identity(mode: usize, dimension: usize) -> Reset {
    Reset {
        couplings: vec![],
        mode,
        scale: vec![1.0; dimension],
        shift: vec![0.0; dimension],
    }
}
fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn fingerprint<T: Serialize>(value: &T) -> Result<String> {
    Ok(sha256(
        &serde_json::to_vec(value).map_err(|e| e.to_string())?,
    ))
}
fn side_tag(side: i8) -> &'static str {
    if side > 0 { "bid" } else { "ask" }
}

/// What the generator takes from the fits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketLaw {
    pub hawkes: Parameters,
    /// Mean training-part lots of each trade label, per channel.
    pub marks: Vec<MarkQuantity>,
    /// Per side (bid, ask): OU (kappa, theta, variance) of the best edge.
    pub ou: [(f64, f64, f64); 2],
    /// Variance per second (ticks²) of the official mark: the common
    /// factor of every live own order's edge.
    pub mark_variance: f64,
    pub edge_mesh: [Vec<f64>; 2],
    pub memory_mesh: Vec<f64>,
    /// Jacobi law of the depth imbalance x ∈ [−1, 1]: dx = κ(θ − x)dt +
    /// σ·sqrt(1 − x²)dW, as (κ, θ, σ²); variance 0 at ±1, so the closed
    /// interval is the whole domain (no truncation).
    pub imbalance: (f64, f64, f64),
    pub imbalance_mesh: Vec<f64>,
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
}

/// Probability that one trade of quantity bin `bin` exceeds `ahead` lots:
/// uniform quantities inside a finite bin, the fitted geometric tail beyond.
fn passes(p: &Parameters, channel: usize, bin: usize, edges: &[i64], ahead: i64) -> f64 {
    if bin < edges.len() {
        let lower = if bin == 0 { 1 } else { edges[bin - 1] };
        let upper = edges[bin] - 1;
        if upper < lower {
            return 0.0;
        }
        let above = (upper - ahead).clamp(0, upper - lower + 1);
        above as f64 / (upper - lower + 1) as f64
    } else {
        let law = &p.channels[channel].marks;
        if ahead < law.tail_start {
            1.0
        } else {
            (1.0 - law.tail_success).powf((ahead - law.tail_start + 1) as f64)
        }
    }
}
/// Hawkes intensity of aggressor `channel` trading in bin `bin`, times
/// `factor`.
fn bin_rate(
    g: &Generator,
    p: &Parameters,
    channel: usize,
    bin: usize,
    factor: f64,
) -> Result<Affine> {
    let edges = &g.schema.trade_lots;
    let law = &p.channels[channel].marks;
    let (quantity, weight) = if bin < edges.len() {
        let lower = if bin == 0 { 1 } else { edges[bin - 1] };
        let upper = edges[bin] - 1;
        (lower, (upper - lower + 1).max(1) as f64)
    } else {
        (law.tail_start, 1.0 / law.tail_success)
    };
    let d = g.dimension();
    let mut rate = constant(0.0, d);
    rate.nonlinear.push(Nonlinear::HawkesMark {
        weight: weight * factor,
        parameters: Box::new(p.clone()),
        // The queue-reactive baseline's features: 1 and the book's depth
        // imbalance (the fitted weights' order, `calibrate`).
        features: {
            let mut imbalance = constant(0.0, d);
            imbalance.coefficients[g.imbalance_axis()] = 1.0;
            let features = vec![constant(1.0, d), imbalance];
            if features.len() != p.channels[0].weights.len() {
                return Err("Hawkes baseline weights are not (constant, depth imbalance)".into());
            }
            features
        },
        memory_axes: vec![vec![g.buy_memory()], vec![g.sell_memory()]],
        channel,
        mark: Some(Mark {
            quantity,
            offset: 0,
        }),
        context: MarkContext {
            bounds: vec![None; p.channels.len()],
        },
    });
    Ok(rate)
}
fn scaled(rate: &Affine, factor: f64) -> Affine {
    let mut out = rate.clone();
    out.intercept *= factor;
    for c in &mut out.coefficients {
        *c *= factor;
    }
    for term in &mut out.nonlinear {
        if let Nonlinear::HawkesMark { weight, .. } = term {
            *weight *= factor;
        }
    }
    out
}

/// The live orders of `side` in `mode`, by rank: (slot position in
/// `mode.sides`, state).
fn live(mode: &CatalogMode, side: i8) -> Vec<(usize, SideState)> {
    mode.sides
        .iter()
        .enumerate()
        .filter(|(_, (s, state))| *s == side && matches!(state, SideState::Order { .. }))
        .map(|(i, (_, state))| (i, *state))
        .collect()
}
fn side_busy(mode: &CatalogMode, side: i8) -> bool {
    mode.sides
        .iter()
        .any(|(s, state)| *s == side && state.command().is_some())
}
/// Whether `side` has an in-flight place or cancel whose venue effect is
/// hidden (the state the B3 effectiveness bit describes).
fn latent_side(mode: &CatalogMode, side: i8) -> bool {
    mode.sides.iter().any(|(s, state)| {
        *s == side
            && matches!(
                state,
                SideState::Order {
                    pending: OrderPending::Place(CommandStatus::Attempted)
                        | OrderPending::Cancel(CommandStatus::Attempted),
                    ..
                }
            )
    })
}
/// Whether an order of this state is live at the venue when a trade
/// arrives, given its side's hidden effectiveness bit (A1–D2 review, B3;
/// the time average r/(a + r) it replaces is not the conditional
/// probability at a given command age). A sent place is live once it has
/// taken effect, a sent cancel's order until the cancel has. A prepared
/// place is not sent; a resting order, one with an amend in flight (live
/// at its old quantity) and one whose cancel is not sent are live. A
/// reduce is a reduce-only IOC: it trades on arrival (`program`'s taker
/// fill) and never rests, so no aggressor sweeps it.
fn is_live(state: &SideState, effective: bool) -> bool {
    match state {
        SideState::Order { pending, .. } => match pending {
            OrderPending::Resting
            | OrderPending::Amend { .. }
            | OrderPending::Cancel(CommandStatus::Waiting | CommandStatus::Prepared) => true,
            OrderPending::Place(CommandStatus::Attempted) => effective,
            OrderPending::Cancel(CommandStatus::Attempted) => !effective,
            _ => false,
        },
        _ => false,
    }
}
fn remaining_lots(state: &SideState) -> i64 {
    match state {
        SideState::Order {
            total_lots,
            filled_lots,
            ..
        } => total_lots - filled_lots,
        _ => 0,
    }
}
/// One aggressor volume v of trade bin `bin` swept across the own orders
/// of the side it hits, once (review of #132, item 3): order r starts to
/// fill when v passes c_r = (market volume ahead of its rank) + (remaining
/// lots of the live own orders at better ranks) and takes f_r = min(q_r,
/// (v − c_r)⁺). A latent order (an unacknowledged command, at most one per
/// side under the sequential catalog) is live as the side's hidden
/// effectiveness bit `effective` says (`is_live`); one not live neither
/// fills nor consumes volume. Returns every fill vector (lots per rank)
/// with its probability given that hidden state (the no-fill vector
/// included).
#[allow(clippy::too_many_arguments)]
fn sweep(
    g: &Generator,
    p: &Parameters,
    channel: usize,
    bin: usize,
    orders: &[(usize, SideState)],
    side: i8,
    inventory: i64,
    effective: bool,
) -> Result<Vec<(Vec<i64>, f64)>> {
    let edges = &g.schema.trade_lots;
    let latent = orders
        .iter()
        .filter(|(_, st)| is_live(st, true) != is_live(st, false))
        .count();
    if latent > 1 {
        return Err("more than one unacknowledged command on one side".into());
    }
    let combos: Vec<(Vec<bool>, f64)> = vec![(
        orders
            .iter()
            .map(|(_, st)| is_live(st, effective))
            .collect(),
        1.0,
    )];
    // P(v ≥ x) under the bin's law.
    let survival = |x: i64| -> f64 {
        if x <= 1 {
            1.0
        } else {
            passes(p, channel, bin, edges, x - 1)
        }
    };
    let mut out: BTreeMap<Vec<i64>, f64> = BTreeMap::new();
    for (live_now, weight) in combos {
        let mut ahead_own = 0;
        // A reduce-only order fills only up to the inventory it reduces
        // (the venue refuses the rest), shared by the side's reduce orders.
        let mut reducible = (-i64::from(side) * inventory).max(0);
        let mut starts: Vec<Option<(i64, i64)>> = vec![None; orders.len()];
        for (r, (_, state)) in orders.iter().enumerate() {
            if !live_now[r] {
                continue;
            }
            let mut q = remaining_lots(state);
            if matches!(
                state,
                SideState::Order {
                    reduce_only: true,
                    ..
                }
            ) {
                q = q.min(reducible);
                reducible -= q;
            }
            starts[r] = Some((g.queue_ahead_lots[r] + ahead_own, q));
            ahead_own += q;
        }
        let mut breaks: Vec<i64> = starts
            .iter()
            .flatten()
            .flat_map(|&(c, q)| (1..=q).map(move |k| c + k))
            .collect();
        breaks.sort_unstable();
        breaks.dedup();
        let fills_at = |v: i64| -> Vec<i64> {
            starts
                .iter()
                .map(|s| s.map_or(0, |(c, q)| (v - c).clamp(0, q)))
                .collect()
        };
        // v below the first break: nothing fills.
        let mut lower = 1_i64;
        let mut segments = vec![(lower, breaks.first().copied())];
        for (i, &x) in breaks.iter().enumerate() {
            lower = x;
            segments.push((lower, breaks.get(i + 1).copied()));
        }
        for (from, to) in segments {
            let mass = survival(from) - to.map_or(0.0, survival);
            if mass > 0.0 {
                *out.entry(fills_at(from)).or_insert(0.0) += weight * mass;
            }
        }
    }
    Ok(out.into_iter().collect())
}
/// Price-axis reset of `side` after the live orders at the listed ranks
/// leave: survivors move up, the vacated ranks take the departing first
/// rank's edge (the level just traded through; the next batch conditions
/// them on the real touch).
/// Price-axis reset of `side` after the live orders at the listed ranks
/// leave (ladder: one axis per side, the first order's edge). Orders leave
/// from the front (fills take price priority) or the back (a cancel of the
/// last); survivors keep their ladder. After `j` front orders leave, the
/// new first order is `j · ladder_ticks` behind: the axis moves by that.
/// When every order leaves, the axis keeps the departing first order's
/// edge (the next batch conditions it on the book). Any other removal would
/// break the ladder: an error.
fn remap(
    g: &Generator,
    reset: &mut Reset,
    side: i8,
    orders: &[(usize, SideState)],
    gone: &[usize],
) -> Result<()> {
    let live_count = orders.len();
    let axis = g.edge_axis(side, 0);
    let mut sorted = gone.to_vec();
    sorted.sort_unstable();
    let prefix = sorted.iter().enumerate().all(|(i, r)| i == *r);
    let suffix = sorted
        .iter()
        .rev()
        .enumerate()
        .all(|(i, r)| *r + 1 + i == live_count);
    if prefix && sorted.len() < live_count {
        reset.shift[axis] += rank_offsets(orders)[sorted.len()] as f64;
        Ok(())
    } else if prefix || suffix {
        Ok(())
    } else {
        Err("an order left the middle of a ladder".into())
    }
}

/// Ticks each live order of a side (in rank order) sits behind the side's
/// first: the running sum of the later orders' spacings (B1).
fn rank_offsets(orders: &[(usize, SideState)]) -> Vec<i64> {
    let mut total = 0;
    orders
        .iter()
        .enumerate()
        .map(|(rank, (_, state))| {
            if rank > 0
                && let SideState::Order { gap_ticks, .. } = state
            {
                total += gap_ticks;
            }
            total
        })
        .collect()
}
/// After the live orders at ranks `gone` leave, the first survivor becomes
/// the side's first order: its spacing is 0 (the axis moved by its offset,
/// `remap`); every later survivor keeps its spacing behind its neighbour.
fn rebase(sides: &mut [(i8, SideState)], orders: &[(usize, SideState)], gone: &[usize]) {
    if let Some((slot, _)) = orders
        .iter()
        .enumerate()
        .find(|(rank, _)| !gone.contains(rank))
        .map(|(_, o)| *o)
        && let SideState::Order { gap_ticks, .. } = &mut sides[slot].1
    {
        *gap_ticks = 0;
    }
}

struct Built {
    program: Program,
    fill_labels: Vec<(String, usize)>,
}

/// The whole program for `g` under `law` (no gap laws; those depend on
/// the observation schema's signatures and are added by `calibrate`).
pub fn generate(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Program> {
    // Market-fit values (mark variance, imbalance law) are not part of the
    // user's evaluation mandate: they come from the fit and scale each
    // execution hypothesis' Θ dimensions.
    let mut g = g.clone();
    g.mark_variance = law.mark_variance;
    g.imbalance = law.imbalance;
    g.validate()?;
    Ok(program(&g, law, calibration_version)?.program)
}
fn program(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Built> {
    let d = g.dimension();
    let h = g.hidden();
    let units = g.contract.units();
    let tick_lot = g.contract.notional(units.tick, units.lot)? as f64
        / 10_f64.powi(i32::from(g.contract.money_decimals));
    let adverse_cost = |inventory: i64| -> f64 {
        inventory.unsigned_abs() as f64 * (-g.displacement_bp).max(0.0) / 1e4
            * law.maximum_mark_ticks
            * tick_lot
    };
    let lot = g.contract.units().lot;
    let catalog = g.catalog()?;
    let modes = catalog.modes(lot)?;
    let find =
        |inventory: i64, sides: &[(i8, SideState)]| catalog.find(lot, &modes, inventory, sides);
    let channels = [(0usize, "tb", -1i8), (1usize, "ts", 1i8)]; // buy aggressors hit asks
    let bins = g.schema.trade_lots.len() + 1;
    let mut specs = Vec::with_capacity(modes.len());
    let mut memory = Vec::with_capacity(modes.len());
    let mut edge_wealth = Vec::new();
    let mut resets = Vec::new();
    let mut fill_labels = Vec::new();
    // A fill attachment per (side, rank) for the post templates' links.
    let mut fill_link: BTreeMap<(i8, usize, i64), WealthLink> = BTreeMap::new();
    // The memory jump of a trade label: the bin's one quantity for a
    // finite bin (exact, edges 2, 3, …, K), the training mean for the
    // geometric tail (its jump error is bounded in the calibration caveats).
    let edges = &g.schema.trade_lots;
    let mark_of = |label: &str, _channel: usize| -> i64 {
        let bin: usize = label
            .rsplit_once(":v")
            .and_then(|(_, b)| b.parse().ok())
            .unwrap_or(usize::MAX);
        if bin < edges.len() {
            if bin == 0 { 1 } else { edges[bin - 1] }
        } else {
            law.marks
                .iter()
                .find(|m| m.label == label)
                .map_or(*edges.last().unwrap_or(&1), |m| m.quantity.max(1))
                .max(*edges.last().unwrap_or(&1))
        }
    };
    for (mi, mode) in modes.iter().enumerate() {
        // Edge dynamics.
        let mut drift = vec![constant(0.0, d); d];
        let mut variance = vec![constant(0.0, d); d];
        let mut loadings = vec![0.0; d];
        for (si, side) in [1i8, -1].into_iter().enumerate() {
            let count = live(mode, side).len();
            let axis = g.edge_axis(side, 0);
            if count > 0 {
                // side·(mark − price) at a fixed price: d = side·dM.
                loadings[axis] = f64::from(side);
            } else {
                let (kappa, theta, var) = law.ou[si];
                let mut mean = constant(kappa * theta, d);
                mean.coefficients[axis] = -kappa;
                drift[axis] = mean;
                variance[axis] = constant(var, d);
            }
        }
        // Depth imbalance: the fitted Jacobi law, the same in every mode
        // (own orders are not counted in the public book's law here).
        {
            let axis = g.imbalance_axis();
            let (kappa, theta, sigma2) = law.imbalance;
            let mut mean = constant(kappa * theta, d);
            mean.coefficients[axis] = -kappa;
            drift[axis] = mean;
            let mut x = constant(0.0, d);
            x.coefficients[axis] = 1.0;
            let mut minus = constant(0.0, d);
            minus.coefficients[axis] = -sigma2;
            let mut v = constant(sigma2, d);
            v.nonlinear.push(Nonlinear::Product {
                left: Box::new(minus),
                right: Box::new(x),
            });
            variance[axis] = v;
        }
        let mut observations = Vec::new();
        let mut received = Vec::new();
        // Market trades: one aggressor volume swept once across the own
        // orders of the side it hits (`sweep`): partial fills, latent
        // venue effectiveness, one shared price/wealth path per outcome.
        for (channel, name, hit) in channels {
            let orders = live(mode, hit);
            for bin in 0..bins {
                let base = format!("{name}:v{bin}");
                let rate = bin_rate(g, &law.hawkes, channel, bin, 1.0)?;
                let quantity = mark_of(&base, channel);
                // Each hidden state's sweep (its hypothesis' queue prior and
                // its effectiveness bit of the hit side), merged by fill
                // vector: the outcome's probability under every state k (0
                // where it cannot happen). Only canonical states of this
                // mode carry mass; the others are skipped.
                let mut merged: BTreeMap<Vec<i64>, Vec<f64>> = BTreeMap::new();
                for k in 0..h {
                    if Generator::canonical(k, mode) != k {
                        continue;
                    }
                    let gi = g.under(&g.hypotheses[Generator::hypothesis_of(k)]);
                    for (fills, p) in sweep(
                        &gi,
                        &law.hawkes,
                        channel,
                        bin,
                        &orders,
                        hit,
                        mode.inventory_lots,
                        Generator::latent_bit(k, hit),
                    )? {
                        merged.entry(fills).or_insert_with(|| vec![0.0; h])[k] += p;
                    }
                }
                for (fills, ps) in merged {
                    if ps.iter().all(|p| *p <= 0.0) {
                        continue;
                    }
                    if fills.iter().all(|f| *f == 0) {
                        // No own fill: the public trade alone.
                        if let Some(existing) = observations
                            .iter_mut()
                            .find(|o: &&mut MarkedObservation| o.label == base)
                        {
                            for (i, p) in ps.iter().enumerate() {
                                existing.kernel[i][i] =
                                    add(&existing.kernel[i][i], &scaled(&rate, *p));
                            }
                        } else {
                            observations.push(MarkedObservation {
                                label: base.clone(),
                                kernel: diagonal(h, d, |i| scaled(&rate, ps[i])),
                                wealth: zeros(h, d),
                                reset: identity(mi, d),
                            });
                            received.push((
                                base.clone(),
                                channel,
                                Mark {
                                    quantity,
                                    offset: 0,
                                },
                            ));
                        }
                        continue;
                    }
                    let mut sides = mode.sides.clone();
                    let mut gone = Vec::new();
                    for (r, &f) in fills.iter().enumerate() {
                        if f == 0 {
                            continue;
                        }
                        let (slot, state) = orders[r];
                        let SideState::Order {
                            total_lots,
                            filled_lots,
                            pending,
                            reduce_only,
                            gap_ticks,
                        } = state
                        else {
                            return Err("fill of a slot without an order".into());
                        };
                        let filled = filled_lots + f;
                        sides[slot].1 = if filled < total_lots {
                            // A partial fill: the rest keeps its rank and
                            // its pending command.
                            SideState::Order {
                                total_lots,
                                filled_lots: filled,
                                pending,
                                reduce_only,
                                gap_ticks,
                            }
                        } else {
                            gone.push(r);
                            // A fill before the command's receipt leaves the
                            // command unresolved: its receipt still arrives.
                            match pending {
                                OrderPending::Cancel(status) => {
                                    SideState::Orphan(CommandKind::Cancel, status)
                                }
                                OrderPending::Place(status) => {
                                    SideState::Orphan(CommandKind::Post, status)
                                }
                                OrderPending::Amend { status, .. } => {
                                    SideState::Orphan(CommandKind::Amend, status)
                                }
                                OrderPending::Reduce(status) => {
                                    SideState::Orphan(CommandKind::Reduce, status)
                                }
                                OrderPending::Resting => SideState::Empty,
                            }
                        };
                    }
                    let lots: i64 = fills.iter().sum();
                    let inventory = mode.inventory_lots + i64::from(hit) * lots;
                    rebase(&mut sides, &orders, &gone);
                    let dest = find(inventory, &sides)?.ok_or_else(|| {
                        format!(
                            "catalog not closed: a {name} trade filling {fills:?} from mode {} leaves the catalog",
                            mode.name
                        )
                    })?;
                    let label = execution_label(&base, &modes[dest].name);
                    let mut reset = identity(dest, d);
                    remap(g, &mut reset, hit, &orders, &gone)?;
                    // The fill consumes the path-loss resource by its
                    // adverse-selection bound: the post-fill inventory
                    // revalued at the displaced mark's worse end.
                    reset.shift[g.loss_axis()] = -adverse_cost(inventory);
                    observations.push(MarkedObservation {
                        label: label.clone(),
                        kernel: zeros(h, d),
                        wealth: zeros(h, d),
                        reset,
                    });
                    received.push((
                        label.clone(),
                        channel,
                        Mark {
                            quantity,
                            offset: 0,
                        },
                    ));
                    let filled: Vec<(usize, i64)> = fills
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| **f > 0)
                        .map(|(r, f)| (r, *f))
                        .collect();
                    // One path per hidden state under which the outcome can
                    // happen: θ is static; a side's effectiveness bit stays
                    // while its command is still in flight (a fill of a
                    // sent place proves it live, of a sent cancel's order
                    // that the cancel has not taken effect) and is cleared
                    // once the side has none (`canonical`).
                    let fill_list: Vec<EdgeFill> = filled
                        .iter()
                        .map(|&(r, f)| EdgeFill {
                            liquidity: Liquidity::Maker,
                            side: hit,
                            lots: f,
                            edge_axis: g.edge_axis(hit, r),
                            edge_offset_ticks: rank_offsets(&orders)[r],
                        })
                        .collect();
                    let paths: Vec<EdgePath> = ps
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| **p > 0.0)
                        .map(|(k, p)| EdgePath {
                            source: k,
                            destination: Generator::canonical(k, &modes[dest]),
                            weight: scaled(&rate, *p),
                            fills: fill_list.clone(),
                        })
                        .collect();
                    let first_path = paths.first().map_or(0, |_| 0);
                    edge_wealth.push(EdgeWealthAttachment {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        paths,
                    });
                    resets.push(AdverseSelectionReset {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        side: hit,
                        displacement_bp: g.displacement_bp,
                    });
                    fill_labels.push((label.clone(), mi));
                    // A post, amend or reduce of `lots` at a rank links the
                    // path on which a whole fresh order of that size fills
                    // at once (the template proof books its lots).
                    for (k, &(r, f)) in filled.iter().enumerate() {
                        let fresh = matches!(
                            orders[r].1,
                            SideState::Order { total_lots, filled_lots: 0, .. } if total_lots == f
                        );
                        if !fresh {
                            continue;
                        }
                        fill_link.entry((hit, r, f)).or_insert(WealthLink {
                            mode: mi,
                            flow: FLOW.into(),
                            label: label.clone(),
                            path: first_path,
                            fill: k,
                        });
                    }
                }
            }
        }
        // Command progress (declared delay priors).
        for (slot, (side, state)) in mode.sides.iter().enumerate() {
            let tag = format!("{}{}", side_tag(*side), slot);
            let gap = match state {
                SideState::Order { gap_ticks, .. } => *gap_ticks,
                _ => 0,
            };
            let order = |pending, total_lots, filled_lots, reduce_only| SideState::Order {
                total_lots,
                filled_lots,
                pending,
                reduce_only,
                gap_ticks: gap,
            };
            let largest = *g.order_lots.last().ok_or("no order size")?;
            let (prepare, send, receipt) = (
                1.0 / g.prepare_seconds,
                1.0 / g.send_seconds,
                1.0 / g.receipt_seconds,
            );
            let mut moves: Vec<(String, SideState, f64, bool)> = Vec::new();
            match *state {
                // A held post's size is not in the state: the largest, as
                // the catalog counts it.
                SideState::Orphan(CommandKind::Post, CommandStatus::Waiting) => moves.push((
                    format!("prepare-{tag}"),
                    order(
                        OrderPending::Place(CommandStatus::Prepared),
                        largest,
                        0,
                        false,
                    ),
                    prepare,
                    false,
                )),
                SideState::Orphan(CommandKind::Cancel, CommandStatus::Waiting) => moves.push((
                    format!("prepare-{tag}"),
                    SideState::Orphan(CommandKind::Cancel, CommandStatus::Prepared),
                    prepare,
                    false,
                )),
                SideState::Orphan(kind, CommandStatus::Prepared) => moves.push((
                    format!("send-{tag}"),
                    SideState::Orphan(kind, CommandStatus::Attempted),
                    send,
                    false,
                )),
                SideState::Orphan(_, CommandStatus::Attempted) => {
                    moves.push((format!("receipt-{tag}"), SideState::Empty, receipt, false))
                }
                SideState::Order {
                    total_lots,
                    filled_lots,
                    pending,
                    reduce_only,
                    ..
                } => {
                    let same = |pending| order(pending, total_lots, filled_lots, reduce_only);
                    match pending {
                        OrderPending::Place(CommandStatus::Prepared) => moves.push((
                            format!("send-{tag}"),
                            same(OrderPending::Place(CommandStatus::Attempted)),
                            send,
                            false,
                        )),
                        OrderPending::Reduce(CommandStatus::Prepared) => moves.push((
                            format!("send-{tag}"),
                            same(OrderPending::Reduce(CommandStatus::Attempted)),
                            send,
                            false,
                        )),
                        OrderPending::Place(CommandStatus::Attempted) => moves.push((
                            format!("receipt-{tag}"),
                            same(OrderPending::Resting),
                            receipt,
                            false,
                        )),
                        // A reduce-only IOC in flight (the kernel's protective
                        // exit) has no transition here: its fill (partial,
                        // rejected, at better prices) needs the executable
                        // depth the state does not carry (review of #132).
                        // Such states are outside the value's model; the
                        // safety exit, not the QVI, handles them.
                        OrderPending::Reduce(CommandStatus::Attempted) => {}
                        OrderPending::Amend {
                            status: CommandStatus::Prepared,
                            new_total_lots,
                        } => moves.push((
                            format!("send-{tag}"),
                            same(OrderPending::Amend {
                                status: CommandStatus::Attempted,
                                new_total_lots,
                            }),
                            send,
                            false,
                        )),
                        // The amend's receipt: the order now has its new
                        // quantity at the same price.
                        OrderPending::Amend {
                            status: CommandStatus::Attempted,
                            new_total_lots,
                        } => moves.push((
                            format!("receipt-{tag}"),
                            order(
                                OrderPending::Resting,
                                new_total_lots,
                                filled_lots,
                                reduce_only,
                            ),
                            receipt,
                            false,
                        )),
                        OrderPending::Cancel(CommandStatus::Waiting) => moves.push((
                            format!("prepare-{tag}"),
                            same(OrderPending::Cancel(CommandStatus::Prepared)),
                            prepare,
                            false,
                        )),
                        OrderPending::Cancel(CommandStatus::Prepared) => moves.push((
                            format!("send-{tag}"),
                            same(OrderPending::Cancel(CommandStatus::Attempted)),
                            send,
                            false,
                        )),
                        OrderPending::Cancel(CommandStatus::Attempted) => {
                            moves.push((format!("receipt-{tag}"), SideState::Empty, receipt, true))
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            for (base, next, rate, removes) in moves {
                let mut sides = mode.sides.clone();
                sides[slot].1 = next;
                let orders = live(mode, *side);
                let removed = if removes {
                    let rank = orders
                        .iter()
                        .position(|(s, _)| *s == slot)
                        .ok_or("cancelled order has no rank")?;
                    rebase(&mut sides, &orders, &[rank]);
                    Some(rank)
                } else {
                    None
                };
                let dest = find(mode.inventory_lots, &sides)?.ok_or_else(|| {
                    format!(
                        "catalog not closed: {base} from mode {} leaves the catalog",
                        mode.name
                    )
                })?;
                let mut reset = identity(dest, d);
                if let Some(rank) = removed {
                    remap(g, &mut reset, *side, &orders, &[rank])?;
                }
                // The delay's rate under each hidden state (its hypothesis'
                // delays scaled), from the canonical states of this mode to
                // their canonical image in the destination: a receipt ends
                // the side's hidden effect, a send starts it at "not yet".
                let mut kernel = zeros(h, d);
                for k in 0..h {
                    if Generator::canonical(k, mode) != k {
                        continue;
                    }
                    kernel[k][Generator::canonical(k, &modes[dest])] = constant(
                        rate / g.hypotheses[Generator::hypothesis_of(k)].delay_multiplier,
                        d,
                    );
                }
                observations.push(MarkedObservation {
                    label: execution_label(&base, &modes[dest].name),
                    kernel,
                    wealth: zeros(h, d),
                    reset,
                });
            }
        }
        memory.push(MemoryAttachment {
            mode: mi,
            flow: FLOW.into(),
            parameters: law.hawkes.clone(),
            axes: vec![vec![g.buy_memory()], vec![g.sell_memory()]],
            received_marks: received,
        });
        specs.push(ModeSpec {
            resource_rank: 64 - mode.commands() as u64,
            flows: vec![FlowSpec {
                scheduled: None,
                id: FLOW.into(),
                plan: CommandPlan { commands: vec![] },
                // θ is a static parameter; the only hidden transitions are
                // the venue effects of in-flight commands (B3): a side's
                // bit 0 → 1 at rate 1/a (a its hypothesis' activation
                // delay), with no observable event.
                hidden_rates: {
                    let mut rates = zeros(h, d);
                    for k in 0..h {
                        if Generator::canonical(k, mode) != k {
                            continue;
                        }
                        let a = g.activation_seconds
                            * g.hypotheses[Generator::hypothesis_of(k)].delay_multiplier;
                        for side in [1i8, -1] {
                            if latent_side(mode, side) && !Generator::latent_bit(k, side) {
                                rates[k][Generator::with_bit(k, side, true)] = constant(1.0 / a, d);
                            }
                        }
                    }
                    rates
                },
                hidden_wealth: zeros(h, d),
                drift,
                variance,
                factors: if loadings.iter().any(|u| *u != 0.0) {
                    vec![FactorSpec {
                        loadings,
                        variance: constant(law.mark_variance, d),
                    }]
                } else {
                    vec![]
                },
                wealth_rate: vec![constant(0.0, d); h],
                observations,
            }],
            interventions: vec![],
            terminal: vec![constant(0.0, d); h],
            resolved_boundary: None,
        });
    }
    // Interventions under the sequential policy: only on a side with no
    // unresolved command; a post appends the next rank, a cancel withdraws
    // a resting order.
    let mut templates = Vec::new();
    for (mi, mode) in modes.iter().enumerate() {
        for side in [1i8, -1] {
            if side_busy(mode, side) {
                continue;
            }
            let orders = live(mode, side);
            let mut actions: Vec<(
                String,
                TemplateCommand,
                Vec<(i8, SideState)>,
                // (axis, shift, anchor axis of a post behind an own order)
                Option<(usize, f64, Option<usize>)>,
            )> = Vec::new();
            let empty_slot = mode
                .sides
                .iter()
                .position(|(s, state)| *s == side && *state == SideState::Empty);
            // Posts: every size and offset at the next rank.
            if orders.len() < g.levels
                && let Some(slot) = empty_slot
            {
                for &lots in &g.order_lots {
                    let Some(link) = fill_link.get(&(side, orders.len(), lots)) else {
                        continue;
                    };
                    // Price-time order (review of #132 P0-C): the first order
                    // of a side is placed from the book's best; every later
                    // one strictly behind the side's previous own order, so
                    // identity rank is price rank and no two own orders of
                    // a side share a price (FIFO and amend priority loss
                    // then never reorder them).
                    let rank = orders.len();
                    let anchor = rank.checked_sub(1);
                    let offsets: Vec<i64> = match anchor {
                        // Not ahead of the touch: improving the best price is
                        // outside the supported action domain.
                        None => g.post_offsets.iter().copied().filter(|o| *o <= 0).collect(),
                        // B1: any allowed spacing behind the previous own
                        // order (side-relative).
                        Some(_) => g.spacings().iter().map(|d| -d).collect(),
                    };
                    for &offset in &offsets {
                        let mut sides = mode.sides.clone();
                        sides[slot].1 = SideState::Order {
                            total_lots: lots,
                            filled_lots: 0,
                            pending: OrderPending::Place(CommandStatus::Prepared),
                            reduce_only: false,
                            gap_ticks: if anchor.is_some() { -offset } else { 0 },
                        };
                        let axis = g.edge_axis(side, rank);
                        // `post_offsets` are side-relative (negative behind
                        // the touch: a lower bid, a higher ask); the template
                        // price offset is in absolute price ticks.
                        let price_offset = i64::from(side) * offset;
                        actions.push((
                            format!(
                                "post-{}{}x{lots}{}",
                                side_tag(side),
                                orders.len(),
                                if offset == 0 {
                                    String::new()
                                } else {
                                    format!("{offset:+}")
                                }
                            ),
                            TemplateCommand {
                                action: TemplateAction::Post {
                                    side,
                                    price: Price {
                                        axis,
                                        offset_ticks: price_offset,
                                        behind_slot: anchor,
                                    },
                                    lots,
                                },
                                wealth_links: vec![link.clone()],
                            },
                            sides,
                            // The first order moves the side's axis to its
                            // edge; a ladder order leaves the axis (the
                            // first order's edge) unchanged.
                            Some((
                                axis,
                                if anchor.is_some() {
                                    0.0
                                } else {
                                    -(f64::from(side) * price_offset as f64)
                                },
                                None,
                            )),
                        ));
                    }
                }
            }
            // Amends: a resting order's quantity to another size above its
            // fills, at the same price.
            for (rank, (slot, state)) in orders.iter().enumerate() {
                if let SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Resting,
                    reduce_only: false,
                    gap_ticks,
                } = *state
                {
                    for &lots in &g.order_lots {
                        if lots == total_lots || lots <= filled_lots {
                            continue;
                        }
                        let Some(link) = fill_link.get(&(side, rank, lots)) else {
                            continue;
                        };
                        let mut sides = mode.sides.clone();
                        sides[*slot].1 = SideState::Order {
                            total_lots,
                            filled_lots,
                            pending: OrderPending::Amend {
                                status: CommandStatus::Prepared,
                                new_total_lots: lots,
                            },
                            reduce_only: false,
                            gap_ticks,
                        };
                        let axis = g.edge_axis(side, rank);
                        actions.push((
                            format!("amend-{}{rank}x{lots}", side_tag(side)),
                            TemplateCommand {
                                action: TemplateAction::Amend {
                                    slot: Slot { side, index: rank },
                                    price: Price {
                                        axis,
                                        offset_ticks: 0,
                                        // At the amended order's own price.
                                        behind_slot: Some(rank),
                                    },
                                    total_lots: lots,
                                },
                                wealth_links: vec![link.clone()],
                            },
                            sides,
                            Some((axis, 0.0, None)),
                        ));
                    }
                }
            }
            for (rank, (slot, state)) in orders.iter().enumerate() {
                // Only the first or the last order: a cancel in the middle
                // would break the ladder the one axis prices.
                if rank != 0 && rank + 1 != orders.len() {
                    continue;
                }
                if let SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Resting,
                    reduce_only,
                    gap_ticks,
                } = *state
                {
                    let mut sides = mode.sides.clone();
                    sides[*slot].1 = SideState::Order {
                        total_lots,
                        filled_lots,
                        pending: OrderPending::Cancel(CommandStatus::Prepared),
                        reduce_only,
                        gap_ticks,
                    };
                    actions.push((
                        format!("cancel-{}{rank}", side_tag(side)),
                        TemplateCommand {
                            action: TemplateAction::Cancel {
                                slot: Slot { side, index: rank },
                            },
                            wealth_links: vec![],
                        },
                        sides,
                        None,
                    ));
                }
            }
            for (id, command, sides, shift) in actions {
                let Some(dest) = find(mode.inventory_lots, &sides)? else {
                    // Outside the catalog: not offered (policy restriction).
                    continue;
                };
                let mut reset = identity(dest, d);
                if let Some((axis, by, anchor)) = shift {
                    if let Some(anchor) = anchor {
                        // The new order's edge is the anchor order's edge
                        // plus the shift.
                        if reset.couplings.is_empty() {
                            reset.couplings = vec![vec![0.0; d]; d];
                        }
                        reset.scale[axis] = 0.0;
                        reset.couplings[axis] = vec![0.0; d];
                        reset.couplings[axis][anchor] = 1.0;
                    }
                    reset.shift[axis] = by;
                }
                specs[mi].interventions.push(InterventionSpec {
                    id: id.clone(),
                    plan: CommandPlan { commands: vec![] },
                    reset,
                    wealth: constant(0.0, d),
                });
                templates.push(Template {
                    mode: mi,
                    action_id: id,
                    commands: vec![command],
                });
            }
        }
    }
    let parameter_sha256 = fingerprint(&law.hawkes)?;
    let memory_basis_sha256 = fingerprint(&(
        &law.hawkes.beta,
        law.hawkes
            .channels
            .iter()
            .map(|c| (c.kind, c.mark_scale))
            .collect::<Vec<_>>(),
    ))?;
    let domain = Domain {
        axes: g
            .posterior_axes()
            .into_iter()
            .chain((0..2).map(|i| law.edge_mesh[i].clone()))
            .chain([
                law.memory_mesh.clone(),
                law.memory_mesh.clone(),
                law.imbalance_mesh.clone(),
                (0..g.loss_points)
                    .map(|k| g.loss_budget * k as f64 / (g.loss_points - 1) as f64)
                    .collect(),
            ])
            .collect(),
        modes: modes.len(),
        simplex_prefix: g.offset(),
        maximum_nodes: g.maximum_nodes,
    };
    let support_sha256 = fingerprint(&domain.axes)?;
    let end = g.expires_ns as f64 / 1e9;
    let mut program = Program {
        execution: Some(Execution {
            maximum_slots: 2 * g.levels,
            templates,
            catalog: Some(catalog.clone()),
        }),
        identity: g.contract.identity.clone(),
        contract: Some(g.contract.clone()),
        feature_version: format!(
            "builder-v2:quote-edge-ranks{}+hawkes-memory+depth-imbalance{}",
            g.levels, g.imbalance_levels
        ),
        observation_version: "builder-v1:trade-bins".into(),
        calibration_version: calibration_version.into(),
        dimension: d,
        hidden_states: h,
        // One hidden state per (execution hypothesis, bid effect, ask
        // effect); the market (Hawkes) parameters and their memory basis
        // are shared.
        hypotheses: (0..h)
            .map(|k| HiddenHypothesis {
                id: format!(
                    "{}|bid{}ask{}",
                    g.hypotheses[Generator::hypothesis_of(k)].id,
                    u8::from(Generator::latent_bit(k, 1)),
                    u8::from(Generator::latent_bit(k, -1))
                ),
                parameter_sha256: parameter_sha256.clone(),
                memory_basis_sha256: memory_basis_sha256.clone(),
                memory_axes: vec![g.buy_memory(), g.sell_memory()],
                support_sha256: support_sha256.clone(),
            })
            .collect(),
        action_qualifications: vec![],
        modes: specs,
        risk_budgets: vec![],
        memory,
        joint_wealth: vec![],
        adverse_selection: Some(AdverseSelection {
            estimate_sha256: g.displacement_estimate_sha256()?,
            resets,
        }),
        domain,
        numerical: Options {
            start: end - g.window_seconds,
            end,
            time_step: g.time_step_seconds,
            maximum_steps: g.maximum_steps,
            // Per side: posts (sizes × offsets), reduces (sizes), amends
            // (ranks × sizes) and cancels (ranks); plus the flows.
            maximum_actions: {
                let sizes = g.order_lots.len();
                2 * (sizes * g.post_offsets.len().max(g.spacings().len())
                    + sizes
                    + g.levels * sizes
                    + g.levels)
                    + 4
            },
            maximum_branches: 64,
            cfl: 0.5,
        },
        refinement: None,
        binding: Binding {
            features: g.features(),
            mode_signatures: modes.iter().map(|m| m.signature.clone()).collect(),
            observation: g.observation(),
        },
        baseline_action: FLOW.into(),
        expires_ns: g.expires_ns,
        maximum_review_seconds: g.maximum_review_seconds,
        edge_wealth,
        edge_accounting: Some(EdgeAccounting {
            minimum_mark_ticks: law.minimum_mark_ticks,
            maximum_mark_ticks: law.maximum_mark_ticks,
            drift_bound_ticks_per_second: g.drift_bound_ticks_per_second,
            exit_ticks: g.exit_ticks,
            failed_exit_probability: g.failed_exit_probability,
            failed_exit_ticks: g.failed_exit_ticks,
        }),
        // No taper (review of #132, item 2): the edge axes are truncated
        // axes; a move past a mesh end is an exit valued with the close-out,
        // and its probability bound enters the truncation term.
        edge_taper: vec![],
        clock: None,
        // Public data cannot identify the outside flow's response to an own
        // quote that improves the best price or holds much of a level
        // (§5.3): the supported domain excludes both.
        action_support: Some(mm_core::joint::qvi_runtime::ActionSupportManifest {
            maximum_order_lots: *g.order_lots.last().ok_or("no order size")?,
            kinds: vec!["post".into(), "amend".into(), "cancel".into()],
            improve_best: false,
            maximum_level_share: g.maximum_level_share,
            evidence_sha256: fingerprint(&calibration_version)?,
            ladder_ticks: Some(g.ladder_ticks),
            exit_ticks: Some(g.exit_ticks),
            ladder_spacings: Some(g.spacings()),
        }),
    };
    // The path-loss resource's terminal claim: the close-out of the worst
    // reachable inventory, the same cost the terminal value books
    // (`Program::edge_close_out_costs`).
    let closes = program.edge_close_out_costs()?;
    program.risk_budgets = vec![RiskBudget {
        axis: g.loss_axis(),
        terminal_loss: closes
            .iter()
            .map(|cost| vec![constant(*cost, d); h])
            .collect(),
        minimum: 0.0,
        maximum: g.loss_budget,
    }];
    Ok(Built {
        program,
        fill_labels,
    })
}
/// An h × h matrix of affines with `f(i)` on the diagonal, 0 elsewhere.
fn diagonal(h: usize, d: usize, f: impl Fn(usize) -> Affine) -> Vec<Vec<Affine>> {
    (0..h)
        .map(|i| {
            (0..h)
                .map(|j| if i == j { f(i) } else { constant(0.0, d) })
                .collect()
        })
        .collect()
}
fn zeros(h: usize, d: usize) -> Vec<Vec<Affine>> {
    vec![vec![constant(0.0, d); h]; h]
}
fn add(a: &Affine, b: &Affine) -> Affine {
    let mut out = a.clone();
    out.intercept += b.intercept;
    for (x, y) in out.coefficients.iter_mut().zip(&b.coefficients) {
        *x += y;
    }
    out.nonlinear.extend(b.nonlinear.iter().cloned());
    out
}

fn quantile(values: &mut [f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let k = ((values.len() - 1) as f64 * q).round() as usize;
    Some(values[k])
}
fn mesh(values: &mut [f64], points: usize) -> Result<Vec<f64>> {
    let lo = quantile(values, 0.01).ok_or("empty axis data")?;
    let hi = quantile(values, 0.99).ok_or("empty axis data")?;
    let (lo, hi) = if hi > lo {
        (lo, hi)
    } else {
        (lo - 1.0, lo + 1.0)
    };
    let n = points.max(2);
    Ok((0..n)
        .map(|k| lo + (hi - lo) * k as f64 / (n - 1) as f64)
        .collect())
}
/// Training-part series of feature `axis` (each sequence its own path).
fn series(dataset: &Dataset, axis: usize, split: f64) -> Vec<Vec<(f64, f64)>> {
    dataset
        .sequences
        .iter()
        .map(|s| {
            s.received
                .iter()
                .filter(|r| r.end <= split)
                .filter_map(|r| r.features.get(axis).copied().flatten().map(|x| (r.end, x)))
                .collect()
        })
        .collect()
}

/// The generated calibration: fits on the training part, the whole program
/// from them, the computed error terms, the batch labels of the observed
/// signatures and the report `release_calibration::qualifications` reads.
pub fn calibrate(
    plan: &Plan,
    g: &Generator,
    dataset_bytes: &[u8],
) -> Result<(ReleaseBuild, Report, String)> {
    g.validate()?;
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    if fingerprint(&dataset.spec.features)? != fingerprint(&g.features())? {
        return Err("dataset was not exported with this generator's features".into());
    }
    if dataset.spec.schema.as_ref() != Some(&g.schema) {
        return Err("dataset was not exported with this generator's observation schema".into());
    }
    let dataset_sha256 = crate::hash(dataset_bytes);
    let plan_sha256 = crate::hash(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
    let split = split_time(&dataset, g.holdout_fraction)?
        .ok_or("dataset too short for a train/held-out split")?;
    let mut caveats = vec![
        "own-order queue position and command delays are a finite hypothesis grid around declared priors (the hidden states; the online filter learns b(θ) from own fills, no-fill survival and receipts); the post-fill displacement is a declared prior; none is identified by public data, so the release is diagnostic and admits no new risk".to_string(),
        "live own orders' edges move with one common mark factor; an empty rank's best edge follows its own fitted OU law, independent of the mark factor".to_string(),
        "public gap and delayed historical-trade batches have no released law: online they freeze the posterior until it is re-filtered (gap = unknown)".to_string(),
        "queue/delay/action-offset/parameter re-solves are sensitivity scenarios, recorded in the unknown error terms' reasons, not error bounds".to_string(),
        "path-loss resource (A1–D2 review, D1): the recursion r' = r − c(fill) is time-consistent and charges fill costs only; the total marked-wealth risk is bounded by the Core instead: after every event it latches liquidation_loss_limit (a Reduce exit) at the first crossing of the mandate's maximum loss by marked loss plus the contract's exit reserve on the open position; the exit reserve is declared, not a proven bound on the realized exit".to_string(),
        "terminal G_g (A1–D2 review, D2): the worst-reachable-inventory close-out at exit_ticks (failed_exit_ticks on the failed branch) is a declared exit law; online new risk is admitted only while the live book (own orders excluded, inside coverage) closes each reachable extreme within exit_ticks on average (ActionSupportManifest::exit_ticks), so the declared law holds at admission time; its persistence until T, delayed exits, liquidation and ADL are not proven".to_string(),
        "ladder spacing (A1–D2 review, B1): a side's later orders sit any vector (d_1, …, d_{L−1}) over the declared spacing set behind each other, each spacing part of the execution state, all priced from the side's one axis (exact: the mark moves every order alike, prefix/suffix removal rebases the axis by the new first's offset); spacings outside the set, middle cancels and price amends remain outside the action set, and each rank keeps its declared queue-ahead prior whatever its spacing, so action_restriction stays Unknown".to_string(),
        "command effectiveness (A1–D2 review, B3): hidden execution states {sent not yet effective, effective not acknowledged, acknowledged}: a side's in-flight place or cancel takes effect at rate 1/a, a latent order fills only in the effective state, and a public trade with no own fill updates the posterior by Bayes; exact for the declared exponential activation delay, independent of the receipt (the activation-delay law itself is a declared prior)".to_string(),
        "joint public/private labelling (A1–D2 review, B2): every public trade that may contain an own fill is held (several at once) until its notification or the declared bound; a notification is associated with exactly one held trade by venue trade id (own fill id inside the aggregate's [first, last] range), earlier held trades are released without own fill (in-order user-stream delivery), and ambiguous, multi-trade or misordered cases are model faults, not guesses; the value lost while economic decisions wait (protective exits do not wait) is not certified".to_string(),
        "QVI numerics (A1–D2 review, A1/A2): common-factor steps land on a mesh level of every loaded coordinate (no interpolation), which makes the factor generator locally consistent at the nodes; the multi-event term bounds the numerical chain against its exact matrix exponential only, not mesh, truncation or model error".to_string(),
        "protective reduce: not a value action (no executable-depth law for an IOC's partial, rejected or better-price outcomes); a reduce the kernel's safety exit sends leaves the state outside the value's model".to_string(),
        "funding: the authorization ends before the venue's next funding settlement (next_funding_ns), so no funding cash flow is inside the problem".to_string(),
    ];
    // Hawkes of aggressor trades.
    let hawkes_plan = HawkesPlan {
        memory: 0,
        channels: vec![
            HawkesChannelPlan {
                kind: EventKind::ConsumeAsk,
                aggressor_side: 1,
            },
            HawkesChannelPlan {
                kind: EventKind::ConsumeBid,
                aggressor_side: -1,
            },
        ],
        mark_edges: g.schema.trade_lots.clone(),
        cap_multiple: 10.0,
        options: FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-6,
            objective_tolerance: 1e-9,
        },
        execution_latency_seconds: g.send_seconds,
    };
    let mut request = hawkes_request(&hawkes_plan, &dataset, g.holdout_fraction)?;
    request.split_time = Some(split);
    // Queue-reactive baseline (review of #132, item 1): the recorded depth
    // imbalance of the book at every record is the baseline covariate,
    // piecewise constant between records (the windows are the sequences
    // with records, in order, as `hawkes_windows` builds them).
    // Column of the depth imbalance among the dataset's features.
    let imbalance_axis = g.feature_index(g.imbalance_axis());
    let mut paths = Vec::new();
    for sequence in dataset.sequences.iter().filter(|s| !s.received.is_empty()) {
        let observed: Vec<(f64, Vec<f64>)> = sequence
            .received
            .iter()
            .filter_map(|r| {
                r.features
                    .get(imbalance_axis)
                    .copied()
                    .flatten()
                    .map(|x| (r.end, vec![x]))
            })
            .collect();
        let initial = sequence
            .initial_features
            .get(imbalance_axis)
            .copied()
            .flatten();
        let mut path = Vec::with_capacity(observed.len() + 1);
        if let Some(x) = initial {
            path.push((sequence.start, vec![x]));
        }
        path.extend(observed);
        if path.is_empty() {
            return Err("a sequence has no observed depth imbalance: re-export".into());
        }
        paths.push(path);
    }
    if paths.len() != request.windows.len() {
        return Err("depth-imbalance paths do not match the Hawkes windows".into());
    }
    request.covariates = 1;
    for (window, path) in request.windows.iter_mut().zip(paths) {
        // Review of #132 (P0-D): no covariate value is moved back in time.
        // Where the imbalance is first observed after the sequence start,
        // the window's likelihood exposure starts there; the trades before
        // it only warm the memory (`EventWindow::warmup`).
        let first = path[0].0;
        if first > window.start {
            let (before, after): (Vec<_>, Vec<_>) =
                window.events.iter().copied().partition(|e| e.0 < first);
            window.warmup.extend(before);
            window.events = after;
            window.start = first.min(window.end);
        }
        window.covariates = path;
    }
    // A window whose covariate appears only at its end has no exposure.
    request.windows.retain(|w| w.end > w.start);
    let held_back = dataset
        .sequences
        .iter()
        .filter(|s| {
            !s.received.is_empty()
                && s.initial_features
                    .get(imbalance_axis)
                    .copied()
                    .flatten()
                    .is_none()
        })
        .count();
    if held_back > 0 {
        caveats.push(format!(
            "{held_back} sequences start without an observed depth imbalance: their Hawkes likelihood starts at its first observation (earlier trades only warm the memory)"
        ));
    }
    let hawkes = fitting::fit_hawkes(&request)?;
    let parameters = hawkes
        .parameters
        .clone()
        .ok_or_else(|| format!("Hawkes fit: {}", hawkes.status))?;
    // A1–D2 review, C1: the compensator is exact; the Collatz–Wielandt
    // certificate bounds the spectral radius of the integrated kernel
    // Σ_k A_ejk (≥ the branching matrix, g < 1), so the linear Hawkes
    // dominating the capped queue-reactive intensity is stable. That is not
    // joint stationarity or ergodicity of (depth imbalance, memory, events):
    // the baseline covariate is fitted as an exogenous Jacobi path.
    {
        let (radius, _) =
            mm_core::joint::numeric::stability_certificate(&parameters.integrated(), 1e-6, 10_000)?;
        caveats.push(format!(
            "Hawkes: spectral radius of the integrated kernel certified ≤ {radius:e} < 1 (dominating linear process stable); joint stationarity/ergodicity with the depth-imbalance covariate is not proven and estimator consistency is not claimed"
        ));
    }
    // Memory jump of a tail trade (q ≥ K): Δh = β·q/(q + κ) ∈ [β·K/(K + κ),
    // β), so the representative quantity is off by at most β·κ/(K + κ) per
    // tail trade (review of #132, item 5). Finite bins are exact.
    {
        let k = *g.schema.trade_lots.last().ok_or("empty trade bins")? as f64;
        let beta = parameters.beta.first().copied().unwrap_or(0.0);
        let bounds: Vec<String> = parameters
            .channels
            .iter()
            .enumerate()
            .map(|(c, ch)| {
                format!(
                    "channel {c}: {:e}",
                    beta * ch.mark_scale / (k + ch.mark_scale)
                )
            })
            .collect();
        caveats.push(format!(
            "memory jump of a trade in the tail bin (>= {k} lots) uses the training mean; its error per tail trade is at most beta*markScale/(K + markScale): {}",
            bounds.join(", ")
        ));
    }
    caveats.push(
        "the rest of a partially filled order keeps its rank's declared queue-ahead prior (its true position is part of the unidentified own-execution state)"
            .into(),
    );
    let bins = g.schema.trade_lots.len() + 1;
    let mut labels = Vec::new();
    for (channel, name) in [(0usize, "tb"), (1usize, "ts")] {
        for bin in 0..bins {
            labels.push((format!("{name}:v{bin}"), channel));
        }
    }
    let marks = label_mark_quantities(&dataset, &labels, &hawkes_plan.channels, Some(split));
    // Edges: the rank-0 axis of each side is the side's best edge in a
    // public recording (no own order).
    let mut mean_reverting = Vec::new();
    let mut ou = [(0.0, 0.0, 0.0); 2];
    let mut edge_mesh = [vec![], vec![]];
    for (si, side) in [1i8, -1].into_iter().enumerate() {
        let axis = g.feature_index(g.edge_axis(side, 0));
        let request = DiffusionRequest {
            series: series(&dataset, axis, f64::INFINITY),
            holdout_fraction: g.holdout_fraction,
            split_time: Some(split),
        };
        let fit = fitting::fit_mean_reverting_sampled(&request, g.edge_sampling_seconds)?;
        if fit.status == fitting::NO_DATA || !(fit.kappa.is_finite() && fit.kappa > 0.0) {
            return Err(format!(
                "edge {side}: no mean-reverting fit ({})",
                fit.status
            ));
        }
        ou[si] = (fit.kappa, fit.theta, fit.variance);
        let mut values: Vec<f64> = series(&dataset, axis, split)
            .into_iter()
            .flatten()
            .map(|(_, x)| x)
            .collect();
        edge_mesh[si] = mesh(&mut values, g.edge_points)?;
        mean_reverting.push((axis, fit));
    }
    // A1–D2 review, A1: the mark factor loads both sides' edge axes (±1).
    // Its Kushner step must land on a mesh level of both at once (no
    // interpolation, which is monotone but inconsistent along a diagonal),
    // so both meshes share one spacing: the larger span over the same
    // number of cells, each mesh keeping its own lower end.
    {
        let cells = (g.edge_points.max(2) - 1) as f64;
        let span = edge_mesh
            .iter()
            .map(|m| m[m.len() - 1] - m[0])
            .fold(0.0_f64, f64::max);
        let spacing = span / cells;
        if !(spacing.is_finite() && spacing > 0.0) {
            return Err("edge meshes: degenerate common spacing".into());
        }
        for m in &mut edge_mesh {
            let lo = m[0];
            *m = (0..=cells as usize)
                .map(|k| lo + spacing * k as f64)
                .collect();
        }
    }
    // Depth imbalance: a Jacobi law dx = κ(θ − x)dt + σ·sqrt(1 − x²)dW on
    // [−1, 1]. κ and θ from the mean-reverting fit; σ² from its average
    // instantaneous variance, σ²_OU = σ²·E[1 − x²] over the training values.
    let (imbalance, imbalance_mesh) = {
        let request = DiffusionRequest {
            series: series(&dataset, imbalance_axis, f64::INFINITY),
            holdout_fraction: g.holdout_fraction,
            split_time: Some(split),
        };
        let fit = fitting::fit_mean_reverting_sampled(&request, g.edge_sampling_seconds)?;
        if fit.status == fitting::NO_DATA || !(fit.kappa.is_finite() && fit.kappa > 0.0) {
            return Err(format!(
                "depth imbalance: no mean-reverting fit ({})",
                fit.status
            ));
        }
        let mut values: Vec<f64> = series(&dataset, imbalance_axis, split)
            .into_iter()
            .flatten()
            .map(|(_, x)| x)
            .collect();
        let room = values.iter().map(|x| 1.0 - x * x).sum::<f64>() / values.len().max(1) as f64;
        if !(room.is_finite() && room > 0.0) {
            return Err("depth imbalance: no interior training values".into());
        }
        let theta = fit.theta.clamp(-1.0, 1.0);
        let law = (fit.kappa, theta, fit.variance / room);
        // A1–D2 review, B5. With κ > 0 and |θ| ≤ 1 the closed interval
        // [−1, 1] is invariant (diffusion 0 and drift inward at ±1), which is
        // all the solve uses (the mesh contains ±1). The endpoints are
        // unattainable from the interior only under Feller's condition
        // κ(1 ± θ) ≥ σ² (Y = (x + 1)/2 is the standard [0, 1] Jacobi
        // diffusion); otherwise the fitted law reaches them. σ²_OU/E[1 − x²]
        // → σ² holds for a stationary ergodic Jacobi path sampled at a fixed
        // interval; the resampled book imbalance (last value before each
        // sample) of a jump process is not that, so no consistency is claimed.
        let (kappa, sigma2) = (law.0, law.2);
        let feller = [kappa * (1.0 + theta), kappa * (1.0 - theta)];
        caveats.push(if feller.iter().all(|f| *f >= sigma2) {
            format!(
                "depth imbalance Jacobi law: Feller condition holds (κ(1+θ) = {:e}, κ(1−θ) = {:e} ≥ σ² = {sigma2:e}): ±1 unattainable from the interior; estimator consistency not claimed (resampled jump observations)",
                feller[0], feller[1]
            )
        } else {
            format!(
                "depth imbalance Jacobi law: Feller condition fails (κ(1+θ) = {:e}, κ(1−θ) = {:e}, σ² = {sigma2:e}): an endpoint is attainable; the closed interval stays invariant (the mesh contains ±1) but no boundary-unattainability is assumed; estimator consistency not claimed (resampled jump observations)",
                feller[0], feller[1]
            )
        });
        let mut mesh = mesh(&mut values, g.imbalance_points)?;
        let last = mesh.len() - 1;
        mesh[0] = -1.0;
        mesh[last] = 1.0;
        mesh.dedup();
        if mesh.len() < 2 {
            return Err("depth imbalance: degenerate mesh".into());
        }
        mean_reverting.push((imbalance_axis, fit));
        (law, mesh)
    };
    // The official mark (ticks) of every record: the common factor of the
    // live own orders' edges.
    let mark_series: Vec<Vec<(f64, f64)>> = dataset
        .sequences
        .iter()
        .zip(&dataset.annotations)
        .map(|(s, notes)| {
            s.received
                .iter()
                .zip(notes)
                .filter_map(|(r, n)| n.mark_ticks.map(|m| (r.end, m)))
                .collect()
        })
        .collect();
    if mark_series.iter().all(|s| s.is_empty()) {
        return Err(
            "dataset has no official mark series (exported before mark_ticks): re-export".into(),
        );
    }
    let mark_diffusion = fitting::fit_diffusion(&DiffusionRequest {
        series: mark_series,
        holdout_fraction: g.holdout_fraction,
        split_time: Some(split),
    })?;
    if mark_diffusion.status == fitting::NO_DATA
        || !(mark_diffusion.variance.is_finite() && mark_diffusion.variance >= 0.0)
    {
        return Err(format!(
            "official mark: no diffusion fit ({})",
            mark_diffusion.status
        ));
    }
    // Memory mesh: the memory of each channel along the training records,
    // computed by the Core's own update (`hawkes::Memory::advance` and
    // `excite`, Δh = β·q/(q + markScale) with the record's summed lots q)
    // from the same events the Hawkes fit used, so the mesh covers the
    // states the online feature reaches. The program reads one basis per
    // channel (`ObservedMemory { basis: 0 }`): a fit with more decay rates
    // would need a memory axis per rate.
    if parameters.beta.len() != 1 {
        return Err(format!(
            "Hawkes fit has {} decay rates; the generator has one memory axis per channel",
            parameters.beta.len()
        ));
    }
    let mut memory_values = vec![0.0];
    for (sequence, notes) in dataset.sequences.iter().zip(&dataset.annotations) {
        let mut memory = mm_core::joint::hawkes::Memory::empty(&parameters, sequence.start)?;
        for (record, note) in sequence.received.iter().zip(notes) {
            if record.end > split {
                break;
            }
            memory.advance(&parameters, record.end)?;
            if let Some(content) = &note.content {
                for (channel, plan) in hawkes_plan.channels.iter().enumerate() {
                    let side = if plan.aggressor_side > 0 { 0 } else { 1 };
                    if let Some(trade) = &content.trades[side] {
                        memory.excite(
                            &parameters,
                            channel,
                            &Mark {
                                quantity: trade.lots,
                                offset: 0,
                            },
                        )?;
                    }
                }
            }
            for row in &memory.h {
                memory_values.push(row[0]);
            }
        }
    }
    let mut memory_mesh = mesh(&mut memory_values, g.memory_points)?;
    memory_mesh[0] = 0.0;
    let tick = g.contract.units().tick as f64;
    let marks_ticks = (
        g.support.minimum_official_mark as f64 / tick,
        g.support.maximum_official_mark as f64 / tick,
    );
    let law = MarketLaw {
        hawkes: parameters.clone(),
        marks: marks.clone(),
        ou,
        mark_variance: mark_diffusion.variance,
        edge_mesh,
        memory_mesh,
        imbalance,
        imbalance_mesh,
        minimum_mark_ticks: marks_ticks.0,
        maximum_mark_ticks: marks_ticks.1,
    };
    // Batch labels: one aggressor side's trades by bin; side evidence
    // otherwise; the required gap and historical-trade laws.
    let mut batch_labels = BTreeMap::new();
    for signature in dataset.signatures.keys() {
        let tokens = signature.split_once('|').map_or("", |(_, t)| t);
        let kinds = mm_core::observation::kinds(signature);
        let trade: Vec<&str> = tokens
            .split(',')
            .filter(|t| t.starts_with("tb=") || t.starts_with("ts="))
            .collect();
        if kinds.split('+').any(|k| k == "trade") {
            if trade.len() != 1 {
                caveats.push(format!(
                    "unsupported batch signature (two aggressor sides): {signature}"
                ));
                continue;
            }
            let (name, rest) = trade[0].split_once('=').ok_or("bad trade token")?;
            let bin = rest.rsplit_once(":v").ok_or("bad trade bin")?.1;
            batch_labels.insert(signature.clone(), Some(format!("{name}:v{bin}")));
        } else if mm_core::contracts::conditioning_only(kinds) {
            // A conditioned update: survival and conditioning, no event.
            batch_labels.insert(signature.clone(), None);
        } else {
            // No released law (book invalid, historical trade, private,
            // cash...): left unlabelled, so online it is unknown and the
            // posterior freezes and is re-filtered.
            caveats.push(format!("no observation law (unknown online): {signature}"));
        }
    }
    let mut report = Report {
        action_evidence_sha256: None,
        action_scores: vec![],
        dataset_sha256: dataset_sha256.clone(),
        plan_sha256,
        calibration_version: String::new(),
        split_time: Some(split),
        diffusion: vec![],
        mark_diffusion: Some(mark_diffusion.clone()),
        mean_reverting: mean_reverting.clone(),
        hawkes: Some(hawkes.clone()),
        hawkes_marks: marks,
        latency: vec![],
        observed: None,
        no_data: vec![],
        caveats: caveats.clone(),
    };
    let report_sha256 = crate::hash(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
    report.calibration_version = format!(
        "builder-v1:dataset={}:plan={}:report={}",
        &dataset_sha256[..16],
        &report.plan_sha256[..16],
        &report_sha256[..16]
    );
    let built = program(g, &law, &report.calibration_version)?;
    // Error terms: re-solve variants of the declared priors.
    let base = built.program.value_only()?;
    let variant = |f: &dyn Fn(&mut Generator)| -> Result<Program> {
        let mut moved = g.clone();
        f(&mut moved);
        Ok(program(&moved, &law, &report.calibration_version)?.program)
    };
    let queue = [
        variant(&|m| m.queue_ahead_lots.iter_mut().for_each(|a| *a = 0))?,
        variant(&|m| m.queue_ahead_lots.iter_mut().for_each(|a| *a *= 2))?,
    ];
    let belief = built
        .program
        .resolve_change(&base, &queue, "belief_compression")?;
    let delays = [
        variant(&|m| {
            m.prepare_seconds *= 0.5;
            m.send_seconds *= 0.5;
            m.receipt_seconds *= 0.5;
        })?,
        variant(&|m| {
            m.prepare_seconds *= 2.0;
            m.send_seconds *= 2.0;
            m.receipt_seconds *= 2.0;
        })?,
    ];
    let structural = built.program.resolve_change(&base, &delays, "structural")?;
    let wider = [variant(&|m| {
        if !m.post_offsets.contains(&-1) {
            m.post_offsets.push(-1);
        }
    })?];
    let action = built
        .program
        .resolve_change(&base, &wider, "action_restriction")?;
    // Sensitivity scenarios (review of #132, item 8): each re-solve shows
    // how much the value moves under one chosen alternative, not an upper
    // bound on the error the term names. The terms stay Unknown, with the
    // measured change in their reasons.
    let scenario = |term: &str, change: f64, what: &str| Estimate::Unknown {
        unknown: format!(
            "no proven {term} bound; sensitivity scenario ({what}): largest value change \
             {change:e} on the released window (not a bound)"
        ),
    };
    let statistical = {
        let se = 1.0 / (hawkes.train_events.max(1) as f64).sqrt();
        format!(
            "no proven statistical bound: own fill intensity is a declared queue prior, not \
             fitted (a 1/sqrt(N) = {se:e} trade-count scale is not its standard error); \
             OU edge mean standard errors {:?}",
            mean_reverting
                .iter()
                .map(|(axis, fit)| (*axis, fit.theta_se))
                .collect::<Vec<_>>()
        )
    };
    let errors = ErrorEstimation {
        maximum_nodes: g.maximum_nodes,
        action_restriction: scenario(
            "action-scope",
            action,
            "posting one tick behind the touch added; out of the released action set: price amends, atomic replace, the authorized reduce-only IOC (its partial/rejected/better-price outcomes need executable depth the state does not carry), concurrent commands on one side (sequential policy class), sizes outside order_lots",
        ),
        belief_compression: scenario(
            "belief-compression",
            belief,
            "every rank's queue ahead at 0 and at twice the declared prior",
        ),
        statistical: Estimate::Unknown {
            unknown: statistical,
        },
        structural: scenario(
            "structural",
            structural,
            "every declared command delay halved and doubled",
        ),
        event_tail: Estimate::Computed {
            computed: mm_core::joint::compile::ComputedTerm::MultiEventStep,
        },
    };
    // Public gaps and delayed historical trades get no law (review of
    // #132, item 8): an artificial rate is not an identified missingness
    // law. Online such a batch has no label, so the session freezes the
    // posterior and re-filters (gap = unknown).
    let program = built.program;
    let catalog = g.catalog()?;
    let modes = catalog.modes(g.contract.units().lot)?;
    let flat = flat_mode(&modes)?;
    let mut coordinates = vec![0.0; g.dimension()];
    coordinates[..g.offset()].copy_from_slice(&g.prior_coordinates());
    for (si, side) in [1i8, -1].into_iter().enumerate() {
        for rank in 0..g.levels {
            coordinates[g.edge_axis(side, rank)] = law.ou[si].1;
        }
    }
    coordinates[g.imbalance_axis()] = law.imbalance.1;
    coordinates[g.loss_axis()] = g.loss_budget;
    let build = ReleaseBuild {
        program,
        initial: State {
            mode: flat,
            coordinates,
        },
        prior_evidence_hash: dataset_sha256.clone(),
        risk_resources: vec![g.loss_budget],
        support: g.support.clone(),
        batch_labels,
        initial_flow: FLOW.into(),
        maximum_market_age_ns: g.maximum_market_age_ns,
        recovery: Some(g.recovery.clone()),
        errors,
        observation_schema: g.schema.clone(),
        // The declared bound on an own fill's private notification after its
        // public trade: online joint labelling (P0-B).
        private_fill_delivery_ns: Some((g.fill_notification_seconds * 1e9) as u64),
        qualifications: vec![],
    };
    let _ = built.fill_labels;
    Ok((build, report, report_sha256))
}
