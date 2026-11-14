//! A two-sided posting release built from recorded data (audit A8; review9
//! A, B, G, H). One order slot per side on the parametric execution
//! catalog, mark-relative coordinates, the fitted price dynamics in the
//! model, fills booked at the order's own price, and a receding-horizon
//! clock so one release runs continuously.
//!
//! Coordinates (`Feature::QuoteEdge`, ticks): `e_bid = mark - p_bid` and
//! `e_ask = p_ask - mark`, where `p` is the side's live order price, or the
//! side's best price while it has none; plus one path-risk budget. Neither
//! the bid nor the mark is an absolute axis: the old 3-point absolute
//! bid × mark grid was what made the interpolation error 1.41 USD.
//!
//! Where every number comes from ([`calibrate`]):
//! - edge of a side without a live order (it follows the book and the
//!   mark): an Ornstein-Uhlenbeck fit of the exported `QuoteEdge` series
//!   (`fitting::fit_mean_reverting`);
//! - edge of a live order (its price is fixed, the mark moves): the
//!   official mark's diffusion variance, fitted on a second export of the
//!   same recording with the one feature `MarkPrice`; the mark drift is not
//!   put in the edge (its sign is not known): its bound `|mu| + 2 se` is
//!   charged against every position (`compile::EdgeAccounting`);
//! - fill intensity of a live order: the replayed intensity of hypothetical
//!   join orders of the adverse selection estimate at the join edge (the
//!   OU mean), falling by `exp(-k (e - theta))` with `k = ln(lambda_join /
//!   lambda_behind)` from the orders one tick behind (an upper bound of a
//!   real order's: no own queue position, no impact);
//! - each own fill revalues the post-fill inventory by the estimate's most
//!   adverse bounded from-fill displacement of its side (written from the
//!   estimate file, never by hand);
//! - the close at the horizon, u(T, q) = X_close(q) − q·m: sweeping the
//!   recorded book for `|q|` lots costs, per lot from the official mark,
//!   the 95 % quantile of the estimate replay's sweeps of that size
//!   (`passive_replay::CloseSweep`, both sides pooled, made nondecreasing
//!   in |q|), plus the contract's taker fee; a size the recorded depth did
//!   not always cover is refused;
//! - other own-order transitions (send, acknowledgement, cancel
//!   acknowledgement, a post held by the kernel): declared prior rates, no
//!   data (public data has no own orders, audit D2).
//!
//! Choices, stated rather than hidden:
//! - amend is replaced by cancel-then-post: the model cancels, the mode
//!   change triggers an immediate new decision, and it may post again once
//!   the cancel is acknowledged. Cost against an amend: one acknowledgement
//!   round trip with no order on that side, two requests instead of one,
//!   and the queue position is lost (Binance loses it on a price amend
//!   anyway; the template only posts at the touch, so the replacement is
//!   always at a new price);
//! - one order per side, of one of the sizes `order_lots`: every size has
//!   its own post action, its own fill law (the estimate replay's
//!   hypothetical orders of that size), and its own close cost; which size
//!   is posted is the QVI's choice between the post actions, the plan's
//!   lots come from the chosen action, and a partly filled order continues
//!   with its remaining lots (its own modes); a partial fill (orders of two
//!   lots and more) has the declared share `partial_fill_share` of the
//!   fill intensity, no data;
//! - the five non-numerical error terms: `statistical` is re-solved at the
//!   fitted parameters' confidence bounds, `event_tail` by doubling the
//!   horizon; the other three keep whatever the input says, and a public
//!   recording cannot estimate them, so the input should say unknown: the
//!   gate then admits no new risk.
use crate::{Result, training_export::Dataset};
use mm_core::{
    contracts::{Contract, ReleaseBuild, SupportDomain},
    joint::{
        belief_qvi::{
            Affine, FlowSpec, InterventionSpec, MarkedObservation, Nonlinear, Reset, RiskBudget,
        },
        compile::{
            AdverseSelection, CloseCost, ComputedTerm, EdgeAccounting, EdgeFill, EdgePath,
            EdgeWealthAttachment, ErrorEstimation, Estimate, ModeSpec, PendingExposure,
            Perturbation, Program,
        },
        control::Plan as ControlPlan,
        execution_lift::{self, DelayLaw, DelayLaws, LiftInput, QueueLaw},
        fitting::{self, DiffusionFit, DiffusionRequest, MeanRevertingFit},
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

/// Axes of the base release (no execution hidden states): the feature
/// axes start at 0. With hidden states every feature axis moves right by
/// `hidden_states - 1` (see [`Layout`]).
pub const BID_EDGE: usize = 0;
pub const ASK_EDGE: usize = 1;
pub const RISK: usize = 2;
pub const PRIVATE: &str = "private";
pub const MARKET: &str = "market";
pub const FLOW: &str = "keep";
const SIDES: [i8; 2] = [1, -1];

/// The base release's bound features, in axis order (after the posterior
/// prefix, if any). [`features_of`] adds the optional state axes.
pub fn features() -> Vec<Feature> {
    vec![
        Feature::QuoteEdge { side: 1 },
        Feature::QuoteEdge { side: -1 },
        Feature::RiskBudget { index: 0 },
    ]
}
/// The bound features of a release built from `input`, in axis order
/// after the posterior prefix.
pub fn features_of(_input: &TemplateInput) -> Vec<Feature> {
    features()
}
/// Their observation rules.
pub fn observation_of(_input: &TemplateInput) -> Vec<FeatureObservation> {
    observation()
}
/// The base release's observation rules.
pub fn observation() -> Vec<FeatureObservation> {
    vec![
        FeatureObservation::Conditioned,
        FeatureObservation::Conditioned,
        FeatureObservation::Predicted { tolerance: 0.0 },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateInput {
    pub contract: Contract,
    /// The order sizes a post may choose from, in contract lots, increasing.
    pub order_lots: Vec<i64>,
    /// Inventory stays within `[-maximum, maximum]` lots.
    pub maximum_inventory_lots: i64,
    /// Rate (per second) of public batches (label `market`).
    pub market_batch_rate: f64,
    /// Rate of private batches that leave the execution as it is.
    pub private_batch_rate: f64,
    /// Prior rate of each own-order transition other than a fill. No data.
    pub own_transition_prior_rate: f64,
    /// Share of a live order's fill intensity that fills part of it
    /// (orders of two lots or more). Declared, no data.
    #[serde(default)]
    pub partial_fill_share: f64,
    /// Axis of both edges, ticks.
    pub edge_axis: Vec<f64>,
    /// `start` is the decision time of the receding-horizon clock.
    pub numerical: Options,
    pub maximum_nodes: usize,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    pub support: SupportDomain,
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub maximum_market_age_ns: u64,
    /// Error inputs; `statistical` and `event_tail` are replaced by their
    /// computed forms in [`calibrate`]. `residual_reviews`, the reviews a
    /// session may make, sets the residual budget D (the largest measured
    /// residual times it); absent, D is unknown and the release adds no
    /// risk.
    pub errors: ErrorEstimation,
    /// Initial coordinates (bid edge, ask edge, risk) of the flat book.
    pub initial_coordinates: Vec<f64>,
    pub holdout_fraction: f64,
    /// Standard errors the statistical term moves the fitted parameters by.
    pub statistical_z: f64,
    /// The edges and the mark are fitted on their values sampled every
    /// this many seconds (`fitting::resample`): the time scale of an
    /// order's life, not the sub-second jumps of a 1 s mark and a 100 ms
    /// touch, which a diffusion fitted increment by increment overstates.
    pub sampling_seconds: f64,
    /// The release's rewarm contract (design 15.3 / 15.7), part of the
    /// release and its hash: after a restart, or when the information state
    /// leaves the value support, the kernel cancels, rewarms the belief for
    /// `warmup_ns` of evidence and only then decides again; the
    /// `maximum_rewarms + 1`-th outage of a WAL latches the model fault.
    pub recovery: mm_core::contracts::ModelRecovery,
    /// Derive `edge_axis` from the data in [`calibrate`]: `points` nodes
    /// evenly spaced between the lower and upper `(1 − coverage) / 2`
    /// quantiles of both empty-side edges sampled every `sampling_seconds`
    /// (training part). Edges beyond the axis are the truncation the
    /// `state_truncation` term (exit bound) charges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_coverage: Option<EdgeCoverage>,
    /// Read the fills' adverse selection at this markout horizon (one of
    /// the estimate's; the model's holding scale) as the sample-weighted
    /// mean of the gate cells' lower bounds, instead of the most adverse
    /// cell over every horizon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adverse_selection_horizon_s: Option<f64>,
    /// Further post prices, in ticks behind the side's best price (1: one
    /// tick behind), beside the touch. Empty for a release; the action
    /// restriction estimate ([`action_restriction`]) solves the same
    /// model with them to measure what posting only at the touch loses.
    /// A post behind the touch has the same fill law at its own edge
    /// (`exp(-k (e - theta))`): the edge coordinate carries the price.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_behind_ticks: Vec<i64>,
    /// Execution hidden states; absent: the execution state is the catalog
    /// mode alone (every own-order transition observed at once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionInput>,
}
/// Execution hidden states (design 5.4, 6.1; `execution_lift`): the own
/// orders' latent chain enters the program. The queue position has one
/// class (the Front/Back bounds are two solves, coordinator ruling 1), so
/// a side has at most 3 latent states: sent / effective / filled not
/// notified, or cancelling / filled / cancelled not acknowledged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionInput {
    /// Delay laws of placement, cancel and notification; without own
    /// orders the conservative prior of
    /// `release_calibration::queue_statistics` (its `delays`).
    pub delays: DelayLaws,
    /// Replace each delay by the exponential of its mean (one phase): the
    /// minimal hidden chain; the tail's effect is a stated approximation.
    #[serde(default)]
    pub exponential_delays: bool,
    /// Probability a post-only post is rejected; declared.
    pub post_reject_probability: f64,
    /// Sides without a latent chain (`LiftInput::untracked_sides`): a
    /// cheaper release (see the module documentation of
    /// `execution_lift`); empty: both sides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked_sides: Vec<i8>,
}
impl ExecutionInput {
    fn delay(&self, law: &DelayLaw) -> Result<DelayLaw> {
        if !self.exponential_delays {
            return Ok(law.clone());
        }
        let (mean, _) = law.moments()?;
        Ok(DelayLaw {
            hazard: mm_core::joint::latency::Hazard {
                knots: vec![0.0],
                log_rates: vec![-mean.ln()],
                coefficients: vec![],
            },
            features: vec![],
            source: law.source.clone(),
        })
    }
    /// The lift's input; `edge_axes` is set once the layout is known.
    fn lift_input(&self, input: &TemplateInput) -> Result<LiftInput> {
        Ok(LiftInput {
            delays: DelayLaws {
                place_effective: self.delay(&self.delays.place_effective)?,
                cancel_effective: self.delay(&self.delays.cancel_effective)?,
                notification: self.delay(&self.delays.notification)?,
            },
            queues: SIDES.iter().map(|s| (*s, QueueLaw::front())).collect(),
            post_reject_probability: self.post_reject_probability,
            administrative_rate: input.own_transition_prior_rate,
            private_base: PRIVATE.into(),
            held_post_bases: vec![PRIVATE.into(), MARKET.into(), String::new()],
            flow: FLOW.into(),
            edge_axes: vec![],
            order_lots: input.order_lots[0],
            untracked_sides: self.untracked_sides.clone(),
        })
    }
}
/// Axis positions of a release: the posterior prefix (`offset =
/// hidden_states - 1` coordinates) first, then the bound features.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub offset: usize,
    pub dimension: usize,
}
impl Layout {
    pub fn new(hidden_states: usize, features: usize) -> Self {
        let offset = hidden_states.saturating_sub(1);
        Self {
            offset,
            dimension: offset + features,
        }
    }
    pub fn bid(&self) -> usize {
        self.offset + BID_EDGE
    }
    pub fn ask(&self) -> usize {
        self.offset + ASK_EDGE
    }
    pub fn risk(&self) -> usize {
        self.offset + RISK
    }
    pub fn edge(&self, side: i8) -> usize {
        if side > 0 { self.bid() } else { self.ask() }
    }
    fn c(&self, v: f64) -> Affine {
        Affine {
            intercept: v,
            coefficients: vec![0.0; self.dimension],
            nonlinear: vec![],
        }
    }
    fn identity(&self, mode: usize) -> Reset {
        Reset {
            couplings: vec![],
            mode,
            scale: vec![1.0; self.dimension],
            shift: vec![0.0; self.dimension],
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeCoverage {
    pub coverage: f64,
    pub points: usize,
}

/// Fill intensity of a live order on one side: `join_rate * exp(-decay *
/// (edge - join_edge))` per second.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillLaw {
    pub join_rate: f64,
    pub join_fills: u64,
    pub behind_rate: Option<f64>,
    pub decay_per_tick: f64,
    pub join_edge: f64,
}
/// The fill laws of orders of `lots`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SizeFill {
    pub lots: i64,
    /// Bid, ask.
    pub laws: [FillLaw; 2],
    /// Whether the estimate replayed orders of exactly this size (false: a
    /// single-size release on an estimate of another size, reported).
    pub size_matched: bool,
}
impl Fitted {
    fn fill_of(&self, lots: i64) -> Result<&[FillLaw; 2]> {
        self.fill
            .iter()
            .find(|f| f.lots == lots)
            .map(|f| &f.laws)
            .ok_or_else(|| format!("no fill law for orders of {lots} lots"))
    }
}
/// Every fitted number the program is built from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fitted {
    /// Bid, ask.
    pub empty_edge: [MeanRevertingFit; 2],
    pub mark: DiffusionFit,
    pub mark_drift_se: f64,
    pub mark_drift_bound: f64,
    /// Fill laws (bid, ask) of each order size.
    pub fill: Vec<SizeFill>,
    /// Close cost per lot by inventory size (see `EdgeAccounting`).
    pub close_ticks: Vec<CloseCost>,
}

fn side_state(mode: &CatalogMode, side: i8) -> SideState {
    mode.sides
        .iter()
        .find(|(s, _)| *s == side)
        .map(|(_, s)| *s)
        .unwrap_or(SideState::Empty)
}
fn live(state: SideState) -> bool {
    matches!(state, SideState::Order { .. })
}

/// One transition of one side's execution state.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Step {
    next: SideState,
    /// Lots filled (0: not a fill).
    filled: i64,
    /// Share of the side's fill intensity (fills only).
    share: f64,
}
/// Successors of one side's state in one private batch.
fn side_successors(state: SideState, partial_share: f64) -> Vec<Step> {
    use CommandKind::{Cancel, Post};
    use mm_core::engine::CommandStatus::{Attempted, Prepared};
    let plain = |next| Step {
        next,
        filled: 0,
        share: 0.0,
    };
    let mut out = Vec::new();
    match state {
        SideState::Empty => {}
        SideState::Held { total_lots } => {
            // Released by the kernel once health and the quote gates allow
            // it, or abandoned when it expires.
            out.push(plain(SideState::Order {
                total_lots,
                filled_lots: 0,
                pending: OrderPending::Place(Prepared),
            }));
            out.push(plain(SideState::Empty));
        }
        SideState::Orphan(Cancel, Prepared) => {
            out.push(plain(SideState::Orphan(Cancel, Attempted)));
            out.push(plain(SideState::Empty));
        }
        SideState::Orphan(_, _) => out.push(plain(SideState::Empty)),
        SideState::Order {
            total_lots,
            filled_lots,
            pending,
        } => {
            let order = |f: i64, p: OrderPending| SideState::Order {
                total_lots,
                filled_lots: f,
                pending: p,
            };
            let left = total_lots - filled_lots;
            // Fills of a live order (on the book or possibly so).
            let fills = |out: &mut Vec<Step>, complete: SideState, pending: OrderPending| {
                let partial = if left > 1 { partial_share } else { 0.0 };
                out.push(Step {
                    next: complete,
                    filled: left,
                    share: 1.0 - partial,
                });
                for k in 1..left {
                    out.push(Step {
                        next: order(filled_lots + k, pending),
                        filled: k,
                        share: partial / (left - 1) as f64,
                    });
                }
            };
            match pending {
                OrderPending::Place(Prepared) => {
                    // The decision's post held back by the kernel (account
                    // health or a quote gate): it waits unprepared.
                    out.push(plain(SideState::Held { total_lots }));
                    out.push(plain(order(filled_lots, OrderPending::Place(Attempted))));
                    // Sent and acknowledged in one batch.
                    out.push(plain(order(filled_lots, OrderPending::Resting)));
                    // Abandoned before it was sent.
                    out.push(plain(SideState::Empty));
                }
                OrderPending::Place(_) => {
                    out.push(plain(order(filled_lots, OrderPending::Resting)));
                    // Rejected (post-only would cross) or expired.
                    out.push(plain(SideState::Empty));
                    fills(&mut out, SideState::Orphan(Post, Attempted), pending);
                }
                OrderPending::Resting => fills(&mut out, SideState::Empty, pending),
                OrderPending::Cancel(status) => {
                    if status == Prepared {
                        out.push(plain(order(filled_lots, OrderPending::Cancel(Attempted))));
                    }
                    out.push(plain(SideState::Empty));
                    out.push(plain(order(filled_lots, OrderPending::Resting)));
                    fills(&mut out, SideState::Orphan(Cancel, status), pending);
                }
            }
        }
    }
    let mut unique: Vec<Step> = Vec::new();
    for s in out {
        if !unique.iter().any(|u| u.next == s.next) {
            unique.push(s);
        }
    }
    unique
}

/// Fill intensity of a live order of `side` as a field of the coordinates.
fn fill_weight(l: &Layout, law: &FillLaw, side: i8, share: f64) -> Affine {
    let mut field = l.c(law.decay_per_tick * law.join_edge);
    field.coefficients[l.edge(side)] = -law.decay_per_tick;
    Affine {
        intercept: 0.0,
        coefficients: vec![0.0; l.dimension],
        nonlinear: vec![Nonlinear::Exponential {
            weight: law.join_rate * share,
            field: Box::new(field),
        }],
    }
}

/// The program, its adverse selection targets and the catalog modes.
pub struct Built {
    pub build: ReleaseBuild,
    pub targets: Vec<crate::release_calibration::AdverseSelectionTarget>,
    /// What the execution hidden states approximate (`Lifted::caveats`).
    pub caveats: Vec<String>,
}
/// Builds the release request from the fitted numbers. `adverse` is
/// written afterwards from the estimate (see [`calibrate`]).
pub fn program(input: &TemplateInput, fitted: &Fitted) -> Result<Built> {
    let sizes = &input.order_lots;
    let smallest = *sizes.first().ok_or("no order size")?;
    let base_features = features_of(input).len();
    if smallest <= 0
        || sizes.windows(2).any(|w| w[1] <= w[0])
        || input.maximum_inventory_lots < smallest
        || input.initial_coordinates.len() != base_features
        || !(0.0..1.0).contains(&input.partial_fill_share)
        || input.edge_axis.len() < 3
    {
        return Err("invalid edge release template input".into());
    }
    if input.execution.is_some() && (sizes.len() != 1 || input.partial_fill_share != 0.0) {
        // The lift fills an order's whole remainder with one front fill
        // law per side.
        return Err("execution hidden states need one order size and no partial fills".into());
    }
    let catalog = Catalog {
        sides: SIDES.to_vec(),
        order_lots: sizes.clone(),
        minimum_inventory_lots: -input.maximum_inventory_lots,
        maximum_inventory_lots: input.maximum_inventory_lots,
    };
    let contract = &input.contract;
    let modes = catalog.modes(contract.units().lot)?;
    let find = |inventory: i64, sides: &[(i8, SideState)]| {
        modes
            .iter()
            .position(|m| m.inventory_lots == inventory && m.sides == sides)
    };
    // Hidden states first: they fix where every feature axis is.
    let mut lift_input = input
        .execution
        .as_ref()
        .map(|e| e.lift_input(input))
        .transpose()?;
    let hidden = match &lift_input {
        Some(l) => execution_lift::hidden_states(l, &modes)?,
        None => 1,
    };
    let l = Layout::new(hidden, base_features);
    let h = hidden;
    let c = |v: f64| l.c(v);
    let diagonal = |rate: f64| -> Vec<Vec<Affine>> {
        (0..h)
            .map(|i| (0..h).map(|j| c(if i == j { rate } else { 0.0 })).collect())
            .collect()
    };
    let zeros = || vec![vec![c(0.0); h]; h];
    // The reset of an observed step of `side` from `source` to
    // `destination`: the order is gone, the edge is the book's again,
    // reset to the empty-side mean (conditioned at the next batch).
    let step_reset = |source: SideState, next: SideState, side: i8, destination: usize| {
        let mut reset = l.identity(destination);
        if live(source) && !live(next) {
            let k = usize::from(side < 0);
            reset.scale[l.edge(side)] = 0.0;
            reset.shift[l.edge(side)] = fitted.empty_edge[k].theta;
        }
        reset
    };
    let lifted = match &mut lift_input {
        Some(li) => {
            li.edge_axes = SIDES.iter().map(|s| (*s, l.edge(*s))).collect();
            let law = fitted.fill_of(smallest)?;
            Some(execution_lift::lift(
                li,
                &modes,
                l.dimension,
                &|side| Ok(fill_weight(&l, &law[usize::from(side < 0)], side, 1.0)),
                &|source, destination, side| {
                    Ok(step_reset(
                        side_state(&modes[source], side),
                        side_state(&modes[destination], side),
                        side,
                        destination,
                    ))
                },
            )?)
        }
        None => None,
    };
    let sigma_mark = fitted.mark.variance;
    let mut specs = Vec::new();
    let mut templates = Vec::new();
    let mut edge_wealth: Vec<EdgeWealthAttachment> = Vec::new();
    let mut targets = Vec::new();
    // The complete fill of a fresh order of each (side, size): what its
    // post template links.
    let mut complete: BTreeMap<(i8, i64), (usize, String)> = BTreeMap::new();
    for (m, mode) in modes.iter().enumerate() {
        let mut drift = vec![c(0.0); l.dimension];
        let mut variance = vec![c(0.0); l.dimension];
        for (k, side) in SIDES.iter().enumerate() {
            let axis = l.edge(*side);
            if live(side_state(mode, *side)) {
                variance[axis] = c(sigma_mark);
            } else {
                let ou = &fitted.empty_edge[k];
                let mut d = c(ou.kappa * ou.theta);
                d.coefficients[axis] = -ou.kappa;
                drift[axis] = d;
                variance[axis] = c(ou.variance);
            }
        }
        // Batches that leave the execution as it is: the identity on the
        // hidden state (an h x h diagonal kernel).
        let mut observations = vec![
            MarkedObservation {
                label: MARKET.into(),
                kernel: diagonal(input.market_batch_rate),
                wealth: zeros(),
                reset: l.identity(m),
            },
            MarkedObservation {
                label: PRIVATE.into(),
                kernel: diagonal(input.private_batch_rate),
                wealth: zeros(),
                reset: l.identity(m),
            },
        ];
        let (hidden_rates, hidden_wealth) = match &lifted {
            Some(lifted) => {
                let ml = &lifted.modes[m];
                observations.extend(ml.observations.iter().cloned());
                for a in &ml.edge_wealth {
                    let fill = &a.paths[0].fills[0];
                    let state = side_state(mode, fill.side);
                    if let SideState::Order {
                        total_lots,
                        filled_lots: 0,
                        ..
                    } = state
                        && fill.lots == total_lots
                    {
                        complete
                            .entry((fill.side, total_lots))
                            .or_insert((m, a.label.clone()));
                    }
                    targets.push(crate::release_calibration::AdverseSelectionTarget {
                        mode: m,
                        flow: FLOW.into(),
                        label: a.label.clone(),
                        side: fill.side,
                        level_ticks: 0,
                    });
                    edge_wealth.push(a.clone());
                }
                (ml.hidden_rates.clone(), ml.hidden_wealth.clone())
            }
            None => {
                program_steps(
                    input,
                    fitted,
                    &l,
                    &modes,
                    m,
                    &mut observations,
                    &mut edge_wealth,
                    &mut targets,
                    &mut complete,
                    &step_reset,
                )?;
                (vec![vec![c(0.0)]], vec![vec![c(0.0)]])
            }
        };
        let mut interventions = Vec::new();
        for side in SIDES {
            let state = side_state(mode, side);
            let name = if side > 0 { "bid" } else { "ask" };
            let behind: Vec<i64> = std::iter::once(0)
                .chain(input.extra_behind_ticks.iter().copied())
                .collect();
            for (&lots, &behind) in sizes
                .iter()
                .flat_map(|l| behind.iter().map(move |b| (l, b)))
            {
                let reach = mode.inventory_lots + i64::from(side) * lots;
                if state == SideState::Empty && reach.abs() <= input.maximum_inventory_lots {
                    let sides: Vec<(i8, SideState)> = mode
                        .sides
                        .iter()
                        .map(|(s, x)| {
                            if *s == side {
                                (
                                    *s,
                                    SideState::Order {
                                        total_lots: lots,
                                        filled_lots: 0,
                                        pending: OrderPending::Place(
                                            mm_core::engine::CommandStatus::Prepared,
                                        ),
                                    },
                                )
                            } else {
                                (*s, *x)
                            }
                        })
                        .collect();
                    let destination =
                        find(mode.inventory_lots, &sides).ok_or("placed mode missing")?;
                    let mut id = if sizes.len() == 1 {
                        format!("post_{name}")
                    } else {
                        format!("post_{name}_{lots}")
                    };
                    let mut reset = l.identity(destination);
                    if behind > 0 {
                        id = format!("{id}_behind{behind}");
                        // The order's edge is the side's edge plus the
                        // ticks behind (parametric: shift = -side x offset).
                        reset.shift[l.edge(side)] = behind as f64;
                    }
                    interventions.push(InterventionSpec {
                        id: id.clone(),
                        plan: ControlPlan::default(),
                        reset,
                        wealth: c(0.0),
                    });
                    templates.push((
                        m,
                        destination,
                        Template {
                            mode: m,
                            action_id: id,
                            commands: vec![TemplateCommand {
                                action: TemplateAction::Post {
                                    side,
                                    price: Price {
                                        axis: l.edge(side),
                                        offset_ticks: -i64::from(side) * behind,
                                    },
                                    lots,
                                },
                                wealth_links: vec![],
                            }],
                        },
                    ));
                }
            }
            if let SideState::Order {
                total_lots,
                filled_lots,
                pending: OrderPending::Resting,
            } = state
            {
                let sides: Vec<(i8, SideState)> = mode
                    .sides
                    .iter()
                    .map(|(s, x)| {
                        if *s == side {
                            (
                                *s,
                                SideState::Order {
                                    total_lots,
                                    filled_lots,
                                    pending: OrderPending::Cancel(
                                        mm_core::engine::CommandStatus::Prepared,
                                    ),
                                },
                            )
                        } else {
                            (*s, *x)
                        }
                    })
                    .collect();
                let destination =
                    find(mode.inventory_lots, &sides).ok_or("cancelling mode missing")?;
                let id = format!("cancel_{name}");
                interventions.push(InterventionSpec {
                    id: id.clone(),
                    plan: ControlPlan::default(),
                    reset: l.identity(destination),
                    wealth: c(0.0),
                });
                templates.push((
                    m,
                    destination,
                    Template {
                        mode: m,
                        action_id: id,
                        commands: vec![TemplateCommand {
                            action: TemplateAction::Cancel {
                                slot: Slot { side, index: 0 },
                            },
                            wealth_links: vec![],
                        }],
                    },
                ));
            }
        }
        specs.push(ModeSpec {
            resource_rank: 10 - mode.commands() as u64,
            flows: vec![FlowSpec {
                scheduled: None,
                id: FLOW.into(),
                plan: ControlPlan::default(),
                hidden_rates,
                hidden_wealth,
                drift,
                variance,
                wealth_rate: vec![c(0.0); h],
                observations,
            }],
            interventions,
            terminal: vec![c(0.0); h],
            resolved_boundary: None,
        });
    }
    // Each post links the complete fill of the order it places.
    let mut finished = Vec::new();
    for (_, _, mut template) in templates {
        if let TemplateAction::Post { side, lots, .. } = template.commands[0].action {
            let (mode, label) = complete
                .get(&(side, lots))
                .ok_or("post template without a complete fill")?;
            template.commands[0].wealth_links = vec![WealthLink {
                mode: *mode,
                flow: FLOW.into(),
                label: label.clone(),
                path: 0,
                fill: 0,
            }];
        }
        finished.push(template);
    }
    let n = modes.len();
    let empty =
        find(0, &[(1, SideState::Empty), (-1, SideState::Empty)]).ok_or("flat mode missing")?;
    let tick = contract.units().tick as f64;
    let mut axes: Vec<Vec<f64>> = vec![vec![0.0, 1.0]; l.offset];
    axes.extend([
        input.edge_axis.clone(),
        input.edge_axis.clone(),
        vec![0.0, 1.0],
    ]);
    let mut initial = execution_lift::point_prior(h);
    initial.extend(input.initial_coordinates.iter().copied());
    let program = Program {
        execution: Some(Execution {
            maximum_slots: 2,
            templates: finished,
            catalog: Some(catalog),
        }),
        identity: contract.identity.clone(),
        contract: Some(contract.clone()),
        feature_version: "quote-edge-v1".into(),
        observation_version: "quote-edge-v1".into(),
        calibration_version: "template".into(),
        dimension: l.dimension,
        hidden_states: h,
        modes: specs,
        risk_budgets: vec![RiskBudget {
            axis: l.risk(),
            terminal_loss: vec![vec![c(0.0); h]; n],
            minimum: 0.0,
            maximum: 1.0,
        }],
        memory: vec![],
        joint_wealth: vec![],
        adverse_selection: None,
        domain: Domain {
            axes,
            modes: n,
            simplex_prefix: l.offset,
            maximum_nodes: input.maximum_nodes,
        },
        numerical: input.numerical.clone(),
        refinement: None,
        binding: Binding {
            features: features_of(input),
            mode_signatures: modes.iter().map(|m| m.signature.clone()).collect(),
            observation: observation_of(input),
        },
        baseline_action: FLOW.into(),
        expires_ns: input.expires_ns,
        maximum_review_seconds: input.maximum_review_seconds,
        edge_wealth,
        edge_accounting: Some(EdgeAccounting {
            minimum_mark_ticks: input.support.minimum_official_mark as f64 / tick,
            maximum_mark_ticks: input.support.maximum_official_mark as f64 / tick,
            drift_bound_ticks_per_second: fitted.mark_drift_bound,
            close_ticks: fitted.close_ticks.clone(),
            pending: PendingExposure {
                // The fill law at the nearest edge of the axis bounds a
                // live order's intensity.
                fill_rate_per_second: fitted
                    .fill
                    .iter()
                    .flat_map(|f| f.laws.iter())
                    .map(|f| {
                        let nearest = input
                            .edge_axis
                            .iter()
                            .copied()
                            .fold(f64::INFINITY, f64::min);
                        f.join_rate * (f.decay_per_tick * (f.join_edge - nearest).max(0.0)).exp()
                    })
                    .fold(0.0, f64::max),
                confirm_seconds: 1.0 / input.own_transition_prior_rate,
            },
            margin: None,
            // Lots filled before the notification: the terminal closes the
            // physical inventory (design 4.2: the exposure before the
            // closing cancel is confirmed).
            unbooked_lots: lifted
                .as_ref()
                .map(|x| x.modes.iter().map(|m| m.unbooked_lots.clone()).collect())
                .unwrap_or_default(),
        }),
        edge_taper: vec![l.bid(), l.ask()],
        clock: Some(Clock {
            decision_time: input.numerical.start,
        }),
    };
    let build = ReleaseBuild {
        program,
        initial: State {
            mode: empty,
            coordinates: initial,
        },
        prior_evidence_hash: "0".repeat(64),
        risk_resources: vec![1.0],
        support: input.support.clone(),
        batch_labels: input.batch_labels.clone(),
        initial_flow: FLOW.into(),
        maximum_market_age_ns: input.maximum_market_age_ns,
        recovery: Some(input.recovery.clone()),
        errors: input.errors.clone(),
        observation_schema: None,
    };
    Ok(Built {
        build,
        targets,
        caveats: lifted.map(|x| x.caveats).unwrap_or_default(),
    })
}
/// The observed execution steps of mode `m` of a release without hidden
/// states (every own-order transition is observed when it happens).
#[allow(clippy::too_many_arguments)]
fn program_steps(
    input: &TemplateInput,
    fitted: &Fitted,
    l: &Layout,
    modes: &[CatalogMode],
    m: usize,
    observations: &mut Vec<MarkedObservation>,
    edge_wealth: &mut Vec<EdgeWealthAttachment>,
    targets: &mut Vec<crate::release_calibration::AdverseSelectionTarget>,
    complete: &mut BTreeMap<(i8, i64), (usize, String)>,
    step_reset: &dyn Fn(SideState, SideState, i8, usize) -> Reset,
) -> Result<()> {
    let mode = &modes[m];
    let find = |inventory: i64, sides: &[(i8, SideState)]| {
        modes
            .iter()
            .position(|m| m.inventory_lots == inventory && m.sides == sides)
    };
    for (k, side) in SIDES.iter().enumerate() {
        let state = side_state(mode, *side);
        for step in side_successors(state, input.partial_fill_share) {
            let sides: Vec<(i8, SideState)> = mode
                .sides
                .iter()
                .map(|(s, x)| (*s, if s == side { step.next } else { *x }))
                .collect();
            let inventory = mode.inventory_lots + i64::from(*side) * step.filled;
            let Some(destination) = find(inventory, &sides) else {
                continue;
            };
            let waiting = |x: SideState| matches!(x, SideState::Held { .. });
            // A held post changes with the kernel's own checks, which
            // can follow any batch or none: every base label.
            let bases: &[&str] = if waiting(state) || waiting(step.next) {
                &[PRIVATE, MARKET, ""]
            } else {
                &[PRIVATE]
            };
            let reset = step_reset(state, step.next, *side, destination);
            for base in bases {
                let label = execution_label(base, &modes[destination].name);
                if observations.iter().any(|o| o.label == label) {
                    continue;
                }
                let rate = if step.filled > 0 {
                    let SideState::Order {
                        total_lots,
                        filled_lots,
                        ..
                    } = state
                    else {
                        return Err("a fill from a side without an order".into());
                    };
                    if filled_lots == 0 && step.filled == total_lots && base == &PRIVATE {
                        complete
                            .entry((*side, total_lots))
                            .or_insert((m, label.clone()));
                    }
                    let law = &fitted.fill_of(total_lots)?[k];
                    edge_wealth.push(EdgeWealthAttachment {
                        mode: m,
                        flow: FLOW.into(),
                        label: label.clone(),
                        paths: vec![EdgePath {
                            source: 0,
                            destination: 0,
                            weight: fill_weight(l, law, *side, step.share),
                            fills: vec![EdgeFill {
                                liquidity: Liquidity::Maker,
                                side: *side,
                                lots: step.filled,
                                edge_axis: l.edge(*side),
                            }],
                        }],
                    });
                    targets.push(crate::release_calibration::AdverseSelectionTarget {
                        mode: m,
                        flow: FLOW.into(),
                        label: label.clone(),
                        side: *side,
                        level_ticks: 0,
                    });
                    0.0
                } else {
                    input.own_transition_prior_rate
                };
                observations.push(MarkedObservation {
                    label,
                    kernel: vec![vec![l.c(rate)]],
                    wealth: vec![vec![l.c(0.0)]],
                    reset: reset.clone(),
                });
            }
        }
    }
    Ok(())
}

/// What [`calibrate`] fitted and wrote, with every input's sha256.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub dataset_sha256: String,
    pub mark_dataset_sha256: String,
    pub estimate_sha256: String,
    pub input_sha256: String,
    pub calibration_version: String,
    pub split_time: Option<f64>,
    pub fitted: Fitted,
    pub adverse_selection: Vec<crate::release_calibration::AdverseSelectionApplied>,
    pub modes: usize,
    pub caveats: Vec<String>,
}
/// Action restriction estimate (FINAL_SYSTEM_DESIGN 7.2-7.4): the same
/// calibrated model with a richer action set, posts also `behind` ticks
/// behind the touch ([`TemplateInput::extra_behind_ticks`]), solved on the
/// release's own grid; the bound is the largest value the expanded set
/// gains at any node of the released domain at any released slice time
/// (`gain`; the released set is a subset, so the expanded value is no
/// lower up to the numerical error, reported as `loss`). Only this one
/// expansion is measured: a still richer set (other sizes, amends,
/// several orders per side) may gain more.
pub fn action_restriction(
    input: &TemplateInput,
    dataset_bytes: &[u8],
    mark_dataset_bytes: &[u8],
    estimate_bytes: &[u8],
    behind: &[i64],
) -> Result<serde_json::Value> {
    if behind.is_empty() || behind.iter().any(|b| *b <= 0) || !input.extra_behind_ticks.is_empty() {
        return Err("action restriction: positive extra ticks on a release input".into());
    }
    // A post behind the touch moves the edge up by the ticks behind: the
    // edge axis is extended upward by its last spacing until it holds the
    // released top plus the largest offset, and both action sets are
    // solved on that axis (so the comparison does not mix in a moved
    // truncation); the values are compared at the released nodes.
    let (_, report) = calibrate(input, dataset_bytes, mark_dataset_bytes, estimate_bytes)?;
    let mut axis = input.edge_axis.clone();
    let top = *axis.last().ok_or("empty edge axis")?;
    let spacing = top - axis[axis.len() - 2];
    let reach = top + *behind.iter().max().unwrap_or(&0) as f64;
    while *axis.last().unwrap() < reach {
        let next = axis.last().unwrap() + spacing;
        axis.push(next);
    }
    let mut restricted = input.clone();
    restricted.edge_axis = axis.clone();
    let mut wide = restricted.clone();
    wide.extra_behind_ticks = behind.to_vec();
    let (base, _) = calibrate(
        &restricted,
        dataset_bytes,
        mark_dataset_bytes,
        estimate_bytes,
    )?;
    let (expanded, _) = calibrate(&wide, dataset_bytes, mark_dataset_bytes, estimate_bytes)?;
    let started = std::time::Instant::now();
    let a = base.program.compile()?.artifact.value;
    let b = expanded.program.compile()?.artifact.value;
    let released = {
        let (release, _) = calibrate(input, dataset_bytes, mark_dataset_bytes, estimate_bytes)?;
        release.program.compile()?.artifact.value.domain
    };
    let nodes = released.nodes()?;
    let (mut gain, mut loss, mut compared, mut refused) = (0f64, 0f64, 0usize, 0usize);
    let mut at = None;
    for slice in &a.slices {
        for n in &nodes {
            match (
                a.value(slice.time, n, &a.model_version),
                b.value(slice.time, n, &b.model_version),
            ) {
                (Ok(x), Ok(y)) if x.is_finite() && y.is_finite() => {
                    compared += 1;
                    if y - x > gain {
                        gain = y - x;
                        at = Some((slice.time, n.clone()));
                    }
                    loss = loss.max(x - y);
                }
                _ => refused += 1,
            }
        }
    }
    if compared == 0 {
        return Err("action restriction: no comparable node".into());
    }
    Ok(serde_json::json!({
        "term": "action_restriction",
        "bound_money": gain,
        "expansion": format!("posts also {behind:?} tick(s) behind the touch on each side, every order size"),
        "gain_money": gain,
        "gain_at": at.map(|(t, s)| serde_json::json!({"time": t, "mode": s.mode, "coordinates": s.coordinates})),
        "loss_money": loss,
        "nodes": nodes.len(),
        "solve_edge_axis": axis,
        "slices": a.slices.len(),
        "compared": compared,
        "not_comparable": refused,
        "solve_seconds": started.elapsed().as_secs_f64(),
        "calibration_version": report.calibration_version,
        "dataset_sha256": report.dataset_sha256,
        "mark_dataset_sha256": report.mark_dataset_sha256,
        "estimate_sha256": report.estimate_sha256,
        "input_sha256": report.input_sha256,
        "caveat": "only this expansion is measured; a richer action set may gain more",
    }))
}
fn sha256_hex(bytes: &[u8]) -> String {
    crate::passive_replay::sha256_hex(bytes)
}
/// The terminal close table from the estimate replay's book sweeps: for
/// every reachable inventory of k lots, the 95 % quantile of the sweep
/// cost per lot, then the total close cost E(k) = k·c(k) raised to its
/// convex majorant through E(0) = 0, `E(k) = max(k·q95(k), 2E(k−1) −
/// E(k−2), E(k−1))` (a larger sweep never costs less per lot on one book;
/// across samples the quantiles can cross and lose convexity); a convex E
/// with E(0) = 0 has a nondecreasing E(k)/k. Refused where the estimate did
/// not measure a size. A sweep the recorded depth did not cover is
/// accepted only when its rest was priced at the edge of a mark support
/// containing the release's (`close_support_ticks`): the worst price the
/// release is valid for, more conservative than the last level seen, and
/// it does not make the release fail on a thin moment; otherwise refused.
pub(crate) fn close_table(
    input: &TemplateInput,
    sampling: &crate::passive_replay::SamplingReport,
) -> Result<Vec<CloseCost>> {
    let mut table: Vec<CloseCost> = Vec::new();
    for lots in 1..=input.maximum_inventory_lots {
        let quantity = lot_quantity(&input.contract, lots);
        // The exit rule of the model (design 4.2, 7.1): a passive exit at
        // the touch, swept after the rest limit, where the estimate probed
        // it; its cost per lot is the conservative bound −(mean − z·se) of
        // its value against the mark (floored at 0), the taker fee on the
        // timed-out share only.
        let plan_lot = sampling_lot(sampling);
        if let Some(p) = sampling
            .exit_probe
            .iter()
            .find(|p| plan_lot.is_some_and(|l| same_quantity(p.lots * l, quantity)))
        {
            let (Some(mean), Some(se)) = (p.mean_value_ticks, p.value_se_ticks) else {
                return Err(format!(
                    "the passive exit probe of {quantity} has no samples"
                ));
            };
            let k = lots as f64;
            let total = |c: &CloseCost| c.lots as f64 * c.ticks_per_lot;
            let (e1, e2) = match table.len() {
                0 => (0.0, 0.0),
                1 => (total(&table[0]), 0.0),
                n => (total(&table[n - 1]), total(&table[n - 2])),
            };
            let cost = (-(mean - EXIT_Z * se)).max(0.0);
            let e = (k * cost).max(2.0 * e1 - e2).max(e1).max(0.0);
            table.push(CloseCost {
                lots,
                ticks_per_lot: e / k,
                taker_share: 1.0 - p.filled as f64 / p.samples.max(1) as f64,
            });
            continue;
        }
        let sweep = sampling
            .close_sweep
            .iter()
            .find(|c| same_quantity(c.quantity, quantity))
            .ok_or_else(|| {
                format!("the estimate has no close sweep of {quantity} (close_quantities)")
            })?;
        let tick = input.contract.units().tick as f64;
        let (low, high) = (
            input.support.minimum_official_mark as f64 / tick,
            input.support.maximum_official_mark as f64 / tick,
        );
        let edge_priced = sweep
            .support_ticks
            .is_some_and(|[l, h]| l <= low && h >= high);
        if sweep.uncovered > 0 && !edge_priced {
            return Err(format!(
                "the recorded depth did not cover {} of {} sweeps of {quantity}, and they were not priced at the mark support edge (close_support_ticks)",
                sweep.uncovered, sweep.samples
            ));
        }
        let (_, q95, _, _) = sweep
            .quantiles
            .ok_or_else(|| format!("no close sweep sample of {quantity}"))?;
        let k = lots as f64;
        let total = |c: &CloseCost| c.lots as f64 * c.ticks_per_lot;
        let (e1, e2) = match table.len() {
            0 => (0.0, 0.0),
            1 => (total(&table[0]), 0.0),
            n => (total(&table[n - 1]), total(&table[n - 2])),
        };
        let e = (k * q95).max(2.0 * e1 - e2).max(e1).max(0.0);
        table.push(CloseCost {
            lots,
            ticks_per_lot: e / k,
            taker_share: 1.0,
        });
    }
    Ok(table)
}
/// z of the passive exit's conservative bound (one-sided 95 %).
const EXIT_Z: f64 = 1.645;
/// The estimate's lot (base units per sampling lot), from its sweeps'
/// and probes' plan: `close_sweep` quantities are base units, probes are
/// in sampling lots; the ratio is the plan's `lot`.
fn sampling_lot(sampling: &crate::passive_replay::SamplingReport) -> Option<f64> {
    sampling.lot
}
/// Base quantity of `lots` contract lots.
fn lot_quantity(contract: &Contract, lots: i64) -> f64 {
    let units = contract.units();
    (lots * units.lot) as f64 / 10f64.powi(i32::from(units.quantity_decimals))
}
fn same_quantity(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}
/// The queue-position bound (coordinator ruling: Front/Back solves; design
/// 6.4 identifiability): `front` and `back` are releases of the same grid
/// calibrated on the Front and the Back queue estimates. Over every slice
/// both release and every node supported in both, the largest
/// |V_front − V_back| is the `belief_compression` bound of the queue
/// position (the execution hidden states are not in the model yet; their
/// factorization error is not in this bound). Nodes of the decision slice
/// (the last) whose released policies differ are unidentified.
pub fn compare_queue_bounds(
    front: &mm_core::contracts::ModelRelease,
    back: &mm_core::contracts::ModelRelease,
) -> Result<serde_json::Value> {
    let (f, b) = (&front.artifact.value, &back.artifact.value);
    if f.domain.axes != b.domain.axes
        || f.domain.modes != b.domain.modes
        || f.slices.len() != b.slices.len()
        || f.slices
            .iter()
            .zip(&b.slices)
            .any(|(x, y)| x.time != y.time)
    {
        return Err("the two releases are not of the same grid".into());
    }
    let (mut bound, mut at, mut compared) = (0.0_f64, None, 0usize);
    for (x, y) in f.slices.iter().zip(&b.slices) {
        for i in 0..x.value.len() {
            if x.supported[i] && y.supported[i] {
                let d = (x.value[i] - y.value[i]).abs();
                compared += 1;
                if d > bound {
                    bound = d;
                    at = Some((x.time, i));
                }
            }
        }
    }
    let (x, y) = (
        f.slices.last().ok_or("empty value")?,
        b.slices.last().ok_or("empty value")?,
    );
    let unidentified: Vec<usize> = (0..x.policy.len())
        .filter(|i| x.supported[*i] && y.supported[*i] && x.policy[*i] != y.policy[*i])
        .collect();
    Ok(serde_json::json!({
        "term": "belief_compression",
        "bound_money": bound,
        "compared": compared,
        "largest_at": at.map(|(t, i)| serde_json::json!({"time": t, "node": i})),
        "unidentified_nodes": unidentified,
        "decision_nodes": x.policy.len(),
        "description": "queue position: largest |V_front - V_back| over the released slices of two releases of one grid calibrated on the Front and Back queue estimates; nodes whose decision-slice policies differ are unidentified (no new risk online). The execution hidden states are not in the model yet: their factorization error is not in this bound."
    }))
}
/// The edge axis covering `coverage` of the training-part empty-side
/// edges (see [`TemplateInput::edge_coverage`]).
// NaN guard read as `!(in range)`; clippy 1.94 (the MSRV) folds it into
// one long negation.
#[allow(clippy::nonminimal_bool)]
fn edge_axis(
    edge: &EdgeCoverage,
    dataset: &Dataset,
    split: Option<f64>,
    step: f64,
) -> Result<Vec<f64>> {
    if !(edge.coverage > 0.0 && edge.coverage < 1.0) || !(3..=9).contains(&edge.points) {
        return Err("edge_coverage: coverage in (0, 1), 3 to 9 points".into());
    }
    let mut values: Vec<f64> = Vec::new();
    for feature in [BID_EDGE, ASK_EDGE] {
        for s in fitting::resample(&series(dataset, feature), step)? {
            values.extend(
                s.iter()
                    .filter(|(t, _)| split.is_none_or(|u| *t <= u))
                    .map(|(_, x)| *x),
            );
        }
    }
    if values.len() < 100 {
        return Err("too few edge samples for the edge axis".into());
    }
    values.sort_by(f64::total_cmp);
    let q = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
    let tail = (1.0 - edge.coverage) / 2.0;
    let (low, high) = (q(tail).floor(), q(1.0 - tail).ceil());
    if high <= low {
        return Err("degenerate edge range".into());
    }
    let n = edge.points - 1;
    Ok((0..=n)
        .map(|k| low + (high - low) * k as f64 / n as f64)
        .collect())
}
fn series(dataset: &Dataset, feature: usize) -> Vec<Vec<(f64, f64)>> {
    dataset
        .sequences
        .iter()
        .map(|s| {
            let mut v = Vec::new();
            if let Some(Some(x)) = s.initial_features.get(feature) {
                v.push((s.start, *x));
            }
            for r in &s.received {
                if let Some(Some(x)) = r.features.get(feature) {
                    v.push((r.end, *x));
                }
            }
            v
        })
        .collect()
}
/// Fits every number of the release on the data and builds the request
/// (`build-release` input). `dataset` was exported under the release's
/// own observation contract ([`features`]), `mark_dataset` from the same
/// recording with the one feature `MarkPrice`, and `estimate` is the
/// adverse selection estimate of the same span.
pub fn calibrate(
    input: &TemplateInput,
    dataset_bytes: &[u8],
    mark_dataset_bytes: &[u8],
    estimate_bytes: &[u8],
) -> Result<(ReleaseBuild, Report)> {
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    let marks: Dataset = serde_json::from_slice(mark_dataset_bytes).map_err(|e| e.to_string())?;
    let estimate: crate::passive_replay::Estimate =
        serde_json::from_slice(estimate_bytes).map_err(|e| e.to_string())?;
    let json = |v: &dyn erased::Json| v.json();
    if json(&dataset.spec.features) != json(&features_of(input))
        || json(&dataset.spec.observation) != json(&observation_of(input))
        || json(&dataset.spec.support) != json(&input.support)
        || json(&dataset.spec.batch_labels) != json(&Some(input.batch_labels.clone()))
        || dataset.spec.maximum_market_age_ns != input.maximum_market_age_ns
    {
        return Err("dataset was exported under another observation contract".into());
    }
    if json(&marks.spec.features) != json(&vec![Feature::MarkPrice])
        || marks.symbol != dataset.symbol
        || json(&marks.inputs) != json(&dataset.inputs)
    {
        return Err("mark dataset is not the MarkPrice export of the same recording".into());
    }
    if !(input.statistical_z.is_finite() && input.statistical_z > 0.0) {
        return Err("invalid statistical z".into());
    }
    let dataset_sha256 = sha256_hex(dataset_bytes);
    let mark_dataset_sha256 = sha256_hex(mark_dataset_bytes);
    let estimate_sha256 = sha256_hex(estimate_bytes);
    let input_sha256 = sha256_hex(&serde_json::to_vec(input).map_err(|e| e.to_string())?);
    let split = crate::release_calibration::split_time(&dataset, input.holdout_fraction)?;
    let step = input.sampling_seconds;
    if !(step.is_finite() && step > 0.0) {
        return Err("invalid sampling_seconds".into());
    }
    let fit_ou = |feature: usize| {
        fitting::fit_mean_reverting_sampled(
            &DiffusionRequest {
                series: series(&dataset, feature),
                holdout_fraction: input.holdout_fraction,
                split_time: split,
            },
            step,
        )
    };
    let empty_edge = [fit_ou(0)?, fit_ou(1)?];
    for (k, f) in empty_edge.iter().enumerate() {
        if f.status != fitting::FITTED {
            return Err(format!("no mean-reverting fit of edge {k}"));
        }
    }
    // The mark at the same time scale: increments of the sampled series.
    let mark_series = fitting::resample(&series(&marks, 0), step)?;
    let mark = fitting::fit_diffusion(&DiffusionRequest {
        series: mark_series.clone(),
        holdout_fraction: input.holdout_fraction,
        split_time: split,
    })?;
    if mark.status != fitting::FITTED {
        return Err("no mark diffusion fit".into());
    }
    // Train-part observed span of the mark (for the drift's standard error).
    let train_span: f64 = mark_series
        .iter()
        .flat_map(|s| s.windows(2))
        .filter(|w| split.is_none_or(|t| w[1].0 <= t))
        .map(|w| w[1].0 - w[0].0)
        .sum();
    let mark_drift_se = (mark.variance / train_span).sqrt();
    let mark_drift_bound = mark.drift.abs() + 2.0 * mark_drift_se;
    let sampling = &estimate.sampling;
    let plan = &estimate.plan.sampling;
    let law = |side: i8, k: usize, extra: Option<f64>| -> Result<FillLaw> {
        let join_rate = crate::passive_replay::fill_intensity_of(sampling, side, 0, extra)
            .filter(|r| *r > 0.0)
            .ok_or("the estimate has no filled join orders of a size on a side")?;
        let behind_rate = crate::passive_replay::fill_intensity_of(sampling, side, -1, extra);
        let decay = match behind_rate {
            Some(b) if b > 0.0 && b < join_rate => (join_rate / b).ln(),
            _ => 0.0,
        };
        let key = match extra {
            None => format!("{side}:0"),
            Some(lots) => format!("{side}:0@{lots}"),
        };
        Ok(FillLaw {
            join_rate,
            join_fills: *sampling.fills.get(&key).unwrap_or(&0),
            behind_rate,
            decay_per_tick: decay,
            join_edge: empty_edge[k].theta,
        })
    };
    // Each template size takes the replayed orders of the same quantity; a
    // single-size release on an estimate of another size takes the
    // estimate's own orders and says so (`size_matched`).
    let mut fill = Vec::new();
    for &lots in &input.order_lots {
        let quantity = lot_quantity(&input.contract, lots);
        let extra = if same_quantity(plan.order_lots * plan.lot, quantity) {
            Some(None)
        } else {
            plan.extra_order_lots
                .iter()
                .find(|l| same_quantity(**l * plan.lot, quantity))
                .map(|l| Some(*l))
        };
        let (extra, size_matched) = match extra {
            Some(extra) => (extra, true),
            None if input.order_lots.len() == 1 => (None, false),
            None => {
                return Err(format!(
                    "the estimate replayed no orders of {quantity} (extra_order_lots)"
                ));
            }
        };
        fill.push(SizeFill {
            lots,
            laws: [law(1, 0, extra)?, law(-1, 1, extra)?],
            size_matched,
        });
    }
    let close_ticks = close_table(input, sampling)?;
    let fitted = Fitted {
        empty_edge,
        mark,
        mark_drift_se,
        mark_drift_bound,
        fill,
        close_ticks,
    };
    let mut input = input.clone();
    if let Some(edge) = &input.edge_coverage {
        input.edge_axis = edge_axis(edge, &dataset, split, step)?;
    }
    // Feature axes start after the posterior prefix.
    let offset = match &input.execution {
        Some(e) => {
            let modes = Catalog {
                sides: SIDES.to_vec(),
                order_lots: input.order_lots.clone(),
                minimum_inventory_lots: -input.maximum_inventory_lots,
                maximum_inventory_lots: input.maximum_inventory_lots,
            }
            .modes(input.contract.units().lot)?;
            execution_lift::hidden_states(&e.lift_input(&input)?, &modes)? - 1
        }
        None => 0,
    };
    let mut caveats = vec![
        "fitted on a replayed public recording; not verified against a live venue".to_string(),
        "fill intensities are replayed hypothetical orders: an upper bound of a real order's (no own queue position, no impact)".into(),
        "own-order transitions other than fills keep the declared prior rate: public data has none (audit D2)".into(),
        "the edge of a side without an order is fitted as a diffusion; it moves by jumps when the mark (1 s) or the touch changes".into(),
    ];
    if let Some(e) = &input.execution {
        let priors = [
            &e.delays.place_effective,
            &e.delays.cancel_effective,
            &e.delays.notification,
        ]
        .iter()
        .any(|d| matches!(d.source, execution_lift::LawSource::ConservativePrior { .. }));
        if priors {
            // A prior is not evidence (execution_lift::LawSource): the
            // structural term stays unknown, the gate admits no new risk.
            input.errors.structural = Estimate::Unknown {
                unknown: "execution hidden states use prior delay laws (no own-order data): the misspecification of the latent chain is unknown".into(),
            };
        }
        caveats.push(format!(
            "execution hidden states: one queue class (Front/Back bounds are separate solves), delays {}; untracked sides {:?} (collapsed chain, its error is not in belief_compression)",
            if e.exponential_delays { "reduced to the exponential of their mean" } else { "as two-moment Coxian phases" },
            e.untracked_sides
        ));
    }
    let fewest = fitted
        .fill
        .iter()
        .flat_map(|f| f.laws.iter())
        .map(|f| f.join_fills)
        .min()
        .unwrap_or(0)
        .max(1);
    input.errors.statistical = Estimate::Perturbation {
        perturbation: Perturbation {
            z: input.statistical_z,
            fill_rate_relative_se: 1.0 / (fewest as f64).sqrt(),
            drift_mean_se_ticks: vec![
                (offset + BID_EDGE, fitted.empty_edge[0].theta_se),
                (offset + ASK_EDGE, fitted.empty_edge[1].theta_se),
            ],
            evidence_sha256: dataset_sha256.clone(),
            description: format!(
                "fill intensity relative se 1/sqrt({fewest}) (Poisson, the side with fewer \
                 replayed join fills, estimate {estimate_sha256}); empty-edge means' least-squares \
                 standard errors (dataset); mark variance and fill decay not perturbed"
            ),
        },
    };
    input.errors.event_tail = Estimate::Computed {
        computed: ComputedTerm::HorizonDoubling,
    };
    let Built {
        mut build,
        targets,
        caveats: lift_caveats,
    } = program(&input, &fitted)?;
    caveats.extend(lift_caveats);
    let plan = crate::release_calibration::AdverseSelectionPlan {
        resets: targets,
        horizon_s: input.adverse_selection_horizon_s,
    };
    let (adverse, applied) =
        crate::release_calibration::adverse_selection_resets(&plan, estimate_bytes)?;
    let adverse: AdverseSelection = adverse;
    build.program.adverse_selection = Some(adverse);
    build.prior_evidence_hash = dataset_sha256.clone();
    let calibration_version = format!(
        "edge-v1:dataset={}:mark={}:as={}:input={}",
        &dataset_sha256[..16],
        &mark_dataset_sha256[..16],
        &estimate_sha256[..16],
        &input_sha256[..16]
    );
    build.program.calibration_version = calibration_version.clone();
    let report = Report {
        dataset_sha256,
        mark_dataset_sha256,
        estimate_sha256,
        input_sha256,
        calibration_version,
        split_time: split,
        modes: build.program.modes.len(),
        fitted,
        adverse_selection: applied,
        caveats,
    };
    Ok((build, report))
}
mod erased {
    pub trait Json {
        fn json(&self) -> serde_json::Value;
    }
    impl<T: serde::Serialize> Json for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A Binance-like contract with a test-only fee schedule (maker 0,
    /// taker 4 bp) and post-only/cancel capabilities.
    pub(crate) fn contract() -> Contract {
        let service: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let mut contract: Contract =
            serde_json::from_value(service["core"]["contract"].clone()).unwrap();
        contract.capabilities.post_only = true;
        contract.capabilities.cancel = true;
        contract.fee_schedule = Some(
            serde_json::from_value(serde_json::json!({
                "venue": "binance", "instrument": contract.identity.instrument,
                "account": contract.identity.account, "source": "test-only",
                "version": 1, "effective_ms": 1, "expires_ms": null,
                "maker_fee_millibp": 0, "taker_fee_millibp": 4000,
                "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
            }))
            .unwrap(),
        );
        contract
    }
    /// Synthetic fitted numbers (not from any data).
    pub(crate) fn fitted(join_rate: f64) -> Fitted {
        let ou = |theta: f64| MeanRevertingFit {
            status: fitting::FITTED.into(),
            kappa: 2.0,
            theta,
            variance: 0.5,
            kappa_se: 0.1,
            theta_se: 0.05,
            train_increments: 100,
            holdout_increments: 50,
            holdout_coverage_1sd: None,
            holdout_coverage_2sd: None,
            holdout_zero_share: None,
            train_quantiles: Some((0.0, 0.5, 1.5)),
        };
        let law = |theta| FillLaw {
            join_rate,
            join_fills: 100,
            behind_rate: Some(join_rate / 3.0),
            decay_per_tick: 3f64.ln(),
            join_edge: theta,
        };
        Fitted {
            empty_edge: [ou(0.5), ou(0.5)],
            mark: DiffusionFit {
                status: fitting::FITTED.into(),
                drift: 0.0,
                variance: 0.3,
                train_increments: 100,
                holdout_increments: 50,
                train_log_likelihood: 0.0,
                holdout_log_likelihood: None,
                holdout_coverage_1sd: None,
                holdout_coverage_2sd: None,
                holdout_zero_share: None,
            },
            mark_drift_se: 0.01,
            mark_drift_bound: 0.02,
            fill: (1..=4)
                .map(|lots| SizeFill {
                    lots,
                    laws: [law(join_rate), law(join_rate)],
                    size_matched: true,
                })
                .collect(),
            close_ticks: (1..=4)
                .map(|lots| CloseCost {
                    lots,
                    ticks_per_lot: 1.5,
                    taker_share: 1.0,
                })
                .collect(),
        }
    }
    /// Test-only template input: tiny grid, short horizon, `order_lots`
    /// per order, declared test-only bounds for the three terms public data
    /// cannot estimate.
    pub(crate) fn input(order_lots: i64) -> TemplateInput {
        let contract = contract();
        let tick = contract.units().tick;
        let bound = |d: &str| serde_json::json!({"money": 1e-9, "evidence_sha256": "e".repeat(64), "description": d});
        serde_json::from_value(serde_json::json!({
            "contract": contract,
            "order_lots": [order_lots],
            "maximum_inventory_lots": order_lots,
            "market_batch_rate": 2.0, "private_batch_rate": 1.0,
            "own_transition_prior_rate": 2.0,
            "partial_fill_share": if order_lots > 1 { 0.3 } else { 0.0 },
            "edge_axis": [-2.0, 1.0, 4.0],
            "numerical": {"start": 0.0, "end": 0.4, "time_step": 0.1, "maximum_steps": 100000,
                "maximum_actions": 10, "maximum_branches": 1000000, "cfl": 0.5},
            "maximum_nodes": 200000, "expires_ns": 1u64 << 62, "maximum_review_seconds": 0.1,
            "support": {"minimum_spread_ticks": 1, "maximum_spread_ticks": 100,
                "maximum_order_lots": order_lots, "maximum_inventory_lots": order_lots,
                "minimum_reference": 100 * tick, "maximum_reference": 300 * tick,
                "minimum_official_mark": 100 * tick, "maximum_official_mark": 300 * tick,
                "max_step_seconds": 0.05, "max_steps": 100000, "tolerance": 1e-6,
                "maximum_money_projection_error": 1e-9},
            "batch_labels": {"book_delta": "market", "fill": "private"},
            "maximum_market_age_ns": 3_000_000_000u64,
            "errors": {"maximum_nodes": 4000000,
                "action_restriction": bound("test-only"),
                "belief_compression": bound("test-only"),
                "statistical": bound("test-only"),
                "structural": bound("test-only"),
                "event_tail": {"computed": "horizon_doubling"},
                // Test-only: a session of 1000 reviews (100 s at 0.1 s).
                "residual_reviews": 1000},
            "initial_coordinates": [0.5, 0.5, 1.0],
            "holdout_fraction": 0.3,
            "statistical_z": 2.0,
            "sampling_seconds": 1.0,
            "recovery": {"warmup_ns": 1_000_000_000u64, "maximum_rewarms": 10, "cancel_ttl_ns": 2_000_000_000u64}
        }))
        .unwrap()
    }
    /// A test-only adverse selection of `bp` on every fill label.
    pub(crate) fn with_adverse(mut built: Built, bp: f64) -> ReleaseBuild {
        built.build.program.adverse_selection = Some(AdverseSelection {
            estimate_sha256: "a".repeat(64),
            resets: built
                .targets
                .iter()
                .map(|t| mm_core::joint::compile::AdverseSelectionReset {
                    mode: t.mode,
                    flow: t.flow.clone(),
                    label: t.label.clone(),
                    side: t.side,
                    displacement_bp: bp,
                })
                .collect(),
        });
        built.build
    }

    // The two-sided edge release builds: post and cancel templates on both
    // sides, fills booked at the order's edge, adverse selection on every
    // fill, a nonzero truncation error from the moving edge taper, and the
    // structural provenance check passes (synthetic numbers; says nothing
    // about profit; not verified against a venue).
    #[test]
    fn the_two_sided_edge_template_builds_a_release() {
        let built = program(&input(1), &fitted(0.5)).unwrap();
        let ids: std::collections::BTreeSet<_> = built
            .build
            .program
            .execution
            .as_ref()
            .unwrap()
            .templates
            .iter()
            .map(|t| t.action_id.clone())
            .collect();
        for id in ["post_bid", "post_ask", "cancel_bid", "cancel_ask"] {
            assert!(ids.contains(id), "{id}");
        }
        // Without adverse selection the release is refused.
        assert!(built.build.clone().build().is_err());
        let release = with_adverse(built, -1.0).build().unwrap();
        let error = &release.artifact.value.error;
        let truncation = error.state_truncation.as_ref().unwrap();
        assert!(truncation.money > 0.0, "{truncation:?}");
        assert!(error.event_tail.as_ref().unwrap().money > 0.0);
        release.validate().unwrap();
        // Only the decision window is released.
        let slices = &release.artifact.value.slices;
        assert_eq!(slices.last().unwrap().time, 0.0);
        assert!(slices.first().unwrap().time >= 0.1 && slices.first().unwrap().time < 0.2);
        // The rebuild from the release's own program gives the same artifact.
        release.verify_rebuild().unwrap();
    }

    /// Test-only execution input: exponential delays of 50 ms, the ask
    /// side untracked (3 hidden states).
    pub(crate) fn execution() -> ExecutionInput {
        let law = DelayLaw {
            hazard: mm_core::joint::latency::Hazard {
                knots: vec![0.0],
                log_rates: vec![20f64.ln()],
                coefficients: vec![],
            },
            features: vec![],
            source: execution_lift::LawSource::ConservativePrior {
                description: "test-only".into(),
            },
        };
        ExecutionInput {
            delays: DelayLaws {
                place_effective: law.clone(),
                cancel_effective: law.clone(),
                notification: law,
            },
            exponential_delays: true,
            post_reject_probability: 0.01,
            untracked_sides: vec![-1],
        }
    }

    // The execution hidden states in the release (execution_lift): the
    // posterior prefix comes first and moves every feature axis, a resting
    // bid's fill is first unnotified (a hidden step into the filled latent)
    // and booked at its notification, and the terminal of that latent
    // closes the physical inventory, as the flat mode holding that lot
    // (synthetic numbers).
    #[test]
    fn execution_hidden_states_enter_the_release() {
        let mut input = input(1);
        input.execution = Some(execution());
        let built = program(&input, &fitted(0.5)).unwrap();
        let p = &built.build.program;
        assert_eq!(p.hidden_states, 3);
        assert_eq!(p.domain.simplex_prefix, 2);
        assert_eq!(p.domain.axes.len(), 5);
        assert_eq!(built.build.initial.coordinates, vec![1.0, 0.0, 0.5, 0.5, 1.0]);
        let modes = p
            .execution
            .as_ref()
            .unwrap()
            .catalog
            .as_ref()
            .unwrap()
            .modes(p.contract.as_ref().unwrap().units().lot)
            .unwrap();
        let resting = modes
            .iter()
            .position(|m| {
                m.inventory_lots == 0
                    && m.sides
                        == [
                            (
                                1,
                                SideState::Order {
                                    total_lots: 1,
                                    filled_lots: 0,
                                    pending: OrderPending::Resting,
                                },
                            ),
                            (-1, SideState::Empty),
                        ]
            })
            .unwrap();
        let unbooked = &p.edge_accounting.as_ref().unwrap().unbooked_lots[resting];
        let filled = unbooked.iter().position(|u| *u == 1).unwrap();
        let queued = 1 - filled;
        let flow = &p.modes[resting].flows[0];
        assert!(flow.hidden_rates[queued][filled].nonlinear.len() == 1);
        assert!(
            p.edge_wealth
                .iter()
                .any(|a| a.mode == resting && a.paths.iter().all(|x| x.source == filled))
        );
        let release = with_adverse(built, -1.0);
        let model = release.program.model().unwrap();
        model.validate().unwrap();
        // The unnotified fill's terminal is the close of the filled lot,
        // as in the flat-sided mode that holds it.
        let long = modes
            .iter()
            .position(|m| {
                m.inventory_lots == 1 && m.sides == [(1, SideState::Empty), (-1, SideState::Empty)]
            })
            .unwrap();
        let t = &model.modes[resting].terminal;
        let held = model.modes[long].terminal[0].intercept;
        assert!((t[filled].intercept - held).abs() < 1e-15, "{t:?} {held}");
        assert!((t[filled].intercept - t[queued].intercept).abs() > 1e-9, "{t:?}");
        let release = release.build().unwrap();
        release.validate().unwrap();
    }

    // The terminal is the swept close against the mark: an inventory of k
    // lots ends at −k · tick_lot · (c(k) + taker · maximum mark), c from
    // the close table, and the table from the recorded sweeps is the 95 %
    // quantile made nondecreasing; a size not measured or not covered by
    // the depth is refused (no linear default).
    #[test]
    fn the_terminal_is_the_recorded_sweep_close_table() {
        use crate::passive_replay::{CloseSweep, SamplingReport};
        let terminals = |cost: f64| -> Vec<f64> {
            let mut f = fitted(0.5);
            for c in &mut f.close_ticks {
                c.ticks_per_lot = cost;
            }
            let mut built = with_adverse(program(&input(2), &f).unwrap(), -1.0);
            // The close table alone: no fill before the closing cancel's
            // confirmation (that term is tested in release_calibration).
            built
                .program
                .edge_accounting
                .as_mut()
                .unwrap()
                .pending
                .fill_rate_per_second = 0.0;
            let model = built.program.model().unwrap();
            model
                .modes
                .iter()
                .map(|m| m.terminal[0].intercept)
                .collect()
        };
        let (a, b) = (terminals(1.0), terminals(3.0));
        let contract = contract();
        let tick_lot = contract
            .notional(contract.units().tick, contract.units().lot)
            .unwrap() as f64
            / 10f64.powi(i32::from(contract.money_decimals));
        let mut seen = 0;
        for (x, y) in a.iter().zip(&b) {
            // |q| lots of inventory: the cost difference is |q| · tick_lot · 2.
            let d = x - y;
            assert!(
                [0.0, 2.0, 4.0]
                    .iter()
                    .any(|k| (d - k * tick_lot).abs() < 1e-9 * tick_lot),
                "{d}"
            );
            seen += usize::from(d.abs() > 1e-12);
        }
        assert!(seen > 0);
        let sweep = |lots: i64, q95: f64, uncovered: u64| CloseSweep {
            quantity: lot_quantity(&contract, lots),
            samples: 10,
            uncovered,
            quantiles: Some((q95 / 2.0, q95, q95, q95)),
            ..Default::default()
        };
        let mut input = input(1);
        input.maximum_inventory_lots = 2;
        let mut sampling = SamplingReport {
            close_sweep: vec![sweep(1, 2.0, 0), sweep(2, 1.5, 0)],
            ..Default::default()
        };
        let table = close_table(&input, &sampling).unwrap();
        assert_eq!(
            table,
            vec![
                CloseCost {
                    lots: 1,
                    ticks_per_lot: 2.0,
                    taker_share: 1.0
                },
                CloseCost {
                    lots: 2,
                    ticks_per_lot: 2.0,
                    taker_share: 1.0
                }
            ]
        );
        sampling.close_sweep[1].uncovered = 1;
        assert!(close_table(&input, &sampling).is_err());
        sampling.close_sweep.pop();
        assert!(close_table(&input, &sampling).is_err());
    }
}
