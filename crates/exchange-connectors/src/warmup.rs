//! Shadow warm-up release build (final design §5–§7, §9.2–§9.4): one
//! complete joint model of one Binance USDⓈ-M USDC perpetual, built from
//! the Shadow service's own real evidence (an `export-training` dataset of
//! its evidence WAL), with every number either fitted on that data, taken
//! from the venue rules in the contract, or declared by the mandate with
//! its evidence. Offline and non-hot-path: it never runs inside the event
//! loop and never sends anything.
//!
//! # The model (first stage; final design §7.1 asks for more)
//!
//! - Execution: the parametric catalog with one order slot per side, one
//!   order size of `order_lots` (the venue's minimum notional must be met
//!   by one lot of the contract), inventory within ±`maximum_inventory_lots`.
//!   Actions: join the best bid / best ask (no improvement of the touch:
//!   the small-participant support domain of §5.3), cancel, wait.
//! - Coordinates: the mark-relative quote edge of each side
//!   (`Feature::QuoteEdge`, conditioned on every batch) and the Hawkes
//!   memory of buy and sell aggressor trades (`Feature::ObservedMemory`,
//!   propagated by the model). One hidden state: the design no longer
//!   requires a hidden queue filter (§6.2); the queue position the filter
//!   would track enters as a declared error term (below).
//! - Market events: public trades of each aggressor side, binned by the
//!   observation schema's `trade_lots`, are a marked Hawkes process
//!   (`fitting::fit_hawkes`, held-out against Poisson). Label `tb:vB` /
//!   `ts:vB` has intensity λ_side(x)·P(bin B) and excites the memory by the
//!   bin's mean training-part quantity. Ticker, book and mark batches are
//!   conditioned side evidence (`batch_labels` value None): they move the
//!   conditioned quote edges, which the model propagates between batches
//!   with the edge's fitted Ornstein–Uhlenbeck law (no own order on that
//!   side) or the official mark's fitted diffusion (own order resting).
//! - Own execution (not identified by public data, final design §6.3):
//!   - command transitions (prepare, send, receipt) have exponential
//!     delays whose rates come from the declared, measured latency
//!     evidence (`Latency`), labelled as such;
//!   - a resting order at the best quote is filled by an opposite
//!     aggressor trade whose quantity exceeds the queue ahead of it, under
//!     price-time priority; the queue ahead is the real median visible depth
//!     at that best price (training part), cancellations ahead ignored (the
//!     conservative side: fills are not overstated);
//!   - the own fill is valued against the mark at its own edge
//!     (`compile::EdgeWealthAttachment`), fees from the contract's fee
//!     schedule, with the post-fill mark displacement measured after real
//!     trades that would have filled such an order (block standard error,
//!     its conservative bound), never an own-fill markout.
//! - Errors: `statistical` re-solved at the fitted fill intensity and edge
//!   means moved by z standard errors; `event_tail` by horizon doubling;
//!   `belief_compression` re-solved with the queue ahead at its extremes
//!   (front of queue, high quantile of the real depth); `structural`
//!   re-solved with the latency rates halved and doubled;
//!   `action_restriction` re-solved with posting one tick behind the touch
//!   added. Every term is computed; none is typed in.
//!
//! Real Run stays disabled by this release: own latency and own-fill
//! toxicity are not identified from public data (final design §6.3, §9.2).
use crate::{
    Result,
    release_calibration::{HawkesChannelPlan, HawkesPlan, hawkes_request, split_time},
    training_export::Dataset,
};
use mm_core::{
    contracts::{Contract, Evaluation, ModelRecovery, Qualification, ReleaseBuild, SupportDomain},
    engine::CommandStatus,
    joint::{
        belief_qvi::{Affine, FlowSpec, InterventionSpec, MarkedObservation, Nonlinear, Reset},
        compile::{
            AdverseSelection, AdverseSelectionReset, DeclaredBound, EdgeAccounting, EdgeFill,
            EdgePath, EdgeWealthAttachment, ErrorEstimation, Estimate, MemoryAttachment, ModeSpec,
            Perturbation, Program,
        },
        control::Plan,
        fitting::{self, DiffusionRequest},
        hawkes::{EventKind, Mark, MarkContext, Parameters},
        numeric::FitOptions,
        parametric::{
            Catalog, CatalogMode, CommandKind, Execution, OrderPending, Price, SideState, Slot,
            Template, TemplateAction, TemplateCommand, WealthLink, execution_label,
        },
        qvi::{Domain, Options, State},
        qvi_runtime::{Binding, Clock, Feature, FeatureObservation},
        wealth::Liquidity,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The one flow of every mode: the market runs while the model waits.
pub const FLOW: &str = "market";
/// Coordinates of the information state (one hidden state: no posterior
/// prefix).
const BID_EDGE: usize = 0;
const ASK_EDGE: usize = 1;
const BUY_MEMORY: usize = 2;
const SELL_MEMORY: usize = 3;
const DIMENSION: usize = 4;
/// Dataset features the warm-up export must carry, in this order.
pub fn export_features() -> Vec<Feature> {
    vec![
        Feature::QuoteEdge { side: 1 },
        Feature::QuoteEdge { side: -1 },
        Feature::MarkPrice,
    ]
}

/// Measured own-path latency evidence (seconds) and its source. Public data
/// cannot identify the venue's acceptance or cancel delay of our own
/// orders; these are the measured network round trip to the venue and the
/// measured local processing time, declared as the prior of the command
/// transitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Latency {
    /// Local prepare (kernel admission) time, e.g. the runlog's
    /// `latency_session_apply` median.
    pub local_seconds: f64,
    /// Request send to venue acceptance: half the measured round trip.
    pub send_seconds: f64,
    /// Venue acknowledgement back to the kernel: the measured round trip.
    pub receipt_seconds: f64,
    /// Smallest delay the model uses for any command transition: the venue's
    /// own acceptance/matching delay is not identified by public data and is
    /// above the network round trip, and delays far below the market's event
    /// times make the explicit solve stiff. Its effect is the `structural`
    /// error term (rates halved and doubled).
    pub floor_seconds: f64,
    pub evidence_sha256: String,
    pub description: String,
}
/// Operator mandate: resources and horizons, not model estimates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mandate {
    pub order_lots: i64,
    pub maximum_inventory_lots: i64,
    /// Receding-horizon solve length (s).
    pub horizon_seconds: f64,
    pub time_step_seconds: f64,
    pub maximum_steps: usize,
    pub maximum_review_seconds: f64,
    /// Kernel-clock instant (ns) after which the release refuses to decide.
    pub expires_ns: u64,
    /// Train / held-out split of the dataset by time.
    pub holdout_fraction: f64,
    /// Mesh points of each quote-edge and each memory axis.
    pub edge_points: usize,
    pub memory_points: usize,
    pub maximum_nodes: usize,
    /// Horizon (s) of the post-fill mark displacement.
    pub displacement_seconds: f64,
    pub latency: Latency,
    /// Rewarm contract: an unknown batch makes the model unavailable for
    /// `warmup_ns`, at most `maximum_rewarms` times per WAL.
    pub recovery: ModelRecovery,
}
/// What the build measured and fitted (written beside the release).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub dataset_sha256: String,
    pub symbol: String,
    pub split_time: f64,
    pub records: usize,
    pub hawkes: fitting::HawkesFit,
    pub bin_quantities: Vec<[f64; 2]>,
    pub edge_ou: Vec<fitting::MeanRevertingFit>,
    pub mark: fitting::DiffusionFit,
    pub queue_ahead_lots: [Vec<i64>; 2],
    pub displacement_bp: [Option<(f64, f64, usize)>; 2],
    pub edge_mesh: Vec<Vec<f64>>,
    pub memory_mesh: Vec<f64>,
    pub modes: usize,
    pub labels: BTreeMap<String, Option<String>>,
    pub errors: BTreeMap<String, f64>,
    pub caveats: Vec<String>,
}

fn constant(v: f64) -> Affine {
    Affine {
        intercept: v,
        coefficients: vec![0.0; DIMENSION],
        nonlinear: vec![],
    }
}
fn identity(mode: usize) -> Reset {
    Reset {
        couplings: vec![],
        mode,
        scale: vec![1.0; DIMENSION],
        shift: vec![0.0; DIMENSION],
    }
}
fn quantile(values: &mut [f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let i = ((values.len() - 1) as f64 * q).round() as usize;
    Some(values[i])
}
fn sha256(bytes: &[u8]) -> String {
    crate::hash(bytes)
}

/// Training-part observations the model needs from the dataset.
struct Observed {
    /// Per side (0 bid, 1 ask): visible best depth in lots before each batch.
    depth: [Vec<f64>; 2],
    /// Per bin, per aggressor side (0 buy, 1 sell): traded lots.
    bin_lots: Vec<[Vec<f64>; 2]>,
    /// (time, aggressor index, lots) of every trade, and the mark path.
    trades: Vec<(f64, usize, i64)>,
    marks: Vec<(f64, f64)>,
    /// Quote edges seen (both sides pooled) and mark range (ticks).
    edges: [Vec<f64>; 2],
    mark_range: (f64, f64),
    spread_ticks: (i64, i64),
}
fn observe(dataset: &Dataset, split: f64, edges: &[i64]) -> Result<Observed> {
    let bins = edges.len() + 1;
    let mut o = Observed {
        depth: [vec![], vec![]],
        bin_lots: vec![[vec![], vec![]]; bins],
        trades: vec![],
        marks: vec![],
        edges: [vec![], vec![]],
        mark_range: (f64::INFINITY, f64::NEG_INFINITY),
        spread_ticks: (i64::MAX, 0),
    };
    for (s, notes) in dataset.sequences.iter().zip(&dataset.annotations) {
        for (r, n) in s.received.iter().zip(notes) {
            let features = &r.features;
            if let Some(Some(m)) = features.get(2) {
                o.marks.push((r.end, *m));
                o.mark_range = (o.mark_range.0.min(*m), o.mark_range.1.max(*m));
            }
            if let (Some(Some(b)), Some(Some(a))) = (features.first(), features.get(1)) {
                if r.end <= split {
                    o.edges[0].push(*b);
                    o.edges[1].push(*a);
                }
                // spread = edge_bid + edge_ask (mark - bid + ask - mark).
                let spread = (b + a).round() as i64;
                o.spread_ticks = (o.spread_ticks.0.min(spread), o.spread_ticks.1.max(spread));
            }
            let Some(content) = &n.content else { continue };
            if r.end <= split {
                for side in 0..2 {
                    if let Some(d) = content.best_depth_lots[side] {
                        o.depth[side].push(d as f64);
                    }
                }
            }
            for (i, t) in content.trades.iter().enumerate() {
                if let Some(t) = t {
                    o.trades.push((r.end, i, t.lots));
                    if r.end <= split {
                        let bin = edges.iter().take_while(|e| **e <= t.lots).count();
                        o.bin_lots[bin][i].push(t.lots as f64);
                    }
                }
            }
        }
    }
    if o.depth.iter().any(|d| d.is_empty()) || o.marks.len() < 2 || o.edges[0].is_empty() {
        return Err("warm-up dataset lacks book depth, marks or quote edges".into());
    }
    Ok(o)
}

/// Post-fill mark displacement (bp, positive favourable to the filled
/// order) after real aggressor trades whose quantity exceeds the median
/// queue ahead on the side they hit: mean, standard error over 300 s blocks,
/// count. `aggressor` 1 (sell) fills our bid (side +1), 0 (buy) our ask.
fn displacement(o: &Observed, aggressor: usize, ahead: f64, h: f64) -> Option<(f64, f64, usize)> {
    let side = if aggressor == 1 { 1.0 } else { -1.0 };
    let mark_at = |t: f64| -> Option<f64> {
        let i = o.marks.partition_point(|(x, _)| *x <= t);
        (i > 0).then(|| o.marks[i - 1].1)
    };
    let mut blocks: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for &(t, i, lots) in &o.trades {
        if i != aggressor || (lots as f64) <= ahead {
            continue;
        }
        let (Some(m0), Some(m1)) = (mark_at(t), mark_at(t + h)) else {
            continue;
        };
        if m0 <= 0.0 || o.marks.last().is_none_or(|(x, _)| *x < t + h) {
            continue;
        }
        blocks
            .entry((t / 300.0).floor() as i64)
            .or_default()
            .push(side * (m1 - m0) / m0 * 1e4);
    }
    let all: Vec<f64> = blocks.values().flatten().copied().collect();
    if blocks.len() < 2 {
        return None;
    }
    let mean = all.iter().sum::<f64>() / all.len() as f64;
    let means: Vec<f64> = blocks
        .values()
        .map(|v| v.iter().sum::<f64>() / v.len() as f64)
        .collect();
    let k = means.len() as f64;
    let m = means.iter().sum::<f64>() / k;
    let var = means.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (k - 1.0);
    Some((mean, (var / k).sqrt(), all.len()))
}

/// One Hawkes mark term: intensity of aggressor `channel` trading a quantity
/// in bin `bin`, times `factor`.
#[allow(clippy::too_many_arguments)]
fn bin_rate(
    p: &Parameters,
    channel: usize,
    bin: usize,
    edges: &[i64],
    factor: f64,
) -> Result<Nonlinear> {
    let law = &p.channels[channel].marks;
    // The law's density of one quantity is P(bin) / width (finite bins) or
    // the geometric tail's first term: weight it back to P(bin).
    let (quantity, weight) = if bin < edges.len() {
        let lower = if bin == 0 { 1 } else { edges[bin - 1] };
        let upper = edges[bin] - 1;
        (lower, (upper - lower + 1) as f64)
    } else {
        (law.tail_start, 1.0 / law.tail_success)
    };
    Ok(Nonlinear::HawkesMark {
        weight: weight * factor,
        parameters: Box::new(p.clone()),
        features: vec![constant(1.0); p.channels[0].weights.len()],
        memory_axes: vec![vec![BUY_MEMORY], vec![SELL_MEMORY]],
        channel,
        mark: Some(Mark {
            quantity,
            offset: 0,
        }),
        context: MarkContext {
            bounds: vec![None; p.channels.len()],
        },
    })
}
/// P(quantity > ahead | bin) for quantities uniform within a finite bin; the
/// geometric tail beyond its start.
fn through(p: &Parameters, channel: usize, bin: usize, edges: &[i64], ahead: i64) -> f64 {
    if bin < edges.len() {
        let lower = if bin == 0 { 1 } else { edges[bin - 1] };
        let upper = edges[bin] - 1;
        let above = (upper - ahead.max(lower - 1)).max(0) as f64;
        above / (upper - lower + 1) as f64
    } else {
        let law = &p.channels[channel].marks;
        let start = law.tail_start;
        if ahead < start {
            1.0
        } else {
            (1.0 - law.tail_success).powi((ahead - start + 1) as i32)
        }
    }
}
/// Fill intensity of our resting order on `side` (+1 bid, -1 ask) with
/// `ahead` lots ahead: opposite aggressor trades whose quantity exceeds it.
fn fill_rate(p: &Parameters, side: i8, edges: &[i64], ahead: i64, scale: f64) -> Result<Affine> {
    let channel = if side > 0 { 1 } else { 0 };
    let mut rate = constant(0.0);
    for bin in 0..=edges.len() {
        let f = through(p, channel, bin, edges, ahead) * scale;
        if f > 0.0 {
            rate.nonlinear.push(bin_rate(p, channel, bin, edges, f)?);
        }
    }
    Ok(rate)
}

/// The inputs a program is built from, so the error re-solves can move one
/// of them.
#[derive(Clone)]
struct Inputs {
    contract: Contract,
    hawkes: Parameters,
    edges: Vec<i64>,
    bin_quantities: Vec<[i64; 2]>,
    /// OU (kappa, theta, variance) of each side's edge without an own order.
    ou: [(f64, f64, f64); 2],
    mark_variance: f64,
    ahead: [i64; 2],
    displacement_bp: [f64; 2],
    accounting: EdgeAccounting,
    latency: (f64, f64, f64),
    offsets: Vec<i64>,
    edge_mesh: [Vec<f64>; 2],
    memory_mesh: Vec<f64>,
    mandate: Mandate,
    calibration_version: String,
}

fn side_index(side: i8) -> usize {
    if side > 0 { 0 } else { 1 }
}
fn edge_axis(side: i8) -> usize {
    if side > 0 { BID_EDGE } else { ASK_EDGE }
}
fn tag(side: i8) -> &'static str {
    if side > 0 { "bid" } else { "ask" }
}

/// Command and fill transitions of one side of `mode`: (base label,
/// destination side state, inventory change, rate, is a fill).
fn side_transitions(
    state: SideState,
    side: i8,
    i: &Inputs,
) -> Result<Vec<(String, SideState, i64, Affine, bool)>> {
    use CommandStatus::{Attempted, Prepared, Waiting};
    let (local, send, receipt) = i.latency;
    let t = tag(side);
    let lots = i.mandate.order_lots;
    let fill = || fill_rate(&i.hawkes, side, &i.edges, i.ahead[side_index(side)], 1.0);
    Ok(match state {
        SideState::Empty => vec![],
        SideState::Orphan(CommandKind::Post, Waiting) => vec![(
            format!("prepare-{t}"),
            SideState::Order {
                total_lots: lots,
                filled_lots: 0,
                pending: OrderPending::Place(Prepared),
            },
            0,
            constant(1.0 / local),
            false,
        )],
        SideState::Orphan(CommandKind::Cancel, Waiting) => vec![(
            format!("prepare-{t}"),
            SideState::Orphan(CommandKind::Cancel, Prepared),
            0,
            constant(1.0 / local),
            false,
        )],
        SideState::Orphan(CommandKind::Cancel, Prepared) => vec![(
            format!("send-{t}"),
            SideState::Orphan(CommandKind::Cancel, Attempted),
            0,
            constant(1.0 / send),
            false,
        )],
        SideState::Orphan(_, Attempted) => vec![(
            format!("receipt-{t}"),
            SideState::Empty,
            0,
            constant(1.0 / receipt),
            false,
        )],
        SideState::Orphan(..) => vec![],
        SideState::Order {
            total_lots,
            filled_lots,
            pending,
        } => {
            if filled_lots != 0 || total_lots != lots {
                return Ok(vec![]);
            }
            let filled = i64::from(side) * total_lots;
            let order = |pending| SideState::Order {
                total_lots,
                filled_lots,
                pending,
            };
            match pending {
                OrderPending::Place(Prepared) => vec![(
                    format!("send-{t}"),
                    order(OrderPending::Place(Attempted)),
                    0,
                    constant(1.0 / send),
                    false,
                )],
                // Live at the venue before the acknowledgement, possibly:
                // no fill is modelled before the receipt (conservative).
                OrderPending::Place(Attempted) => vec![(
                    format!("receipt-{t}"),
                    order(OrderPending::Resting),
                    0,
                    constant(1.0 / receipt),
                    false,
                )],
                OrderPending::Resting => {
                    vec![(format!("fill-{t}"), SideState::Empty, filled, fill()?, true)]
                }
                OrderPending::Cancel(Waiting) => vec![
                    (
                        format!("prepare-{t}"),
                        order(OrderPending::Cancel(Prepared)),
                        0,
                        constant(1.0 / local),
                        false,
                    ),
                    (
                        format!("fill-{t}"),
                        SideState::Orphan(CommandKind::Cancel, Waiting),
                        filled,
                        fill()?,
                        true,
                    ),
                ],
                OrderPending::Cancel(Prepared) => vec![
                    (
                        format!("send-{t}"),
                        order(OrderPending::Cancel(Attempted)),
                        0,
                        constant(1.0 / send),
                        false,
                    ),
                    (
                        format!("fill-{t}"),
                        SideState::Orphan(CommandKind::Cancel, Prepared),
                        filled,
                        fill()?,
                        true,
                    ),
                ],
                OrderPending::Cancel(Attempted) => vec![
                    (
                        format!("receipt-{t}"),
                        SideState::Empty,
                        0,
                        constant(1.0 / receipt),
                        false,
                    ),
                    (
                        format!("fill-{t}"),
                        SideState::Orphan(CommandKind::Cancel, Attempted),
                        filled,
                        fill()?,
                        true,
                    ),
                ],
                _ => vec![],
            }
        }
    })
}

/// The complete program for `i`.
fn program(i: &Inputs) -> Result<Program> {
    let m = &i.mandate;
    let lot = i.contract.units().lot;
    let catalog = Catalog {
        sides: vec![1, -1],
        order_lots: vec![m.order_lots],
        minimum_inventory_lots: -m.maximum_inventory_lots,
        maximum_inventory_lots: m.maximum_inventory_lots,
    };
    let modes: Vec<CatalogMode> = catalog.modes(lot)?;
    let index = |inventory: i64, sides: &[(i8, SideState)]| {
        catalog.mode_index(lot, &modes, inventory, sides)
    };
    let mut specs = Vec::with_capacity(modes.len());
    let mut memory = Vec::with_capacity(modes.len());
    let mut edge_wealth = Vec::new();
    let mut resets = Vec::new();
    let mut templates = Vec::new();
    // First fill attachment of each side, for the post templates' wealth links.
    let mut fill_link: [Option<WealthLink>; 2] = [None, None];
    let hawkes = &i.hawkes;
    for (mi, mode) in modes.iter().enumerate() {
        let side_state = |side: i8| {
            mode.sides
                .iter()
                .find(|(s, _)| *s == side)
                .map(|(_, st)| *st)
                .unwrap_or(SideState::Empty)
        };
        let live = |side: i8| matches!(side_state(side), SideState::Order { .. });
        // Edge dynamics: OU without an own order, the mark's diffusion with one.
        let mut drift = vec![constant(0.0); DIMENSION];
        let mut variance = vec![constant(0.0); DIMENSION];
        for side in [1i8, -1] {
            let axis = edge_axis(side);
            if live(side) {
                variance[axis] = constant(i.mark_variance);
            } else {
                let (kappa, theta, var) = i.ou[side_index(side)];
                let mut d = constant(kappa * theta);
                d.coefficients[axis] = -kappa;
                drift[axis] = d;
                variance[axis] = constant(var);
            }
        }
        // Market labels: one per aggressor side and trade-size bin.
        let mut observations = Vec::new();
        let mut received = Vec::new();
        for (channel, name) in [(0usize, "tb"), (1usize, "ts")] {
            for bin in 0..=i.edges.len() {
                let label = format!("{name}:v{bin}");
                let mut k = constant(0.0);
                k.nonlinear
                    .push(bin_rate(hawkes, channel, bin, &i.edges, 1.0)?);
                observations.push(MarkedObservation {
                    label: label.clone(),
                    kernel: vec![vec![k]],
                    wealth: vec![vec![constant(0.0)]],
                    reset: identity(mi),
                });
                received.push((
                    label,
                    channel,
                    Mark {
                        quantity: i.bin_quantities[bin][channel].max(1),
                        offset: 0,
                    },
                ));
            }
        }
        // Own command and fill transitions.
        for side in [1i8, -1] {
            for (base, next, moved, rate, is_fill) in side_transitions(side_state(side), side, i)? {
                let sides: Vec<(i8, SideState)> = mode
                    .sides
                    .iter()
                    .map(|(s, st)| (*s, if *s == side { next } else { *st }))
                    .collect();
                let inventory = mode.inventory_lots + moved;
                let Some(dest) = index(inventory, &sides) else {
                    // Outside the catalog (inventory bound): not reachable by
                    // the released actions, no transition.
                    continue;
                };
                let label = execution_label(&base, &modes[dest].name);
                if is_fill {
                    observations.push(MarkedObservation {
                        label: label.clone(),
                        kernel: vec![vec![constant(0.0)]],
                        wealth: vec![vec![constant(0.0)]],
                        reset: identity(dest),
                    });
                    edge_wealth.push(EdgeWealthAttachment {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        paths: vec![EdgePath {
                            source: 0,
                            destination: 0,
                            weight: rate,
                            fills: vec![EdgeFill {
                                liquidity: Liquidity::Maker,
                                side,
                                lots: m.order_lots,
                                edge_axis: edge_axis(side),
                            }],
                        }],
                    });
                    resets.push(AdverseSelectionReset {
                        mode: mi,
                        flow: FLOW.into(),
                        label: label.clone(),
                        side,
                        displacement_bp: i.displacement_bp[side_index(side)],
                    });
                    let slot = &mut fill_link[side_index(side)];
                    if slot.is_none() {
                        *slot = Some(WealthLink {
                            mode: mi,
                            flow: FLOW.into(),
                            label,
                            path: 0,
                            fill: 0,
                        });
                    }
                } else {
                    observations.push(MarkedObservation {
                        label,
                        kernel: vec![vec![rate]],
                        wealth: vec![vec![constant(0.0)]],
                        reset: identity(dest),
                    });
                }
            }
        }
        memory.push(MemoryAttachment {
            mode: mi,
            flow: FLOW.into(),
            parameters: hawkes.clone(),
            axes: vec![vec![BUY_MEMORY], vec![SELL_MEMORY]],
            received_marks: received,
        });
        specs.push(ModeSpec {
            resource_rank: 16 - mode.commands() as u64,
            flows: vec![FlowSpec {
                scheduled: None,
                id: FLOW.into(),
                plan: Plan { commands: vec![] },
                hidden_rates: vec![vec![constant(0.0)]],
                hidden_wealth: vec![vec![constant(0.0)]],
                drift,
                variance,
                wealth_rate: vec![constant(0.0)],
                observations,
            }],
            interventions: vec![],
            terminal: vec![constant(0.0)],
            resolved_boundary: None,
        });
    }
    // Interventions: join the touch (or `offsets` behind it) on an empty
    // side within the inventory bound; cancel a resting order.
    for (mi, mode) in modes.iter().enumerate() {
        for &(side, state) in &mode.sides {
            let mut actions: Vec<(String, TemplateCommand, f64)> = Vec::new();
            match state {
                SideState::Empty => {
                    let Some(link) = fill_link[side_index(side)].clone() else {
                        continue;
                    };
                    for &offset in &i.offsets {
                        actions.push((
                            format!(
                                "post-{}{}",
                                tag(side),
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
                                        axis: edge_axis(side),
                                        offset_ticks: offset,
                                    },
                                    lots: m.order_lots,
                                },
                                wealth_links: vec![link.clone()],
                            },
                            -(f64::from(side) * offset as f64),
                        ));
                    }
                }
                SideState::Order {
                    pending: OrderPending::Resting,
                    ..
                } => actions.push((
                    format!("cancel-{}", tag(side)),
                    TemplateCommand {
                        action: TemplateAction::Cancel {
                            slot: Slot { side, index: 0 },
                        },
                        wealth_links: vec![],
                    },
                    0.0,
                )),
                _ => {}
            }
            for (id, command, shift) in actions {
                let Ok((inventory, sides)) = catalog.after(mode, std::slice::from_ref(&command))
                else {
                    continue;
                };
                let Some(dest) = index(inventory, &sides) else {
                    continue;
                };
                let mut reset = identity(dest);
                reset.shift[edge_axis(side)] = shift;
                specs[mi].interventions.push(InterventionSpec {
                    id: id.clone(),
                    plan: Plan { commands: vec![] },
                    reset,
                    wealth: constant(0.0),
                });
                templates.push(Template {
                    mode: mi,
                    action_id: id,
                    commands: vec![command],
                });
            }
        }
    }
    let flat = modes
        .iter()
        .position(|c| c.inventory_lots == 0 && c.sides.iter().all(|(_, s)| *s == SideState::Empty))
        .ok_or("catalog has no flat mode")?;
    let _ = flat;
    let memory_tolerance = 0.0;
    Ok(Program {
        execution: Some(Execution {
            maximum_slots: 2,
            templates,
            catalog: Some(catalog),
        }),
        identity: i.contract.identity.clone(),
        contract: Some(i.contract.clone()),
        feature_version: "warmup-v1:quote-edge+hawkes-memory".into(),
        observation_version: "warmup-v1:trade-bins".into(),
        calibration_version: i.calibration_version.clone(),
        dimension: DIMENSION,
        hidden_states: 1,
        modes: specs,
        risk_budgets: vec![],
        memory,
        joint_wealth: vec![],
        adverse_selection: Some(AdverseSelection {
            estimate_sha256: sha256(
                serde_json::to_string(&i.displacement_bp)
                    .map_err(|e| e.to_string())?
                    .as_bytes(),
            ),
            resets,
        }),
        domain: Domain {
            axes: vec![
                i.edge_mesh[0].clone(),
                i.edge_mesh[1].clone(),
                i.memory_mesh.clone(),
                i.memory_mesh.clone(),
            ],
            modes: modes.len(),
            simplex_prefix: 0,
            maximum_nodes: m.maximum_nodes,
        },
        numerical: Options {
            start: 0.0,
            end: m.horizon_seconds,
            time_step: m.time_step_seconds,
            maximum_steps: m.maximum_steps,
            maximum_actions: 8,
            maximum_branches: 64,
            cfl: 0.5,
        },
        refinement: None,
        binding: Binding {
            features: vec![
                Feature::QuoteEdge { side: 1 },
                Feature::QuoteEdge { side: -1 },
                Feature::ObservedMemory {
                    channel: 0,
                    basis: 0,
                },
                Feature::ObservedMemory {
                    channel: 1,
                    basis: 0,
                },
            ],
            mode_signatures: modes.iter().map(|c| c.signature.clone()).collect(),
            observation: vec![
                FeatureObservation::Conditioned,
                FeatureObservation::Conditioned,
                FeatureObservation::Predicted {
                    tolerance: memory_tolerance,
                },
                FeatureObservation::Predicted {
                    tolerance: memory_tolerance,
                },
            ],
        },
        baseline_action: FLOW.into(),
        expires_ns: m.expires_ns,
        maximum_review_seconds: m.maximum_review_seconds,
        edge_wealth,
        edge_accounting: Some(i.accounting.clone()),
        edge_taper: vec![BID_EDGE, ASK_EDGE],
        clock: Some(Clock { decision_time: 0.0 }),
    })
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

/// Builds the release request from the warm-up dataset `dataset_bytes`
/// (an `export-training` dataset with [`export_features`]), the service
/// contract (it must carry the fee schedule the release values fills
/// with) and the mandate.
/// One build stage on stderr with elapsed time and resident memory.
fn stage(what: &str) {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    eprintln!(
        "warmup-build: {what} (t={:.0}s rss_mb={})",
        start.elapsed().as_secs_f64(),
        mm_core::joint::qvi::resident_bytes().map_or(-1, |b| (b >> 20) as i64)
    );
}
pub fn build(
    dataset_bytes: &[u8],
    contract: Contract,
    mandate: Mandate,
) -> Result<(ReleaseBuild, Report)> {
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    let features = export_features();
    if serde_json::to_value(&dataset.spec.features).map_err(|e| e.to_string())?
        != serde_json::to_value(&features).map_err(|e| e.to_string())?
    {
        return Err("warm-up dataset must export QuoteEdge(bid), QuoteEdge(ask), MarkPrice".into());
    }
    if contract.fee_schedule.is_none() {
        return Err("warm-up release values fills: the contract needs its fee schedule".into());
    }
    let schema = dataset
        .spec
        .schema
        .clone()
        .ok_or("warm-up dataset has no observation schema")?;
    if schema.trade_lots.is_empty() {
        return Err("warm-up schema must bin trade lots".into());
    }
    let dataset_sha256 = sha256(dataset_bytes);
    let split = split_time(&dataset, mandate.holdout_fraction)?
        .ok_or("dataset too short for a train/held-out split")?;
    let edges = schema.trade_lots.clone();
    let mut caveats = vec![
        "own-order latency and own-fill toxicity are not identified by public data: Real Run stays disabled".to_string(),
        "queue position is not filtered: the queue ahead is the median real best depth, cancellations ahead ignored; its extremes are the belief_compression term".to_string(),
        "ticker, book and mark batches are conditioned side evidence, not modelled events".to_string(),
    ];
    // Hawkes of aggressor trades.
    let mut request = hawkes_request(
        &HawkesPlan {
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
            mark_edges: edges.clone(),
            cap_multiple: 10.0,
            options: FitOptions {
                iterations: 400,
                initial_step: 0.5,
                parameter_tolerance: 1e-6,
                objective_tolerance: 1e-9,
            },
            execution_latency_seconds: mandate.latency.send_seconds,
        },
        &dataset,
        mandate.holdout_fraction,
    )?;
    request.split_time = Some(split);
    let hawkes_fit = fitting::fit_hawkes(&request)?;
    let parameters = hawkes_fit
        .parameters
        .clone()
        .ok_or_else(|| format!("Hawkes fit: {}", hawkes_fit.status))?;
    // Observations of the training part.
    let observed = observe(&dataset, split, &edges)?;
    let mut bin_quantities = Vec::new();
    let mut bin_means = Vec::new();
    for bin in &observed.bin_lots {
        let mean = |v: &Vec<f64>| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
        let q = [mean(&bin[0]), mean(&bin[1])];
        bin_means.push([q[0].unwrap_or(0.0), q[1].unwrap_or(0.0)]);
        bin_quantities.push([
            q[0].map_or(1, |x| x.round() as i64),
            q[1].map_or(1, |x| x.round() as i64),
        ]);
    }
    // Quote edges: OU without an own order.
    let series = |feature: usize| -> Vec<Vec<(f64, f64)>> {
        dataset
            .sequences
            .iter()
            .map(|s| {
                s.received
                    .iter()
                    .filter_map(|r| {
                        r.features
                            .get(feature)
                            .copied()
                            .flatten()
                            .map(|x| (r.end, x))
                    })
                    .collect()
            })
            .collect()
    };
    let mut edge_ou = Vec::new();
    let mut ou = [(0.0, 0.0, 0.0); 2];
    for f in 0..2 {
        let fit = fitting::fit_mean_reverting_sampled(
            &DiffusionRequest {
                series: series(f),
                holdout_fraction: mandate.holdout_fraction,
                split_time: Some(split),
            },
            1.0,
        )?;
        if fit.status == fitting::NO_DATA {
            return Err(format!(
                "quote edge {f}: no data for its mean-reverting law"
            ));
        }
        ou[f] = (fit.kappa, fit.theta, fit.variance);
        edge_ou.push(fit);
    }
    let mark = fitting::fit_diffusion(&DiffusionRequest {
        series: series(2),
        holdout_fraction: mandate.holdout_fraction,
        split_time: Some(split),
    })?;
    if mark.status == fitting::NO_DATA {
        return Err("official mark: no data for its diffusion".into());
    }
    let mark_se = (mark.variance / mark.train_increments.max(1) as f64).sqrt();
    // Queue ahead: median and high quantile of the real best depth.
    let mut queue_ahead_lots: [Vec<i64>; 2] = [vec![], vec![]];
    let mut ahead = [0i64; 2];
    let mut ahead_high = [0i64; 2];
    for side in 0..2 {
        let mut d = observed.depth[side].clone();
        let med = quantile(&mut d, 0.5).ok_or("no depth")?;
        let hi = quantile(&mut d, 0.9).ok_or("no depth")?;
        ahead[side] = med.round() as i64;
        ahead_high[side] = hi.round() as i64;
        queue_ahead_lots[side] = vec![0, ahead[side], ahead_high[side]];
    }
    // Post-fill displacement: conservative bound mean - 2 se, never
    // favourable (a positive bound is clipped to 0).
    let mut displacement_bp = [0.0; 2];
    let mut displacement_report = [None, None];
    for (side, aggressor) in [(0usize, 1usize), (1, 0)] {
        let d = displacement(
            &observed,
            aggressor,
            ahead[side] as f64,
            mandate.displacement_seconds,
        );
        displacement_report[side] = d;
        displacement_bp[side] = match d {
            Some((mean, se, _)) => (mean - 2.0 * se).min(0.0),
            None => {
                return Err(format!(
                    "post-fill displacement of side {side}: fewer than two 300 s blocks of trades through the queue"
                ));
            }
        };
    }
    // Meshes.
    let mut edge_mesh = [vec![], vec![]];
    for side in 0..2 {
        let mut v = observed.edges[side].clone();
        edge_mesh[side] = mesh(&mut v, mandate.edge_points)?;
    }
    // Memory mesh: the fitted memory along the training trades.
    let beta = parameters.beta[0];
    let mut h = [0.0f64; 2];
    let mut last: Option<f64> = None;
    let mut memory_values = Vec::new();
    for &(t, i, lots) in &observed.trades {
        if t > split {
            break;
        }
        if let Some(l) = last {
            let decay = (-beta * (t - l)).exp();
            h[0] *= decay;
            h[1] *= decay;
        }
        let c = &parameters.channels[i];
        h[i] += beta * lots as f64 / (lots as f64 + c.mark_scale);
        memory_values.push(h[0]);
        memory_values.push(h[1]);
        last = Some(t);
    }
    let hi = quantile(&mut memory_values, 0.99).unwrap_or(1.0).max(1e-6);
    let n = mandate.memory_points.max(2);
    let memory_mesh: Vec<f64> = (0..n).map(|k| hi * k as f64 / (n - 1) as f64).collect();
    // Accounting bounds.
    let (lo, hi_mark) = observed.mark_range;
    let mut exit: Vec<f64> = observed.edges[0]
        .iter()
        .chain(&observed.edges[1])
        .map(|e| e.abs())
        .collect();
    let exit_ticks = quantile(&mut exit, 0.95).ok_or("no edges")?;
    let accounting = EdgeAccounting {
        minimum_mark_ticks: lo * 0.98,
        maximum_mark_ticks: hi_mark * 1.02,
        drift_bound_ticks_per_second: mark.drift.abs() + 2.0 * mark_se,
        exit_ticks,
    };
    let floor = mandate.latency.floor_seconds;
    if !(floor.is_finite() && floor > 0.0) {
        return Err("latency floor must be positive seconds".into());
    }
    let latency = (
        mandate.latency.local_seconds.max(floor),
        mandate.latency.send_seconds.max(floor),
        mandate.latency.receipt_seconds.max(floor),
    );
    if [latency.0, latency.1, latency.2]
        .iter()
        .any(|x| !(x.is_finite() && *x > 0.0))
    {
        return Err("latency evidence must be positive seconds".into());
    }
    let calibration_version = format!("warmup-v1:dataset={}:split={split}", &dataset_sha256[..16]);
    let inputs = Inputs {
        contract: contract.clone(),
        hawkes: parameters.clone(),
        edges: edges.clone(),
        bin_quantities: bin_quantities.clone(),
        ou,
        mark_variance: mark.variance,
        ahead,
        displacement_bp,
        accounting,
        latency,
        offsets: vec![0],
        edge_mesh: edge_mesh.clone(),
        memory_mesh: memory_mesh.clone(),
        mandate: mandate.clone(),
        calibration_version: calibration_version.clone(),
    };
    let base = program(&inputs)?;
    // Error terms by re-solving moved programs against the base solve.
    stage("base solve");
    let compiled = base.reference_value()?;
    let mut errors = BTreeMap::new();
    let variant = |f: &dyn Fn(&mut Inputs)| -> Result<Program> {
        let mut moved = inputs.clone();
        f(&mut moved);
        program(&moved)
    };
    let queue = [
        variant(&|i| i.ahead = [0, 0])?,
        variant(&|i| i.ahead = ahead_high)?,
    ];
    stage("belief_compression re-solves (queue ahead extremes)");
    let belief = base.resolve_change(&compiled, &queue, "belief_compression")?;
    errors.insert("belief_compression".to_string(), belief);
    let lat = [
        variant(&|i| i.latency = (i.latency.0 * 0.5, i.latency.1 * 0.5, i.latency.2 * 0.5))?,
        variant(&|i| i.latency = (i.latency.0 * 2.0, i.latency.1 * 2.0, i.latency.2 * 2.0))?,
    ];
    stage("structural re-solves (latency halved and doubled)");
    let structural = base.resolve_change(&compiled, &lat, "structural")?;
    errors.insert("structural".to_string(), structural);
    let wider = [variant(&|i| i.offsets = vec![0, -1])?];
    stage("action_restriction re-solve (one tick behind the touch)");
    let action = base.resolve_change(&compiled, &wider, "action_restriction")?;
    stage("error terms computed");
    errors.insert("action_restriction".to_string(), action);
    let evidence = sha256(
        serde_json::to_string(&(
            &dataset_sha256,
            &queue_ahead_lots,
            &mandate.latency,
            &errors,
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
    let hawkes_events = hawkes_fit.train_events.max(1) as f64;
    let estimation = ErrorEstimation {
        maximum_nodes: mandate.maximum_nodes,
        action_restriction: declared(
            action,
            "re-solve with posting one tick behind the touch added to the action set",
        ),
        belief_compression: declared(
            belief,
            "re-solve with the queue ahead at the front of the queue and at the 90% quantile of the real best depth",
        ),
        statistical: Estimate::Perturbation {
            perturbation: Perturbation {
                z: 2.0,
                fill_rate_relative_se: 1.0 / hawkes_events.sqrt(),
                drift_mean_se_ticks: vec![
                    (BID_EDGE, edge_ou[0].theta_se),
                    (ASK_EDGE, edge_ou[1].theta_se),
                ],
                evidence_sha256: evidence.clone(),
                description: "fill intensity relative standard error 1/sqrt(training trades); OU edge mean standard errors".into(),
            },
        },
        structural: declared(
            structural,
            "re-solve with every command latency rate halved and doubled (declared latency prior, measured round trip)",
        ),
        event_tail: Estimate::Computed {
            computed: mm_core::joint::compile::ComputedTerm::HorizonDoubling,
        },
    };
    // Batch labels: trades by aggressor side and bin; everything else is
    // conditioned side evidence. A batch with both aggressor sides is not
    // supported (refused online, the release's recovery rewarms).
    let mut labels = BTreeMap::new();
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
            labels.insert(signature.clone(), Some(format!("{name}:v{bin}")));
        } else {
            labels.insert(signature.clone(), None);
        }
    }
    // Real-evidence qualification: Hawkes against Poisson on held-out trades,
    // the mark's diffusion on held-out increments.
    let mut evaluations = vec![];
    if let (Some(ll), true) = (
        hawkes_fit.holdout_log_likelihood,
        hawkes_fit.holdout_events > 0,
    ) {
        evaluations.push(Evaluation {
            target: "hawkes:aggressor-trades".into(),
            holdout_samples: hawkes_fit.holdout_events as u64,
            holdout_log_likelihood: ll,
            baseline: hawkes_fit
                .holdout_poisson_log_likelihood
                .map(|_| "poisson".into()),
            baseline_log_likelihood: hawkes_fit.holdout_poisson_log_likelihood,
        });
    }
    if let (Some(ll), true) = (mark.holdout_log_likelihood, mark.holdout_increments > 0) {
        evaluations.push(Evaluation {
            target: "diffusion:official-mark".into(),
            holdout_samples: mark.holdout_increments as u64,
            holdout_log_likelihood: ll,
            baseline: None,
            baseline_log_likelihood: None,
        });
    }
    let qualification = Qualification {
        dataset_sha256: dataset_sha256.clone(),
        split_time: split,
        evaluations,
    };
    qualification.admit(&dataset_sha256)?;
    // Support of the release: the observed ranges, with margin.
    let tick = contract.units().tick as f64;
    let support = SupportDomain {
        minimum_spread_ticks: observed.spread_ticks.0.max(1),
        maximum_spread_ticks: observed.spread_ticks.1.max(observed.spread_ticks.0.max(1)) * 4,
        maximum_order_lots: mandate.order_lots,
        maximum_inventory_lots: mandate.maximum_inventory_lots,
        minimum_reference: ((lo * 0.9) * tick).floor().max(1.0) as i64,
        maximum_reference: ((hi_mark * 1.1) * tick).ceil() as i64,
        minimum_official_mark: ((lo * 0.9) * tick).floor().max(1.0) as i64,
        maximum_official_mark: ((hi_mark * 1.1) * tick).ceil() as i64,
        max_step_seconds: 0.01,
        max_steps: 100,
        tolerance: 1e-9,
        maximum_money_projection_error: 1e-9,
    };
    let flat = base
        .execution
        .as_ref()
        .and_then(|e| e.catalog.as_ref())
        .ok_or("no catalog")?
        .modes(contract.units().lot)?
        .iter()
        .position(|c| c.inventory_lots == 0 && c.sides.iter().all(|(_, s)| *s == SideState::Empty))
        .ok_or("no flat mode")?;
    let initial = State {
        mode: flat,
        coordinates: vec![ou[0].1, ou[1].1, 0.0, 0.0],
    };
    let report = Report {
        dataset_sha256: dataset_sha256.clone(),
        symbol: dataset.symbol.clone(),
        split_time: split,
        records: dataset.sequences.iter().map(|s| s.received.len()).sum(),
        hawkes: hawkes_fit,
        bin_quantities: bin_means,
        edge_ou,
        mark,
        queue_ahead_lots,
        displacement_bp: displacement_report,
        edge_mesh: edge_mesh.to_vec(),
        memory_mesh,
        modes: base.modes.len(),
        labels: labels.clone(),
        errors,
        caveats,
    };
    let build = ReleaseBuild {
        program: base,
        initial,
        prior_evidence_hash: dataset_sha256,
        risk_resources: vec![],
        support,
        batch_labels: labels,
        initial_flow: FLOW.into(),
        maximum_market_age_ns: dataset.spec.maximum_market_age_ns,
        recovery: Some(mandate.recovery.clone()),
        errors: estimation,
        observation_schema: schema,
        qualification: Some(qualification),
    };
    Ok((build, report))
}
