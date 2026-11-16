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
            Nonlinear, Reset,
        },
        compile::{
            AdverseSelection, AdverseSelectionReset, DeclaredBound, EdgeAccounting, EdgeFill,
            EdgePath, EdgeWealthAttachment, ErrorEstimation, Estimate, MemoryAttachment, ModeSpec,
            Perturbation, Program,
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
    observation::{Content, Schema},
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
    pub order_lots: i64,
    pub maximum_inventory_lots: i64,
    /// Price offsets (ticks from the touch, 0 joins it, negative behind)
    /// a post may use.
    pub post_offsets: Vec<i64>,
    pub edge_points: usize,
    pub memory_points: usize,
    pub maximum_nodes: usize,
    pub holdout_fraction: f64,
    /// Sampling scale (s) of the edges' mean-reverting fit.
    pub edge_sampling_seconds: f64,
    /// Declared priors, not identified by public data: queue ahead of the
    /// order of each rank (lots, nondecreasing), command delays (s) and the
    /// post-fill mark displacement (bp, positive in the order's favour).
    pub queue_ahead_lots: Vec<i64>,
    pub prepare_seconds: f64,
    pub send_seconds: f64,
    pub receipt_seconds: f64,
    pub displacement_bp: f64,
    pub exit_ticks: f64,
    pub drift_bound_ticks_per_second: f64,
    /// z of the statistical perturbation.
    pub z: f64,
    pub recovery: ModelRecovery,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    pub schema: Schema,
}
impl Generator {
    fn validate(&self) -> Result<()> {
        let positive = |x: f64| x.is_finite() && x > 0.0;
        if self.levels == 0
            || self.order_lots <= 0
            || self.maximum_inventory_lots <= 0
            || self.post_offsets.is_empty()
            || self.queue_ahead_lots.len() != self.levels
            || self.queue_ahead_lots.windows(2).any(|w| w[0] > w[1])
            || self.queue_ahead_lots.iter().any(|a| *a < 0)
            || self.edge_points < 2
            || self.memory_points < 2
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
            || !self.displacement_bp.is_finite()
            || !(self.exit_ticks.is_finite() && self.exit_ticks >= 0.0)
            || !(self.drift_bound_ticks_per_second.is_finite()
                && self.drift_bound_ticks_per_second >= 0.0)
            || !positive(self.z)
            || self.schema.trade_lots.is_empty()
            || self.expires_ns == 0
            || (self.expires_ns as f64 / 1e9) <= self.window_seconds
        {
            return Err("invalid release generator".into());
        }
        Ok(())
    }
    fn dimension(&self) -> usize {
        2 * self.levels + 2
    }
    /// Axis of the price coordinate of `side`'s order of rank `rank`.
    fn edge_axis(&self, side: i8, rank: usize) -> usize {
        if side > 0 { rank } else { self.levels + rank }
    }
    fn buy_memory(&self) -> usize {
        2 * self.levels
    }
    fn sell_memory(&self) -> usize {
        2 * self.levels + 1
    }
    /// The bound coordinates, in axis order.
    pub fn features(&self) -> Vec<Feature> {
        let mut features = Vec::new();
        for side in [1i8, -1] {
            for rank in 0..self.levels {
                features.push(Feature::QuoteEdge { side, rank });
            }
        }
        features.push(Feature::ObservedMemory {
            channel: 0,
            basis: 0,
        });
        features.push(Feature::ObservedMemory {
            channel: 1,
            basis: 0,
        });
        features
    }
    fn observation(&self) -> Vec<FeatureObservation> {
        let mut rules = vec![FeatureObservation::Conditioned; 2 * self.levels];
        rules.push(FeatureObservation::Predicted { tolerance: 0.0 });
        rules.push(FeatureObservation::Predicted { tolerance: 0.0 });
        rules
    }
    fn catalog(&self) -> Result<Catalog> {
        let mut sides = vec![1i8; self.levels];
        sides.extend(vec![-1i8; self.levels]);
        let mut catalog = Catalog {
            sides,
            order_lots: vec![self.order_lots],
            minimum_inventory_lots: -self.maximum_inventory_lots,
            maximum_inventory_lots: self.maximum_inventory_lots,
            structured_modes: vec![],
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
            .checked_pow(2 * self.levels as u32)
            .and_then(|e| e.checked_mul(self.memory_points * self.memory_points))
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
                coordinates: vec![0.0; self.dimension()],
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
        features: vec![constant(1.0, d); p.channels[0].weights.len()],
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
/// Can an order of this state be filled by a trade now. A sent place
/// (`Place(Attempted)`) may already be live at the venue before its receipt
/// arrives: when it became live is not observable from public data, so it is
/// taken as live from the send on (the upper bound of its fill probability,
/// and of the inventory it can add). A prepared place is not sent and cannot
/// fill.
fn fillable(state: &SideState) -> bool {
    matches!(
        state,
        SideState::Order {
            pending: OrderPending::Resting
                | OrderPending::Cancel(_)
                | OrderPending::Place(CommandStatus::Attempted),
            ..
        }
    )
}
/// Price-axis reset of `side` after the live orders at the listed ranks
/// leave: survivors move up, the vacated ranks take the departing first
/// rank's edge (the level just traded through; the next batch conditions
/// them on the real touch).
fn remap(g: &Generator, reset: &mut Reset, side: i8, live_count: usize, gone: &[usize]) {
    let d = g.dimension();
    if reset.couplings.is_empty() {
        reset.couplings = vec![vec![0.0; d]; d];
    }
    let survivors: Vec<usize> = (0..live_count).filter(|r| !gone.contains(r)).collect();
    for new in 0..g.levels {
        let axis = g.edge_axis(side, new);
        reset.scale[axis] = 0.0;
        let from = survivors
            .get(new)
            .map_or(g.edge_axis(side, 0), |&old| g.edge_axis(side, old));
        reset.couplings[axis] = vec![0.0; d];
        reset.couplings[axis][from] = 1.0;
    }
}

struct Built {
    program: Program,
    fill_labels: Vec<(String, usize)>,
}

/// The whole program for `g` under `law` (no gap laws; those depend on
/// the observation schema's signatures and are added by `calibrate`).
pub fn generate(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Program> {
    g.validate()?;
    Ok(program(g, law, calibration_version)?.program)
}
fn program(g: &Generator, law: &MarketLaw, calibration_version: &str) -> Result<Built> {
    let d = g.dimension();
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
    let mut fill_link: BTreeMap<(i8, usize), WealthLink> = BTreeMap::new();
    let mark_of = |label: &str, channel: usize| -> i64 {
        law.marks
            .iter()
            .find(|m| m.label == label)
            .map_or(1, |m| m.quantity.max(1))
            .max(channel.min(1) as i64)
    };
    for (mi, mode) in modes.iter().enumerate() {
        // Edge dynamics.
        let mut drift = vec![constant(0.0, d); d];
        let mut variance = vec![constant(0.0, d); d];
        let mut loadings = vec![0.0; d];
        for (si, side) in [1i8, -1].into_iter().enumerate() {
            let count = live(mode, side).len();
            for rank in 0..g.levels {
                let axis = g.edge_axis(side, rank);
                if rank < count {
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
        }
        let mut observations = Vec::new();
        let mut received = Vec::new();
        // Market trades, with the shared sweep of own orders they fill.
        for (channel, name, hit) in channels {
            let orders = live(mode, hit);
            for bin in 0..bins {
                let base = format!("{name}:v{bin}");
                let rate = bin_rate(g, &law.hawkes, channel, bin, 1.0)?;
                let quantity = mark_of(&base, channel);
                // Probability the trade passes each rank's queue threshold.
                let reach: Vec<f64> = (0..orders.len())
                    .map(|rank| {
                        passes(
                            &law.hawkes,
                            channel,
                            bin,
                            &g.schema.trade_lots,
                            g.queue_ahead_lots[rank],
                        )
                    })
                    .collect();
                // Outcome j: the first j ranks (fillable among them) fill.
                let mut outcomes: Vec<(usize, f64)> = Vec::new();
                let mut previous = 1.0;
                for j in 0..=orders.len() {
                    let next = reach.get(j).copied().unwrap_or(0.0);
                    let p = (previous - next).max(0.0);
                    outcomes.push((j, p));
                    previous = next;
                }
                for (j, p) in outcomes {
                    if p <= 0.0 {
                        continue;
                    }
                    let gone: Vec<usize> = (0..j).filter(|r| fillable(&orders[*r].1)).collect();
                    if gone.is_empty() {
                        // No own fill: the public trade alone.
                        if let Some(existing) = observations
                            .iter_mut()
                            .find(|o: &&mut MarkedObservation| o.label == base)
                        {
                            existing.kernel[0][0] = add(&existing.kernel[0][0], &scaled(&rate, p));
                        } else {
                            observations.push(MarkedObservation {
                                label: base.clone(),
                                kernel: vec![vec![scaled(&rate, p)]],
                                wealth: vec![vec![constant(0.0, d)]],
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
                    for &r in &gone {
                        let (slot, state) = orders[r];
                        // A fill before the command's receipt leaves the
                        // command unresolved: its receipt still arrives.
                        sides[slot].1 = match state {
                            SideState::Order {
                                pending: OrderPending::Cancel(status),
                                ..
                            } => SideState::Orphan(CommandKind::Cancel, status),
                            SideState::Order {
                                pending: OrderPending::Place(status),
                                ..
                            } => SideState::Orphan(CommandKind::Post, status),
                            _ => SideState::Empty,
                        };
                    }
                    let inventory =
                        mode.inventory_lots + i64::from(hit) * g.order_lots * gone.len() as i64;
                    let dest = find(inventory, &sides)?.ok_or_else(|| {
                        format!(
                            "catalog not closed: a {name} trade filling {gone:?} from mode {} leaves the catalog",
                            mode.name
                        )
                    })?;
                    let label = execution_label(&base, &modes[dest].name);
                    let mut reset = identity(dest, d);
                    remap(g, &mut reset, hit, orders.len(), &gone);
                    observations.push(MarkedObservation {
                        label: label.clone(),
                        kernel: vec![vec![constant(0.0, d)]],
                        wealth: vec![vec![constant(0.0, d)]],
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
                    edge_wealth.push(EdgeWealthAttachment {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        paths: vec![EdgePath {
                            source: 0,
                            destination: 0,
                            weight: scaled(&rate, p),
                            fills: gone
                                .iter()
                                .map(|&r| EdgeFill {
                                    liquidity: Liquidity::Maker,
                                    side: hit,
                                    lots: g.order_lots,
                                    edge_axis: g.edge_axis(hit, r),
                                })
                                .collect(),
                        }],
                    });
                    resets.push(AdverseSelectionReset {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        side: hit,
                        displacement_bp: g.displacement_bp,
                    });
                    fill_labels.push((label.clone(), mi));
                    for (k, &r) in gone.iter().enumerate() {
                        fill_link.entry((hit, r)).or_insert(WealthLink {
                            mode: mi,
                            flow: FLOW.into(),
                            label: label.clone(),
                            path: 0,
                            fill: k,
                        });
                    }
                }
            }
        }
        // Command progress (declared delay priors).
        for (slot, (side, state)) in mode.sides.iter().enumerate() {
            let tag = format!("{}{}", side_tag(*side), slot);
            let order = |pending, total_lots, filled_lots| SideState::Order {
                total_lots,
                filled_lots,
                pending,
                reduce_only: false,
            };
            let mut moves: Vec<(String, SideState, f64, bool)> = Vec::new();
            match *state {
                SideState::Orphan(CommandKind::Post, CommandStatus::Waiting) => moves.push((
                    format!("prepare-{tag}"),
                    order(
                        OrderPending::Place(CommandStatus::Prepared),
                        g.order_lots,
                        0,
                    ),
                    1.0 / g.prepare_seconds,
                    false,
                )),
                SideState::Orphan(CommandKind::Cancel, CommandStatus::Waiting) => moves.push((
                    format!("prepare-{tag}"),
                    SideState::Orphan(CommandKind::Cancel, CommandStatus::Prepared),
                    1.0 / g.prepare_seconds,
                    false,
                )),
                SideState::Orphan(CommandKind::Cancel, CommandStatus::Prepared) => moves.push((
                    format!("send-{tag}"),
                    SideState::Orphan(CommandKind::Cancel, CommandStatus::Attempted),
                    1.0 / g.send_seconds,
                    false,
                )),
                SideState::Orphan(_, CommandStatus::Attempted) => moves.push((
                    format!("receipt-{tag}"),
                    SideState::Empty,
                    1.0 / g.receipt_seconds,
                    false,
                )),
                SideState::Order {
                    total_lots,
                    filled_lots,
                    pending,
                    ..
                } => match pending {
                    OrderPending::Place(CommandStatus::Prepared) => moves.push((
                        format!("send-{tag}"),
                        order(
                            OrderPending::Place(CommandStatus::Attempted),
                            total_lots,
                            filled_lots,
                        ),
                        1.0 / g.send_seconds,
                        false,
                    )),
                    OrderPending::Place(CommandStatus::Attempted) => moves.push((
                        format!("receipt-{tag}"),
                        order(OrderPending::Resting, total_lots, filled_lots),
                        1.0 / g.receipt_seconds,
                        false,
                    )),
                    OrderPending::Cancel(CommandStatus::Waiting) => moves.push((
                        format!("prepare-{tag}"),
                        order(
                            OrderPending::Cancel(CommandStatus::Prepared),
                            total_lots,
                            filled_lots,
                        ),
                        1.0 / g.prepare_seconds,
                        false,
                    )),
                    OrderPending::Cancel(CommandStatus::Prepared) => moves.push((
                        format!("send-{tag}"),
                        order(
                            OrderPending::Cancel(CommandStatus::Attempted),
                            total_lots,
                            filled_lots,
                        ),
                        1.0 / g.send_seconds,
                        false,
                    )),
                    OrderPending::Cancel(CommandStatus::Attempted) => moves.push((
                        format!("receipt-{tag}"),
                        SideState::Empty,
                        1.0 / g.receipt_seconds,
                        true,
                    )),
                    _ => {}
                },
                _ => {}
            }
            for (base, next, rate, removes) in moves {
                let mut sides = mode.sides.clone();
                sides[slot].1 = next;
                let dest = find(mode.inventory_lots, &sides)?.ok_or_else(|| {
                    format!(
                        "catalog not closed: {base} from mode {} leaves the catalog",
                        mode.name
                    )
                })?;
                let mut reset = identity(dest, d);
                if removes {
                    let orders = live(mode, *side);
                    let rank = orders
                        .iter()
                        .position(|(s, _)| *s == slot)
                        .ok_or("cancelled order has no rank")?;
                    remap(g, &mut reset, *side, orders.len(), &[rank]);
                }
                observations.push(MarkedObservation {
                    label: execution_label(&base, &modes[dest].name),
                    kernel: vec![vec![constant(rate, d)]],
                    wealth: vec![vec![constant(0.0, d)]],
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
                hidden_rates: vec![vec![constant(0.0, d)]],
                hidden_wealth: vec![vec![constant(0.0, d)]],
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
                wealth_rate: vec![constant(0.0, d)],
                observations,
            }],
            interventions: vec![],
            terminal: vec![constant(0.0, d)],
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
                Option<(usize, f64)>,
            )> = Vec::new();
            if orders.len() < g.levels
                && let Some(link) = fill_link.get(&(side, orders.len()))
                && let Some(slot) = mode
                    .sides
                    .iter()
                    .position(|(s, state)| *s == side && *state == SideState::Empty)
            {
                for &offset in &g.post_offsets {
                    let mut sides = mode.sides.clone();
                    sides[slot].1 = SideState::Order {
                        total_lots: g.order_lots,
                        filled_lots: 0,
                        pending: OrderPending::Place(CommandStatus::Prepared),
                        reduce_only: false,
                    };
                    let axis = g.edge_axis(side, orders.len());
                    actions.push((
                        format!(
                            "post-{}{}{}",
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
                                    offset_ticks: offset,
                                },
                                lots: g.order_lots,
                            },
                            wealth_links: vec![link.clone()],
                        },
                        sides,
                        Some((axis, -(f64::from(side) * offset as f64))),
                    ));
                }
            }
            for (rank, (slot, state)) in orders.iter().enumerate() {
                if let SideState::Order {
                    total_lots,
                    filled_lots,
                    pending: OrderPending::Resting,
                    ..
                } = *state
                {
                    let mut sides = mode.sides.clone();
                    sides[*slot].1 = SideState::Order {
                        total_lots,
                        filled_lots,
                        pending: OrderPending::Cancel(CommandStatus::Prepared),
                        reduce_only: false,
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
                if let Some((axis, by)) = shift {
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
        axes: (0..2 * g.levels)
            .map(|axis| law.edge_mesh[if axis < g.levels { 0 } else { 1 }].clone())
            .chain([law.memory_mesh.clone(), law.memory_mesh.clone()])
            .collect(),
        modes: modes.len(),
        simplex_prefix: 0,
        maximum_nodes: g.maximum_nodes,
    };
    let support_sha256 = fingerprint(&domain.axes)?;
    let end = g.expires_ns as f64 / 1e9;
    let program = Program {
        execution: Some(Execution {
            maximum_slots: 2 * g.levels,
            templates,
            catalog: Some(catalog.clone()),
        }),
        identity: g.contract.identity.clone(),
        contract: Some(g.contract.clone()),
        feature_version: format!("builder-v1:quote-edge-ranks{}+hawkes-memory", g.levels),
        observation_version: "builder-v1:trade-bins".into(),
        calibration_version: calibration_version.into(),
        dimension: d,
        hidden_states: 1,
        hypotheses: vec![HiddenHypothesis {
            id: "fitted".into(),
            parameter_sha256,
            memory_basis_sha256,
            memory_axes: vec![g.buy_memory(), g.sell_memory()],
            support_sha256,
        }],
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
            maximum_actions: 4 * g.levels + 4,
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
        }),
        edge_taper: (0..2 * g.levels).collect(),
        clock: None,
    };
    Ok(Built {
        program,
        fill_labels,
    })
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
        "own-order queue position, command delays and post-fill displacement are declared priors, not identified by public data: the release is diagnostic and admits no new risk".to_string(),
        "between receipts, empty-rank and live-order edges of a side diffuse independently".to_string(),
        "public gap and delayed historical-trade batches carry an uninformative law: they neither move the belief nor the memory".to_string(),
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
    let hawkes = fitting::fit_hawkes(&request)?;
    let parameters = hawkes
        .parameters
        .clone()
        .ok_or_else(|| format!("Hawkes fit: {}", hawkes.status))?;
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
        let axis = g.edge_axis(side, 0);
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
        } else {
            batch_labels.insert(signature.clone(), None);
        }
    }
    let mut report = Report {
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
    let evidence = sha256(
        serde_json::to_string(&(
            &dataset_sha256,
            &g.queue_ahead_lots,
            belief,
            structural,
            action,
        ))
        .map_err(|e| e.to_string())?
        .as_bytes(),
    );
    let declared = |money: f64, description: &str| {
        Estimate::Declared(DeclaredBound {
            money,
            evidence_sha256: evidence.clone(),
            description: description.into(),
        })
    };
    let errors = ErrorEstimation {
        maximum_nodes: g.maximum_nodes,
        action_restriction: declared(action, "re-solve with posting one tick behind the touch added"),
        belief_compression: declared(
            belief,
            "re-solve with every rank's queue ahead at 0 and at twice the declared prior",
        ),
        statistical: Estimate::Perturbation {
            perturbation: Perturbation {
                z: g.z,
                fill_rate_relative_se: 1.0 / (hawkes.train_events.max(1) as f64).sqrt(),
                drift_mean_se_ticks: (0..2 * g.levels)
                    .map(|axis| (axis, mean_reverting[if axis < g.levels { 0 } else { 1 }].1.theta_se))
                    .collect(),
                evidence_sha256: evidence.clone(),
                description: "fill intensity relative standard error 1/sqrt(training trades); OU edge mean standard errors".into(),
            },
        },
        structural: declared(structural, "re-solve with every declared command delay halved and doubled"),
        event_tail: Estimate::Computed {
            computed: mm_core::joint::compile::ComputedTerm::HorizonDoubling,
        },
    };
    let mut program = built.program;
    let uninformative = |label: &str| MarkedObservation {
        label: label.into(),
        kernel: vec![vec![constant(1e-9, g.dimension())]],
        wealth: vec![vec![constant(0.0, g.dimension())]],
        reset: identity(0, g.dimension()),
    };
    let blank = |kinds: String| Content {
        kinds,
        trades: [None, None],
        fills: [None, None],
        imbalance: None,
        queue: [None, None],
        queue_unknown: [false, false],
        external_deviation_ticks: None,
    };
    let mut side_laws = Vec::new();
    for source in [
        "public/depth",
        "public/aggTrade",
        "public/bookTicker",
        "public/markPrice",
    ] {
        side_laws.push((
            g.schema.signature(&blank(format!("public_gap:{source}"))),
            format!("gap:{source}"),
        ));
    }
    side_laws.push((
        g.schema.signature(&blank("historical_trade".into())),
        "historical-trade".into(),
    ));
    for (signature, label) in side_laws {
        batch_labels.insert(signature, Some(label.clone()));
        for (mi, mode) in program.modes.iter_mut().enumerate() {
            let mut observation = uninformative(&label);
            observation.reset.mode = mi;
            mode.flows[0].observations.push(observation);
        }
    }
    let catalog = g.catalog()?;
    let modes = catalog.modes(g.contract.units().lot)?;
    let flat = flat_mode(&modes)?;
    let mut coordinates = vec![0.0; g.dimension()];
    for (si, side) in [1i8, -1].into_iter().enumerate() {
        for rank in 0..g.levels {
            coordinates[g.edge_axis(side, rank)] = law.ou[si].1;
        }
    }
    let build = ReleaseBuild {
        program,
        initial: State {
            mode: flat,
            coordinates,
        },
        prior_evidence_hash: dataset_sha256.clone(),
        risk_resources: vec![],
        support: g.support.clone(),
        batch_labels,
        initial_flow: FLOW.into(),
        maximum_market_age_ns: g.maximum_market_age_ns,
        recovery: Some(g.recovery.clone()),
        errors,
        observation_schema: g.schema.clone(),
        qualifications: vec![],
    };
    let _ = built.fill_labels;
    Ok((build, report, report_sha256))
}
