//! Legal reference actions, inventory-policy rows and published-action
//! execution. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::{FillMoments, Life};
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items, reserve_solver_buffers, solver_resource_exhausted};
use super::kernel::{self, KernelInput};
use super::market::Touch;
use super::model::Model;
use super::reward::ValueVector;
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
    /// Official Mark ticks the valuation prices (`State::valuation_mark_ticks`).
    pub mark_domain_ticks: Interval,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub(crate) venue_passive_touch_atoms: Option<(i64, i64)>,
    pub(crate) venue_quote_bounds_atoms: Option<[i128; 2]>,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    /// Every command identity that still owns an order, including waiting commands.
    pub(crate) unresolved_order_ids: std::collections::BTreeSet<u64>,
    pub(crate) reachable_inventory_lots: [i64; 2],
    pub(crate) own_price_bounds: Vec<(i8, i64)>,
    /// Reports or commands whose quantity cannot yet be allocated to an order.
    pub(crate) unallocated_execution: bool,
    /// Additional Post capacity before checking price-specific rules.
    /// None excludes the direction by mandate. Some(0) still permits Amend.
    pub bid_lots: Option<i64>,
    pub ask_lots: Option<i64>,
    pub amend_allowed: bool,
    pub cancel_allowed: bool,
    pub money_per_lot_tick: f64,
    pub capital_money: f64,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Next official Funding settlement on the decision clock.
    pub funding_review_limit_ns: u64,
    pub seconds_to_expiry: f64,
    pub next_order_id: u64,
    pub next_command_id: u64,
}

impl ControlInputs<'_> {
    /// Prove from the current order and venue constraints that Keep is the
    /// only ordinary action. Pending or ambiguous obligations need reconciliation.
    pub(crate) fn only_wait_is_admissible(&self) -> Result<bool> {
        if self.unallocated_execution || !self.unresolved_order_ids.is_empty()
        {
            return Ok(false);
        }
        let mut occupied = [false; 2];
        for order in self.orders.iter().filter(|order| order.remaining_lots > 0) {
            if !order.resting || order.command_pending || order.reduce_only || !matches!(order.side, -1 | 1) {
                return Ok(false);
            }
            if std::mem::replace(&mut occupied[usize::from(order.side < 0)], true) {
                return Ok(false);
            }
        }
        if occupied == [false; 2] && !self.own_price_bounds.is_empty() {
            return Ok(false);
        }
        if self.request_headroom == 0 {
            return Ok(true);
        }
        let can_amend = self.amend_allowed && occupied.into_iter().zip([self.bid_lots, self.ask_lots])
            .any(|(present, capacity)| present && capacity.is_some());
        if (occupied.contains(&true) && self.cancel_allowed) || can_amend {
            return Ok(false);
        }
        if occupied == [true; 2] || !self.contract.capabilities.post_only {
            return Ok(true);
        }
        let limits = &self.contract.limits;
        let minimum = if limits.max_price > 0 {
            self.contract.minimum_post_lots(limits.max_price)?
        } else {
            1 + (limits.min_quantity.max(1) - 1) / self.lot_atoms
        };
        Ok(occupied.into_iter().zip([self.bid_lots, self.ask_lots])
            .all(|(present, room)| present || room.is_none_or(|capacity| capacity < minimum)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Keep,
    Cancel {
        order_id: u64,
    },
    Post {
        side: i8,
        price_ticks: i64,
        lots: i64,
    },
    Amend {
        order_id: u64,
        price_ticks: i64,
        total_lots: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub label: String,
    pub kind: CandidateKind,
    pub plan: Plan,
    pub risk_increasing: bool,
    pub requests: u32,
}

/// The frozen side of one decision's fill forecast (final design §12): the
/// order the forecast is about, the same forecast under the base law (the
/// public laws without the private calibration: removal odds 1 and no
/// fill-conditional price residual; the command laws have no other base
/// law and are the same in both), the expected price change carried by the
/// filled lots under each, and the scalars the label is measured against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForecastLabel {
    /// The resting order the forecast is about; None for a new Post, whose
    /// identity is in the decision's plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub order_id: Option<u64>,
    pub side: i8,
    pub price_ticks: i64,
    /// Q: the lots the forecast's order can fill.
    pub lots: i64,
    pub base: FillMoments,
    /// E[Σ_k ΔM̃ · 1{lot k filled}] over the step, ticks × lots: under the
    /// released law (with the private residual) and under the base law.
    pub lot_change_ticks: f64,
    pub base_lot_change_ticks: f64,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`), ticks: the
    /// coordinate of the price changes above.
    pub reference_ticks: f64,
    /// The signed Maker fee per filled lot the valuation charged, money.
    pub fee_money_per_lot: f64,
    /// The other side's order resting through the same step, when there is
    /// one (final design §12: both sides' fills share one probability mass).
    #[serde(deserialize_with = "Option::deserialize")]
    pub other_side: Option<OtherSideForecast>,
}

/// The opposite side of a two-sided step: its point fill probability and
/// fill lots, and the joint P(F_b > 0, F_a > 0) and E[F_bF_a]. A live row
/// is one aggregate trade with one aggressor, which reaches at most one
/// side, so both are zero on every row and in the step: the joint the
/// valuation uses, frozen so its Fréchet bounds can be checked against the
/// marginals and the realized fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherSideForecast {
    pub order_id: u64,
    pub probability: f64,
    pub lots: f64,
    pub joint_probability: f64,
    pub joint_lots: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub candidate: Candidate,
    /// Paired vector advantage for Keep and the selected economic action, or
    /// when a joint outstanding-execution bound requires vector scoring.
    pub value: Option<ValueVector>,
    /// Economic advantage of the candidate over the baseline.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// What the decision froze beside that forecast for its matured label
    /// (final design §12, #409 M4).
    #[serde(deserialize_with = "Option::deserialize")]
    pub forecast_label: Option<ForecastLabel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep) when no candidate has a positive estimate.
    Baseline,
    /// The index into `Decision::evaluated`.
    Candidate(usize),
    /// The ranking against the baseline is not resolved by the enclosures.
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DesiredQuote {
    key: OrderKey,
    side: i8,
    price_ticks: i64,
    remaining_lots: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredState {
    orders: Vec<DesiredQuote>,
    reachable_inventory_lots: [i64; 2],
}

impl DesiredState {
    fn at_cut(inputs: &ControlInputs<'_>) -> Self {
        let mut orders: Vec<_> = inputs.orders.iter().filter(|order| order.remaining_lots > 0)
            .map(|order| DesiredQuote {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
            }).collect();
        orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Self { orders, reachable_inventory_lots: inputs.reachable_inventory_lots }
    }

    fn propose(&self, inputs: &ControlInputs<'_>, candidate: &Candidate) -> Result<Self> {
        let mut target = self.clone();
        let (quote, extra) = match candidate.kind {
            CandidateKind::Keep => return Ok(target),
            CandidateKind::Cancel { order_id } => {
                let index = self.working_order_index(inputs, order_id)?;
                target.orders.remove(index);
                // The old order remains executable until cancellation is confirmed.
                return Ok(target);
            }
            CandidateKind::Post { side, price_ticks, lots } => {
                let [Command { action: Action::Post { key, .. }, .. }] = candidate.plan.commands.as_slice() else {
                    return Err("post target lacks a reserved order identity".into());
                };
                if self.orders.iter().any(|order| order.key.id == key.id) {
                    return Err("post target reuses a working order identity".into());
                }
                (DesiredQuote { key: key.clone(), side, price_ticks, remaining_lots: lots }, lots)
            }
            CandidateKind::Amend { order_id, price_ticks, total_lots } => {
                let index = self.working_order_index(inputs, order_id)?;
                let previous = target.orders.remove(index);
                let filled = inputs.orders.iter().find(|order| order.order_id == order_id
                    && order.generation == previous.key.generation)
                    .ok_or("missing amendment working order")?.filled_lots;
                let remaining_lots = total_lots.checked_sub(filled).ok_or("amendment quantity overflow")?;
                let extra = remaining_lots.saturating_sub(previous.remaining_lots).max(0);
                let generation = previous.key.generation.checked_add(1).ok_or("order generation overflow")?;
                (DesiredQuote {
                    key: OrderKey { id: order_id, generation },
                    side: previous.side, price_ticks, remaining_lots,
                }, extra)
            }
        };
        if !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.remaining_lots <= 0 {
            return Err("invalid desired quote".into());
        }
        let side = usize::from(quote.side > 0);
        target.reachable_inventory_lots[side] = target.reachable_inventory_lots[side]
            .checked_add(i64::from(quote.side) * extra).ok_or("desired exposure overflow")?;
        if target.orders.iter().any(|other| other.side == quote.side)
            || target.orders.len() >= 2
        {
            return Err("ordinary target exceeds one quote per side".into());
        }
        target.orders.push(quote);
        target.orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Ok(target)
    }

    fn working_order_index(&self, inputs: &ControlInputs<'_>, order_id: u64) -> Result<usize> {
        if inputs.unresolved_order_ids.contains(&order_id) {
            return Err("target order has an unresolved command".into());
        }
        let old = inputs.orders.iter().find(|order| order.order_id == order_id && order.resting
            && !order.command_pending && order.remaining_lots > 0)
            .ok_or("target has no confirmed working order")?;
        self.orders.iter().position(|quote| quote.key.id == order_id && quote.key.generation == old.generation)
            .ok_or_else(|| "target has no matching working order generation".into())
    }

    fn plan_from(&self, working: &Self, inputs: &ControlInputs<'_>, command_id: u64) -> Result<Plan> {
        let mut removed = working.orders.iter().filter(|quote| !self.orders.contains(quote));
        let mut added = self.orders.iter().filter(|quote| !working.orders.contains(quote));
        let (old, new) = (removed.next(), added.next());
        if removed.next().is_some() || added.next().is_some() {
            return Err("desired order set has no evaluated single-command transition".into());
        }
        let action = match (old, new) {
            (None, None) => return Ok(Plan::default()),
            (None, Some(quote)) => Action::Post {
                key: quote.key.clone(),
                side: quote.side,
                price: quote.price_ticks,
                lots: quote.remaining_lots,
            },
            (Some(quote), None) => Action::Cancel { key: quote.key.clone() },
            (Some(old), Some(new)) if old.key.id == new.key.id && old.side == new.side => {
                let working_order = inputs.orders.iter()
                    .find(|order| order.order_id == old.key.id && order.generation == old.key.generation)
                    .ok_or("desired amendment has no working order generation")?;
                Action::Amend {
                    key: old.key.clone(),
                    new_generation: new.key.generation,
                    price: new.price_ticks,
                    total_lots: new.remaining_lots.checked_add(working_order.filled_lots)
                        .ok_or("desired amendment total overflow")?,
                }
            }
            _ => return Err("desired replacement lacks an evaluated command sequence".into()),
        };
        let plan = Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action }] };
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EconomicQualification {
    NotApplicable,
    PositiveEstimatedAdvantage,
    /// Historical, read only: decisions journaled on 2026-12-03 between
    /// PR #609 and PR #619 carry it (a side quoted without a positive
    /// advantage, a departure from K7 since withdrawn). Kept so the
    /// authoritative WAL and checkpoints of that night still replay; no
    /// code produces it and `economic_admission_matches` never admits it.
    QuotePresence,
    PositiveReferenceApproximation,
    PositiveMarginalAdvantage,
    PositiveLocalImprovement,
    CertifiedRanking,
    /// A Cancel of a resting order whose queue has no law at this cut (no
    /// queue belief, or a position beyond the continuation the cut could
    /// solve): its Keep cannot be valued, so no advantage is claimed for or
    /// against it. The order's obligation stays real until the venue
    /// confirms the cancel; the legal protection is to cancel it, and the
    /// side is valued again from an identifiable entry afterwards (final
    /// design §7: model missing is not no advantage). Risk-reducing only.
    QueueLawMissing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub evaluated_count: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub omission_count: Option<usize>,
    pub baseline: usize,
    pub choice: Choice,
    /// The economically selected resting inventory obligations, before venue execution.
    #[serde(deserialize_with = "Option::deserialize")]
    pub desired_state: Option<DesiredState>,
    /// When the step is reviewed at the latest (ns).
    pub review_ns: u64,
    /// Candidates generated but not evaluated, with the reason.
    pub omissions: Vec<(String, String)>,
    pub horizon_seconds: f64,
    pub economic_qualification: EconomicQualification,
    /// Scheduling signal from inventory sensitivity or a possible ranking change.
    pub continuation_affects_choice: bool,
    /// Selected versus baseline, or the general bound when no command is selected.
    /// Holds with fixed short-term kernels, using a matching frozen comparison
    /// or a replacement inside the common reference envelope.
    #[serde(deserialize_with = "Option::deserialize")]
    pub continuation_replacement_error_per_second: Option<f64>,
    /// Coverage of the live price × quantity scan (#407 K7).
    #[serde(deserialize_with = "Option::deserialize")]
    pub live_scan: Option<LiveScanCoverage>,
    /// The winner's advantage over the baseline and the bound on its
    /// computation error (`AdvantageBound`); None without a command.
    #[serde(deserialize_with = "Option::deserialize")]
    pub advantage: Option<AdvantageBound>,
    /// Set only by a revaluation of a frozen decision
    /// (`State::revalue_decision`, #409 M4): [Q(baseline), Q(action)] at
    /// its cut, money. Never recorded.
    #[serde(skip)]
    pub revaluation: Option<[f64; 2]>,
}

/// A live winner's action difference (R3 §11): its point advantage Â over
/// the baseline and ε, the bound on every computation error of that
/// difference (R3 §7: integration, tail truncation, interpolation, the
/// solve and the model's representation). It was chosen because Â − ε > 0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvantageBound {
    pub advantage: f64,
    pub error: f64,
}
impl Decision {
    pub fn candidate_count(&self) -> usize {
        self.evaluated_count.unwrap_or(self.evaluated.len())
    }

    pub fn omitted_count(&self) -> usize {
        self.omission_count.unwrap_or(self.omissions.len())
    }

    pub(crate) fn retain_execution_evidence(&mut self) {
        // The selected candidate owns the risk authorization and command
        // forecast. Counts feed telemetry.
        if self.evaluated.len() > 2 && self.baseline == 0 {
            self.evaluated_count = Some(self.evaluated.len());
            if let Choice::Candidate(index) = self.choice && index > 0 {
                self.evaluated.swap(1, index);
                self.choice = Choice::Candidate(1);
                self.evaluated.truncate(2);
            } else {
                self.evaluated.truncate(1);
            }
        }
        if self.omissions.len() > 4 {
            self.omission_count = Some(self.omissions.len());
            self.omissions.truncate(4);
        }
    }

    pub fn requests_learner_refresh(&self) -> bool {
        self.continuation_affects_choice
    }

    pub fn chosen(&self) -> Option<&Evaluated> {
        match self.choice {
            Choice::Candidate(index) => self.evaluated.get(index),
            _ => None,
        }
    }

    /// An economic command is admitted only with the positive point
    /// advantage over Keep/Wait that the live decision computed at its own
    /// cut (#407 K7): `Q(a) − Q(Keep/Wait) > 0` with the published values.
    /// A protective Cancel of an order without a queue law
    /// (`EconomicQualification::QueueLawMissing`).
    pub(crate) fn protective_cancel_matches(&self, chosen: &Evaluated) -> bool {
        self.economic_qualification == EconomicQualification::QueueLawMissing
            && matches!(chosen.candidate.kind, CandidateKind::Cancel { .. })
            && !chosen.candidate.risk_increasing
            && chosen.score == Interval::point(0.0)
    }

    pub(crate) fn economic_admission_matches(&self, chosen: &Evaluated) -> bool {
        let score = chosen.score;
        // The live advantage is a point: both ends of `score`.
        score.validate().is_ok() && score.lower == score.upper && score.lower > 0.0
            && self.economic_qualification == EconomicQualification::PositiveEstimatedAdvantage
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self.chosen().ok_or("execution plan requires a chosen candidate")?;
        let [command] = chosen.candidate.plan.commands.as_slice() else {
            return Err("selected economic transition must have one evaluated command".into());
        };
        let desired = self.desired_state.as_ref().ok_or("economic decision lacks its desired state")?;
        let working = DesiredState::at_cut(inputs);
        if working.propose(inputs, &chosen.candidate)? != *desired {
            return Err("desired order set or exposure changed after valuation".into());
        }
        let plan = desired.plan_from(&working, inputs, command.id)?;
        if plan != chosen.candidate.plan {
            return Err("desired state differs from the economically evaluated transition".into());
        }
        Ok(plan)
    }
}

/// Passive tick range before intersecting it with observed depth.
fn passive_price_ticks(
    inputs: &ControlInputs<'_>,
    side: i8,
) -> std::ops::RangeInclusive<i64> {
    let (Some((venue_bid, venue_ask)), Some([minimum_ask, maximum_bid])) =
        (inputs.venue_passive_touch_atoms, inputs.venue_quote_bounds_atoms)
    else {
        return std::ops::RangeInclusive::new(1, 0);
    };
    let tick = i128::from(inputs.tick_atoms);
    let limits = &inputs.contract.limits;
    let ceiling_tick = |atoms: i128| atoms / tick + i128::from(atoms % tick != 0);
    let (mut low, mut high) = if side > 0 {
        let opposite = inputs.own_price_bounds.iter()
            .filter_map(|&(side, price)| (side < 0).then_some(price))
            .fold(inputs.touch.ask_ticks, i64::min);
        let upper = (i128::from(opposite) - 1)
            .min((i128::from(venue_ask) - 1) / tick)
            .min(maximum_bid / tick);
        (1, upper)
    } else {
        let opposite = inputs.own_price_bounds.iter()
            .filter_map(|&(side, price)| (side > 0).then_some(price))
            .fold(inputs.touch.bid_ticks, i64::max);
        let lower = (i128::from(opposite) + 1)
            .max(i128::from(venue_bid) / tick + 1)
            .max(ceiling_tick(minimum_ask));
        (lower, i128::from(i64::MAX) / tick)
    };
    low = low.max(1).max(ceiling_tick(i128::from(limits.min_price)));
    if limits.max_price > 0 {
        high = high.min(i128::from(limits.max_price) / tick);
    }
    high = high.min(i128::from(i64::MAX) / tick);
    if low > high {
        return std::ops::RangeInclusive::new(1, 0);
    }
    low as i64..=high as i64
}

fn covered_price_ticks(
    inputs: &ControlInputs<'_>, side: i8, prices: &std::ops::RangeInclusive<i64>,
) -> Option<std::ops::RangeInclusive<i64>> {
    let coverage = inputs.book.coverage.as_ref().filter(|_| inputs.book.invalid.is_none())?;
    let tick = inputs.tick_atoms;
    let floor = coverage.bid_floor.div_euclid(tick) + i64::from(coverage.bid_floor.rem_euclid(tick) != 0);
    Some(if side > 0 {
        (*prices.start()).max(floor)..=*prices.end()
    } else {
        *prices.start()..=(*prices.end()).min(coverage.ask_ceiling / tick)
    })
}

/// Build the bounded quote batch used by the Learner’s reference continuation.
/// Live Trader decisions use `optimize_live_quotes` and retain only an incumbent.
pub(crate) fn quote_candidates_with_work(
    inputs: &ControlInputs<'_>, model: &Model, work: &mut dyn SolverWork,
) -> Result<(Vec<Candidate>, [bool; 2])> {
    let mut candidates = Vec::new();
    reserve_candidate_batch(work, &mut candidates, 1)?;
    candidates.push(Candidate {
        label: "keep".into(),
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    });
    let complete = visit_posts(inputs, model, [false; 2], work, |candidate, work| {
        reserve_candidate_batch(work, &mut candidates, 1)?;
        candidates.push(candidate);
        Ok(())
    })?;
    Ok((candidates, complete))
}

/// One executable Post price with its legal quantity range.
struct PostRow {
    side: i8,
    price: i64,
    price_atoms: i64,
    minimum: i64,
    max_lots: i64,
    certified: bool,
}

impl PostRow {
    fn legal(&self, inputs: &ControlInputs<'_>, lots: i64) -> Result<bool> {
        let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
        Ok(inputs.contract.limits.check(self.price_atoms, atoms, false).is_ok())
    }

    fn visit_lots(
        &self, inputs: &ControlInputs<'_>, lots: i64, work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        if lots < self.minimum || lots > self.max_lots { return Ok(()); }
        work.charge(1)?;
        if self.certified || self.legal(inputs, lots)? {
            reserve_live_candidate_storage(work, 1)?;
            visit(post_candidate(self.side, self.price, lots, inputs.next_order_id, inputs.next_command_id), work)?;
        }
        Ok(())
    }
}

/// Executable Post prices with depth coverage, in tick order per side.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
/// The largest Post a side can carry at this cut: its capacity, the
/// support's largest order and the venue's quantity cap. None without post
/// only, without a request left, or without capacity on the side.
pub(crate) fn post_side_max_lots(inputs: &ControlInputs<'_>, model: &Model, side: i8) -> Option<i64> {
    if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0 {
        return None;
    }
    let capacity = if side > 0 { inputs.bid_lots } else { inputs.ask_lots }?;
    Some(capacity.min(model.support.maximum_order_lots).min(inputs.contract.limits.max_quantity / inputs.lot_atoms))
}

/// The terms of a Post at one price at this cut, pure in the inputs:
/// (the venue minimum at the price, the side's largest Post
/// `post_side_max_lots`, whether the price is generated: passive, inside
/// the covered book, with displayed depth there, and the minimum within the
/// largest). None without a Post on the side. The one test of every Post
/// generator (`post_rows`, `post_generated`).
pub(crate) fn post_price_terms(inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64) -> Result<Option<(i64, i64, bool)>> {
    let Some(max_lots) = post_side_max_lots(inputs, model, side) else { return Ok(None) };
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
    let passive = passive_price_ticks(inputs, side);
    let generated = minimum <= max_lots && passive.contains(&price)
        && covered_price_ticks(inputs, side, &passive).is_some_and(|covered| covered.contains(&price))
        && super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms).is_some();
    Ok(Some((minimum, max_lots, generated)))
}

fn post_rows(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
) -> Result<(Vec<PostRow>, [bool; 2])> {
    // Index by side > 0, matching the working-order side table.
    let mut complete_by_side = [true; 2];
    let mut rows = Vec::new();
    if !inputs.contract.capabilities.post_only || inputs.request_headroom == 0 {
        return Ok((rows, complete_by_side));
    }
    for side in [1i8, -1i8] {
        let index = usize::from(side > 0);
        if occupied[index] { continue; }
        let Some(max_lots) = post_side_max_lots(inputs, model, side) else { continue; };
        let complete = &mut complete_by_side[index];
        let passive = passive_price_ticks(inputs, side);
        if passive.is_empty() {
            continue;
        }
        let highest_passive_atoms = passive
            .end()
            .checked_mul(inputs.tick_atoms)
            .ok_or("quote price overflow")?;
        if max_lots < inputs.contract.minimum_post_lots(highest_passive_atoms)? {
            continue;
        }
        let Some(covered) = covered_price_ticks(inputs, side, &passive) else {
            *complete = false;
            continue;
        };
        // The venue minimum is nonincreasing in price. An uncovered lower
        // bid range can be excluded if even its highest tick is too small.
        if covered.is_empty() || *covered.end() < *passive.end() {
            *complete = false;
        } else if *covered.start() > *passive.start() {
            let highest_uncovered_tick = covered.start().checked_sub(1).ok_or("uncovered quote tick underflow")?;
            let highest_uncovered = highest_uncovered_tick
                .checked_mul(inputs.tick_atoms)
                .ok_or("quote price overflow")?;
            *complete &= max_lots < inputs.contract.minimum_post_lots(highest_uncovered)?;
        }
        for price in covered {
            work.charge(1)?;
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
            let Some((minimum, max_lots, generated)) = post_price_terms(inputs, model, side, price)? else { continue };
            if max_lots < minimum { continue; }
            let mut row = PostRow { side, price, price_atoms, minimum, max_lots, certified: false };
            if !generated {
                // In the covered range, minimum within the largest: only
                // the displayed depth is missing.
                *complete &= !row.legal(inputs, max_lots)?;
                continue;
            }
            // The public same-price FIFO law values every legal quantity. At
            // fixed price, quantity and minimum notional are interval
            // constraints on exchange lots: both endpoints certify the range.
            row.certified = row.legal(inputs, minimum)? && row.legal(inputs, max_lots)?
                && inputs.lot_atoms == inputs.contract.limits.units.lot;
            reserve_solver_items::<PostRow>(work, 1)?;
            rows.push(row);
        }
    }
    Ok((rows, complete_by_side))
}

/// Whether `quote_candidates_with_work` would generate the Post (`side`,
/// `price` in ticks, `lots`) at this cut, without visiting the surface:
/// the same per-price test as `post_rows` and `PostRow::visit_lots` (post
/// only and a request left, the side's capacity, the passive and covered
/// price range, displayed depth coverage at the price, the venue minimum
/// and the side's largest order, the contract's price and quantity limits).
pub(crate) fn post_generated(inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64) -> Result<bool> {
    let Some((minimum, max_lots, generated)) = post_price_terms(inputs, model, side, price)? else { return Ok(false) };
    if !generated || lots < minimum || lots > max_lots {
        return Ok(false);
    }
    let atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    Ok(inputs.contract.limits.check(price_atoms, atoms, false).is_ok())
}

/// The size of the quote surface, counted without visiting it, for the
/// time plan of a reference solve (`SolvePlan`): (the Post geometries
/// `quote_candidates_with_work` can visit, the covered passive prices times
/// the quantities up to each side's largest order; the reference posts kept
/// of them, per price the smallest and largest size and the powers of two
/// between, at most ⌊log₂ max⌋ + 3).
pub(crate) fn quote_surface_size(inputs: &ControlInputs<'_>, model: &Model) -> (f64, f64) {
    [1i8, -1i8].into_iter().map(|side| {
        let Some(max_lots) = post_side_max_lots(inputs, model, side) else { return (0.0, 0.0) };
        let max_lots = max_lots.max(0);
        let passive = passive_price_ticks(inputs, side);
        let prices = covered_price_ticks(inputs, side, &passive)
            .map_or(0, |covered| covered.end().saturating_sub(*covered.start()).saturating_add(1).max(0)) as f64;
        let kept = if max_lots > 0 { f64::from(max_lots.ilog2()) + 3.0 } else { 0.0 };
        (prices * max_lots as f64, prices * kept.min(max_lots as f64))
    }).fold((0.0, 0.0), |(surface, posts), (side_surface, side_posts)| (surface + side_surface, posts + side_posts))
}

/// Stream executable Post geometries into the caller’s work budget.
/// Coverage is indexed by side > 0 and is returned only after a complete scan.
fn visit_posts(
    inputs: &ControlInputs<'_>, model: &Model, occupied: [bool; 2],
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(Candidate, &mut dyn SolverWork) -> Result<()>,
) -> Result<[bool; 2]> {
    let (rows, complete) = post_rows(inputs, model, occupied, work)?;
    for row in &rows {
        for lots in row.minimum..=row.max_lots {
            row.visit_lots(inputs, lots, work, &mut visit)?;
        }
    }
    Ok(complete)
}

/// Admit the quantity search before allocating its plans. The bound includes
/// vector growth while the existing allocation is still live, one command per
/// plan, and formatting storage for three signed 64-bit decimal integers.
fn admit_candidate_batch(work: &mut dyn SolverWork, retained: usize, additional: usize) -> Result<()> {
    work.charge(additional)?;
    let capacity = retained.saturating_add(additional);
    const LABEL_BYTES: usize = "amend-".len() + 3 * "-9223372036854775808".len() + 2;
    reserve_solver_buffers(work, &[
        (capacity, std::mem::size_of::<[Candidate; 2]>()),
        (additional, std::mem::size_of::<Command>()),
        (additional, std::mem::size_of::<[u8; 2 * LABEL_BYTES]>()),
    ])
}

fn reserve_candidate_batch(
    work: &mut dyn SolverWork,
    candidates: &mut Vec<Candidate>,
    additional: usize,
) -> Result<()> {
    admit_candidate_batch(work, candidates.len(), additional)?;
    candidates.try_reserve(additional)
        .map_err(|_| "candidate vector allocation failed".into())
}

/// The others' displayed lots at a price: the covered level without the own
/// confirmed quantity resting there. None where the depth is not covered.
pub(crate) fn others_depth_lots(inputs: &ControlInputs<'_>, side: i8, price: i64) -> Option<i64> {
    let price_atoms = price.checked_mul(inputs.tick_atoms)?;
    let level = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)?;
    let own: i64 = inputs.orders.iter().filter(|order| order.resting && order.side == side && order.price_ticks == price)
        .map(|order| order.remaining_lots).sum();
    Some((level - own).max(0))
}

/// The public review of one reference publication cut (#407 K5): the first
/// arrival law at the cut with no own order, shared by every inventory's
/// Wait law and every quote's cycle.
pub(crate) fn reference_review(
    inputs: &ControlInputs<'_>,
    model: &Model,
    continuation: &LocalContinuation,
    review_end_ns: u64,
    work: &mut dyn SolverWork,
) -> Result<kernel::InventoryReview> {
    let horizon_seconds = review_end_ns.checked_sub(inputs.now_ns).filter(|&duration| duration > 0)
        .ok_or("reference review deadline precedes its source")? as f64 / 1e9;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        // The reference state has no working order and no pending command.
        horizon_seconds,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
    };
    kernel::InventoryReview::new(&probe, continuation.operating_end_ns, review_end_ns, work)
}

/// The reference quotes of `candidates` from `lots` of inventory (#407 K5):
/// each new Post with its regenerative cycle under the published
/// continuation policy (`kernel::ReferenceCycle`). A quote without a cycle
/// (a missing point law, a price behind its touch) is no reference action
/// and is left out.
pub(crate) fn reference_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    review: &mut kernel::InventoryReview,
    lots: i64,
    candidates: &[&Candidate],
    work: &mut dyn SolverWork,
) -> Result<Vec<super::inventory::ReferenceQuote>> {
    reserve_solver_items::<super::inventory::ReferenceQuote>(work, candidates.len())?;
    let mut quotes = Vec::with_capacity(candidates.len());
    let fee = super::reward::MakerFee::new(inputs.contract, inputs.now_ns)
        .map_err(|reason| format!("Unknown: reference quotes lack a maker fee law: {reason}"))?;
    let mut first_refusal: Option<String> = None;
    for &candidate in candidates {
        let CandidateKind::Post { side, price_ticks, lots: quote_lots } = candidate.kind else {
            return Err("a reference action is a new quote".into());
        };
        work.charge(1)?;
        // The reference has no own order: the lots ahead of a new Post are
        // the others' displayed lots at its price.
        // A refused quote stays in the batch without a cycle: the scan counts
        // it refused (the first reason is logged below).
        let refused = |quotes: &mut Vec<super::inventory::ReferenceQuote>| quotes.push(super::inventory::ReferenceQuote {
            inventory_lots: lots, side, price_ticks, lots: quote_lots, advantage: 0.0, cycle: None,
        });
        let Some(ahead) = others_depth_lots(inputs, side, price_ticks) else {
            first_refusal.get_or_insert_with(|| "Unknown: the reference quote's price has no queue coverage".into());
            refused(&mut quotes);
            continue;
        };
        match review.reference_cycle(
            &model.execution, inputs.contract, side, price_ticks, quote_lots, ahead, lots, &fee, work,
        ) {
            Ok(cycle) => quotes.push(super::inventory::ReferenceQuote {
                inventory_lots: lots, side, price_ticks, lots: quote_lots,
                advantage: 0.0, cycle: Some(std::sync::Arc::new(cycle)),
            }),
            Err(reason) if solver_resource_exhausted(&reason) => return Err(reason),
            Err(reason) => {
                first_refusal.get_or_insert(reason);
                refused(&mut quotes);
            }
        }
    }
    // Quotes refused in a batch are reported (the first reason, once a
    // minute): a batch of several returns only the quotes with a cycle.
    let with_cycle = quotes.iter().filter(|quote| quote.cycle.is_some()).count();
    if let Some(reason) = first_refusal.as_ref().filter(|_| with_cycle < candidates.len()) {
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
        if now.saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
            LAST_LOG_SECONDS.store(now, std::sync::atomic::Ordering::Relaxed);
            eprintln!("inventory reference: {} of {} quotes refused at {lots} lots; first: {reason}",
                candidates.len() - with_cycle, candidates.len());
        }
    }
    // A single quote without a cycle says why.
    match (candidates, first_refusal) {
        ([_], Some(reason)) if with_cycle == 0 => Err(reason),
        _ => Ok(quotes),
    }
}

pub(crate) fn post_candidate(side: i8, price: i64, lots: i64, order_id: u64, command_id: u64) -> Candidate {
    Candidate {
        label: format!("post-{side}-{price}-{lots}"),
        kind: CandidateKind::Post { side, price_ticks: price, lots },
        plan: Plan {
            commands: vec![Command {
                id: command_id,
                after_ack: Vec::new(),
                action: Action::Post {
                    key: OrderKey { id: order_id, generation: 0 },
                    side,
                    price,
                    lots,
                },
            }],
        },
        risk_increasing: true,
        requests: 1,
    }
}

thread_local! {
    /// Compute time a live decision may spend on the calling thread. The host
    /// sets it on its event thread; a decision worker thread leaves it unset
    /// and is bounded only by the review deadline.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// Optimize one executable command against Wait or Keep using one live review.
pub(crate) fn optimize_live_quotes(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    latest_review_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    quote_legal: impl Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&CandidateKind>,
) -> Result<Decision> {
    let room_ns = latest_review_ns.checked_sub(inputs.now_ns).filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision runs on the event thread, which must also renew its writer
    // lease; its compute time is bounded by that host budget as well.
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    let mut work = super::inventory::ResourceLimitedWork::new(
        control.active_continuation().inventory_boundary.maximum_solver_work, check_solver_resources, started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    let only_wait = inputs.only_wait_is_admissible()?;
    let duration_ns = room_ns;
    let review_ns = inputs.now_ns + duration_ns;
    work.limit_duration(started, std::time::Duration::from_nanos(duration_ns))?;
    let horizon = duration_ns as f64 / 1e9;
    let working = DesiredState::at_cut(inputs);
    let elapsed_seconds = Interval::new(0.0, horizon)?;
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated_count: None, omission_count: None,
        evaluated: vec![Evaluated {
            candidate: Candidate {
                label: "keep".into(), kind: CandidateKind::Keep,
                plan: Plan::default(), risk_increasing: false, requests: 0,
            },
            value: None, score: Interval::point(0.0), elapsed_seconds, rows: 0,
            command_fill_forecast: None,
            forecast_label: None,
        }],
        baseline: 0, choice: Choice::Baseline, desired_state: Some(working.clone()),
        review_ns, omissions: Vec::new(), horizon_seconds: horizon,
        economic_qualification: EconomicQualification::NotApplicable,
        continuation_affects_choice: false,
        continuation_replacement_error_per_second: None, live_scan: None, advantage: None,
        revaluation: None,
    };
    let execute = (|| -> Result<()> {
        if inputs.unallocated_execution || !inputs.unresolved_order_ids.is_empty()
            || inputs.orders.iter().any(|order| order.remaining_lots > 0
                && (!order.resting || order.command_pending || order.reduce_only))
        {
            return Err("outstanding execution requires reconciliation".into());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("reference review reaches the Funding or clock validity limit".into());
        }
        let values = &control.inventory_values;
        let check_reachable = |state: &DesiredState| -> Result<()> {
            if state.reachable_inventory_lots.iter().any(|lots| values.lots().binary_search(lots).is_err()) {
                return Err("reachable inventory is outside the published reference lattice".into());
            }
            Ok(())
        };
        check_reachable(&working)?;
        if only_wait {
            return Ok(());
        }
        // Live scoring at the current cut (#407 K7, #485): one point row
        // law of this cut, a price × quantity scan, the published values V
        // and the published queue service law for remainders.
        if let super::snapshot::ContinuationApproximation::LocalReview { queue_law, .. } = &control.continuation.approximation {
            return score_live_candidates(
                inputs, model, control, queue_law.as_deref(), review_ns, horizon, &working, &mut decision, &mut work,
                &check_reachable, &quote_legal, revalue,
            );
        }
        // Only a published SMDP policy values actions (#485). An exact settled
        // flat continuation has none at this cut: wait, and
        // leave a resting order to the independent risk check and protective
        // cancels rather than value it here.
        if inputs.orders.iter().any(|order| order.remaining_lots > 0) {
            return Err("Unknown: no published SMDP policy for a resting order at this cut".into());
        }
        Ok(())
    })();
    if let Err(reason) = execute {
        decision.choice = Choice::Unknown(reason);
        decision.desired_state = None;
    }
    Ok(decision)
}

fn reserve_live_candidate_storage(work: &mut dyn SolverWork, count: usize) -> Result<()> {
    const LABEL_BYTES: usize = 6 + 3 * 20 + 2;
    reserve_solver_buffers(work, &[
        (count, std::mem::size_of::<Candidate>()),
        (count, std::mem::size_of::<Command>()),
        (count, LABEL_BYTES),
    ])
}


/// An own order in the live step: side, price and the law of the external
/// lots ahead of it at the cut (final design §6).
#[derive(Debug, Clone, Copy)]
struct ScanOrder {
    side: i8,
    price: i64,
    queue: QueueRef,
}

/// The queue ahead of an order at the cut: a new generation at the back of
/// a level of this many others' lots, or the Core's belief of a resting
/// order (`LiveScan::beliefs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum QueueRef {
    Back(i64),
    Held(usize),
}

/// One order present in a branch of a live row, with its remaining lots and
/// how it lives after the step. `slot` keys its cached queue values, which
/// cover `width` lots: the largest quantity the scan gives the slot.
#[derive(Debug, Clone, Copy)]
struct Present {
    slot: usize,
    order: ScanOrder,
    lots: i64,
    width: i64,
    life: Life,
}

const TARGET: usize = 0;
const ALTERNATE: usize = 1;
const CONCURRENT: usize = 2;
/// The target of a Post the venue has accepted and not yet applied.
const PENDING: usize = 3;

/// One live action as the scan values it: the target order (its lots range
/// over the scan), the alternate generation that lives where the target
/// does not (the old generation of an Amend), the order on the other side,
/// and the requests sent at the cut.
struct ScanAction {
    target: Option<(ScanOrder, Life)>,
    lots: std::ops::RangeInclusive<i64>,
    alternate: Option<(ScanOrder, i64)>,
    concurrent: Option<(ScanOrder, i64)>,
    requests: f64,
}

impl ScanAction {
    fn prices(&self) -> impl Iterator<Item = i64> + '_ {
        self.target.map(|(order, _)| order.price).into_iter()
            .chain(self.alternate.map(|(order, _)| order.price))
            .chain(self.concurrent.map(|(order, _)| order.price))
    }
}

/// The shared point facts of one live decision (#407 K7): the public rows
/// of this cut under the point conditional law, the published queue service
/// law, the published values V on the decision's inventory and time window,
/// the point command laws and the operating weights. Every action and every
/// quantity is valued from these, so a price row is built once and all its
/// quantities follow from one scan.
struct LiveScan<'a> {
    review: &'a kernel::InventoryReview,
    rows: Vec<kernel::LivePointRow>,
    /// The published queue continuation: the continuation policy of every
    /// order remainder to the no-order state.
    continuation: std::sync::Arc<kernel::QueueContinuationLaw>,
    /// The Keep policy's window after the live review holds no Funding
    /// settlement; otherwise a resting remainder is cancelled at the next
    /// decision (a realizable policy, so a lower bound on its value).
    /// The point quantity law of each aggregate-trade channel.
    pmfs: Vec<kernel::ServicePmf>,
    values: super::inventory::PointValueStrip,
    /// The point command laws, and the node of every command at every row
    /// (`kernel::InventoryReview::command_nodes`): each generation's node
    /// comes from here.
    clock: super::fill::CommandClock<'a>,
    nodes: kernel::CommandNodes,
    refusal_tail: std::cell::OnceCell<Result<f64>>,
    contract: &'a crate::contracts::Contract,
    touch: Touch,
    inventory: i64,
    money_per_lot_tick: f64,
    fee: super::reward::MakerFee,
    risk_weight: f64,
    request_weight: f64,
    capital_weight: f64,
    remaining: f64,
    /// The released law of the queue ahead leaving without a trade.
    removal: Option<&'a super::model::QueueRemovalLaw>,
    /// The Core's queue beliefs of the resting orders (`QueueRef::Held`),
    /// with the others' displayed lots of each one's level at the cut (None
    /// where neither the book nor its track covers it).
    beliefs: Vec<(super::execution::QueueBelief, Option<i64>)>,
    /// The exact queue law of an order at a time after the cut, by (queue,
    /// side, seconds).
    /// The key's last element: under the base law (`queue_under`).
    queues: std::cell::RefCell<std::collections::HashMap<(QueueRef, i8, u64, bool), std::rc::Rc<kernel::QueueLaw>>>,
    tails: std::cell::RefCell<std::collections::HashMap<(usize, QueueRef, i8, u64, bool), std::rc::Rc<[[f64; 2]]>>>,
    /// The released private residual of the fill-conditional price change.
    fill_residual: &'a super::model::FillPriceResidualLaw,
    /// M̃ at the cut (`InventoryReview::point_reference_ticks`).
    reference_ticks: f64,
    capital: std::cell::RefCell<std::collections::HashMap<(i64, u64), f64>>,
    /// κ by (inventory, remaining seconds): `curvature`.
    curvatures: std::cell::RefCell<std::collections::HashMap<(i64, u64), f64>>,
    /// By (life, seconds since the command): `flight`.
    flights: std::cell::RefCell<std::collections::HashMap<(u8, u64), std::rc::Rc<kernel::InFlight>>>,
}

/// Queue values of one row, cached by (slot, inventory its later fills
/// start from, served by the row): index ℓ is the value of ℓ remaining lots.
/// Beside the values, index ℓ of the second vector is the probability that
/// lot ℓ fills after the row (`remainder_values`).
type RowCache = std::collections::HashMap<(usize, i64, bool), (Vec<f64>, Vec<f64>)>;

impl LiveScan<'_> {
    /// The queue ahead of `order` `seconds` after the cut, exact on whole
    /// lots: with a ahead among the L others of its level, every lot ahead
    /// at the cut has left without a trade by then with probability
    /// 1 − e^{−r(a)t}, r the released rate of a lot ahead
    /// (`QueueRemovalLaw::ahead_rate`), each atom a becoming
    /// Binomial(a, e^{−r(a)t}) (final design §6: removals first, then the
    /// service of the event). A new order joins the back: its level is
    /// what is ahead of it.
    fn queue_at(&self, order: &ScanOrder, seconds: f64, work: &mut dyn SolverWork) -> Result<std::rc::Rc<kernel::QueueLaw>> {
        self.queue_under(order, seconds, false, work)
    }

    /// `queue_at` under the released law, or under its base law (`base`):
    /// the public removal rate at the uniform allocation, odds 1.
    fn queue_under(
        &self, order: &ScanOrder, seconds: f64, base: bool, work: &mut dyn SolverWork,
    ) -> Result<std::rc::Rc<kernel::QueueLaw>> {
        let key = (order.queue, order.side, seconds.to_bits(), base);
        if let Some(law) = self.queues.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(law));
        }
        let removal = self.removal.ok_or("Unknown: no released law of the queue ahead leaving without a trade")?;
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err("Unknown: queue removal over the row is not finite".into());
        }
        let (belief, level) = match order.queue {
            QueueRef::Back(lots) => (super::execution::QueueBelief::point(lots), lots),
            QueueRef::Held(index) => {
                let (belief, level) = self.beliefs.get(index).ok_or("queue belief outside the scan")?;
                (belief.clone(), level.ok_or("Unknown: the level of a resting order is not covered")?)
            }
        };
        let rate = |ahead: i64| if base {
            removal.per_lot_second[usize::from(order.side < 0)]
        } else {
            removal.ahead_rate(order.side, ahead, level)
        };
        let thinned = belief.thinned(|ahead| (-rate(ahead) * seconds).exp());
        work.charge(thinned.atoms().len().saturating_mul(2).saturating_add(belief.atoms().len()))?;
        reserve_solver_items::<f64>(work, thinned.atoms().len().saturating_mul(4))?;
        let law = std::rc::Rc::new(kernel::QueueLaw::new(&thinned));
        self.queues.borrow_mut().insert(key, std::rc::Rc::clone(&law));
        Ok(law)
    }

    /// [T_k, I_k] for k = 0..=lots (at least) on the live measure `measure`,
    /// with A_t the order's exact queue ahead `seconds` after the cut:
    /// T_k = P(S ≥ A_t + k) (T_0 = 1) and I_k = E[d(S) + ḡ(S)e; S ≥ A_t + k]
    /// (I_0 over every S), both from the one joint law of the trade's
    /// service quantity, its marks and its touch outcome, over the same
    /// atoms of A_t (`kernel::ServicePmf::expected_tails`, #407 K1/K2).
    /// Shared by every action and quantity of the decision.
    fn tails(&self, measure: usize, order: &ScanOrder, seconds: f64, lots: i64, work: &mut dyn SolverWork) -> Result<std::rc::Rc<[[f64; 2]]>> {
        self.tails_under(measure, order, seconds, lots, false, work)
    }

    /// `tails` under the released law, or under its base law (`base`).
    fn tails_under(
        &self, measure: usize, order: &ScanOrder, seconds: f64, lots: i64, base: bool, work: &mut dyn SolverWork,
    ) -> Result<std::rc::Rc<[[f64; 2]]>> {
        let lots = usize::try_from(lots).map_err(|_| "negative point service quantity")?;
        let key = (measure, order.queue, order.side, seconds.to_bits(), base);
        if let Some(tails) = self.tails.borrow().get(&key).filter(|tails| tails.len() > lots) {
            return Ok(std::rc::Rc::clone(tails));
        }
        let queue = self.queue_under(order, seconds, base, work)?;
        let (service, marks) = (self.review.service_pmf(measure)?, self.review.impact_pmf(measure)?);
        work.charge(lots.saturating_add(1).saturating_mul(service.work().saturating_mul(2))
            .saturating_add(queue.len().saturating_mul(2)))?;
        reserve_solver_items::<[f64; 2]>(work, lots + 1)?;
        let (reached, changes) = (service.expected_tails(&queue, lots), marks.expected_tails(&queue, lots));
        let mut tails = Vec::with_capacity(lots + 1);
        tails.push([1.0, marks.tail(0)]);
        for k in 1..=lots {
            tails.push([reached[k].clamp(0.0, 1.0), changes[k]]);
        }
        let tails: std::rc::Rc<[[f64; 2]]> = tails.into();
        self.tails.borrow_mut().insert(key, std::rc::Rc::clone(&tails));
        Ok(tails)
    }

    /// The private residual of the price change given a fill of an order on
    /// `side` (`model::FillPriceResidualLaw`), ticks; zero without matured
    /// labels.
    fn fill_residual_ticks(&self, side: i8) -> f64 {
        self.fill_residual.of_side(side)
    }

    /// C_k = E[ΔM̃ · 1{S ≥ A_t + k}] of a trade row (#407 K4): I_k + k_row·T_k,
    /// ticks, from the row's `carried_ticks` and the channel's [T_k, I_k].
    fn reached_change(carried_ticks: f64, tail: [f64; 2]) -> f64 {
        tail[1] + carried_ticks * tail[0]
    }

    /// Signed Maker fee of one lot filled at `price` (`reward::MakerFee`:
    /// the same per-lot fee as the reference rows, #407 K4).
    fn fee_per_lot(&self, price: i64) -> Result<f64> {
        self.fee.per_lot(price).ok_or_else(|| "Unknown: Maker fee has no exact value at this price".into())
    }

    /// Point margin money of `gross` lots quoted up to `price`.
    fn capital_money(&self, price: i64, gross: u64) -> Result<f64> {
        if let Some(&money) = self.capital.borrow().get(&(price, gross)) {
            return Ok(money);
        }
        let money = kernel::point_capital_money(self.contract, self.touch.margin_mark_atoms, price, gross)?;
        self.capital.borrow_mut().insert((price, gross), money);
        Ok(money)
    }

    /// The command node of a generation of this life at live row `row`,
    /// its command sent at the cut.
    fn standing(&self, life: Life, row: usize) -> Result<super::fill::Standing> {
        self.nodes.standing(life, row)
    }

    /// Upper cost of keeping a rejected Post reserved after the review.
    /// A concurrent order can change inventory before that receipt, so use
    /// the funded gross bound when the margin increment is path dependent.
    fn refusal_reserve(&self, action: &ScanAction, lots: i64, seconds: f64) -> Result<f64> {
        if seconds == 0.0 || self.capital_weight == 0.0 {
            return Ok(0.0);
        }
        let price = action.prices().fold(self.touch.mark_floor_ticks, i64::max);
        let fixed = self.inventory.unsigned_abs();
        let concurrent = action.concurrent.map_or(0, |(_, lots)| lots.unsigned_abs());
        let gross = fixed + concurrent + lots.unsigned_abs();
        let mut margin = self.capital_money(price, gross)?;
        if concurrent == 0 {
            margin = (margin - self.capital_money(price, fixed)?).next_up();
        }
        let cost = ((margin.max(0.0) * seconds).next_up() * self.capital_weight).next_up();
        if !cost.is_finite() {
            return Err("Unknown: Post rejection reservation cost is not finite".into());
        }
        Ok(cost)
    }

    fn value(&self, lots: i64, remaining: f64) -> Result<f64> {
        self.values.value(lots, remaining)
    }

    fn at_or_inside(side: i8, price: i64, bid: i64, ask: i64) -> bool {
        if side > 0 { price >= bid } else { price <= ask }
    }

    /// The integer served volume ahead of an order: lot j of the order fills
    /// once the served volume reaches ⌈a⌉ + j, a the point queue ahead.
    /// The exposure of an order of this life that is still live `elapsed`
    /// seconds after its command, as a mixture of the published in-flight
    /// windows (`QueueContinuationLaw::in_flight`).
    fn flight(&self, life: Life, elapsed: f64, work: &mut dyn SolverWork) -> Result<std::rc::Rc<kernel::InFlight>> {
        let key = (life as u8, elapsed.to_bits());
        if let Some(flight) = self.flights.borrow().get(&key) {
            return Ok(std::rc::Rc::clone(flight));
        }
        let knots = self.clock.in_flight_knots()?;
        // One binary-searched node per knot (`CommandClock::standing`).
        let search = (usize::BITS - self.clock.points().leading_zeros()) as usize + 1;
        work.charge(knots.len().saturating_mul(search.saturating_mul(3)))?;
        let flight = std::rc::Rc::new(self.continuation.in_flight(
            &knots, &|seconds| self.clock.standing(life, 0.0, seconds).map(|node| node.live), elapsed,
        )?);
        self.flights.borrow_mut().insert(key, std::rc::Rc::clone(&flight));
        Ok(flight)
    }

    /// (K, K_C) of the lot at position x through `flight`: the probability
    /// that it fills before the command takes effect and E[price change to
    /// that fill; filled] in ticks, the share of commands the law never
    /// answers following the Keep policy (W, C). With `served` the lot was
    /// left at x − S by the live row's aggregate on that channel, the
    /// expectation over S < x with the row's change by S carried in.
    fn flown(
        &self, side: i8, flight: &kernel::InFlight, x: i64, row: &kernel::LivePointRow, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<(f64, f64)> {
        let table = &self.continuation.sides[usize::from(side > 0)];
        work.charge(flight.weights.len())?;
        let Some(measure) = served else {
            let lot = table.lot(x)?;
            let (mut fill, mut mark) = (flight.unanswered * lot.fill, flight.unanswered * lot.mark);
            for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
                let (within, within_mark) = table.window(node, x)?;
                fill += weight * within;
                mark += weight * within_mark;
            }
            return Ok((fill, mark + fill * row.price_change_ticks));
        };
        let pmf = self.pmfs.get(measure).ok_or("queue service measure outside the market law")?;
        let impact = self.review.impact_pmf(measure)?;
        work.charge(kernel::QueueContinuation::work(pmf).saturating_mul(flight.weights.len()))?;
        let lot = table.lot_after(measure, pmf, impact, row.carried_ticks, x)?;
        let (mut fill, mut mark) = (flight.unanswered * lot.fill, flight.unanswered * lot.mark);
        for (node, &weight) in flight.weights.iter().enumerate().skip(1) {
            if weight == 0.0 { continue; }
            let (within, within_mark) = table.window_after(node, measure, pmf, impact, row.carried_ticks, x)?;
            fill += weight * within;
            mark += weight * within_mark;
        }
        Ok((fill, mark))
    }

    /// Queue values U(ℓ), ℓ = 0..=width, of an order after live row `row`
    /// (#407 K6), relative to the no-order value V, with `after` the
    /// inventory its later fills start from: the value of the published
    /// continuation policy from the order's state after the row to the true
    /// no-order state, added once at the step's end. With `served` = the
    /// row's channel, the row is the aggregate trade that reaches this
    /// order: the values are its own future after the row over every
    /// quantity S of the aggregate (the lots S fills now are valued by the
    /// row's branches), the lots S leaves at position ⌈a⌉ + j − S.
    ///
    /// The policy and its tables are `kernel::queue_continuation`'s. With
    /// e = s u (M̃ − p) − f u p the edge at the cut's prediction price,
    /// ΔV_j = V(q'+sj, t_j) − V(q'+s(j−1), t_j), Δc_j lot j's margin and N_j
    /// the probability that the row itself filled lot j:
    /// - Resting, own touch unchanged by the row (Keep):
    ///     U(ℓ) = Σ_{j≤ℓ} [(W_j + R_j K_j)(e + ΔV_j) + s u (C_j + R_j K^C_j + C^R_j K_j) − ν_c Δc_j D_j]
    ///            − ν_r (1 − N_ℓ − W_ℓ),
    ///   (W, C, F, D, R, C_R)_j the continuation at lot j's position, (K, K^C)_j
    ///   the Cancel flight at the front position j after a receding end, the
    ///   last term the policy's Cancel request. t_j = t − τ_row − F_j/W_j is
    ///   the lot's conditional mean fill time: V is read there, which is its
    ///   expectation over the fill time up to the published time-curvature
    ///   bound of V that the decision's winner has to clear
    ///   (`PointValueStrip::error`).
    /// - Resting, own touch changed by the row, or a Keep window that holds
    ///   a Funding settlement: the policy cancels now, one request, and the
    ///   order stays exposed through the Cancel's flight where a same-price
    ///   aggregate still reaches it (in front of a receded touch at
    ///   position j, else at its own position):
    ///     U(ℓ) = Σ_{j≤ℓ} [K_j (e + ΔV_j) + s u K^C_j] − ν_r (1 − N_ℓ).
    /// - A Cancel in flight, or the old generation of an Amend in flight:
    ///   the same exposure through the rest of its own command's flight
    ///   from the row's time, no request, its margin over the mean flight.
    /// The row's own price change is carried into every later fill.
    fn remainder_values(
        &self, row: &kernel::LivePointRow, present: &Present, after: i64, served: Option<usize>,
        work: &mut dyn SolverWork,
    ) -> Result<(Vec<f64>, Vec<f64>)> {
        let width = usize::try_from(present.width).map_err(|_| "negative remainder quantity")?;
        work.charge(width.saturating_add(1))?;
        reserve_solver_items::<f64>(work, width.saturating_add(1).saturating_mul(2))?;
        let mut reach = Vec::with_capacity(width + 1);
        reach.push(0.0);
        let ScanOrder { side, price, .. } = present.order;
        let filled_now = match served {
            Some(measure) => Some(self.tails(measure, &present.order, row.elapsed_seconds, present.width, work)?),
            None => None,
        };
        // The queue ahead when the row's event arrives (thinned by the
        // removals until then, `queue_at`): every value below is its
        // expectation over these atoms, each table read at its own position.
        let queue = self.queue_at(&present.order, row.elapsed_seconds, work)?;
        let now = |j: usize| filled_now.as_ref().map_or(0.0, |tails| tails[j][0]);
        let (own_cut, own_after) = if side > 0 {
            (self.touch.bid_ticks, row.bid_after_ticks)
        } else {
            (self.touch.ask_ticks, row.ask_after_ticks)
        };
        let reachable = Self::at_or_inside(side, price, row.bid_after_ticks, row.ask_after_ticks);
        let resting = present.life.after() == Life::Resting;
        let keep = resting && reachable && own_after == own_cut;
        let receded = own_after != own_cut;
        let table = &self.continuation.sides[usize::from(side > 0)];
        let s = f64::from(side);
        let u = self.money_per_lot_tick;
        let later = self.remaining - row.elapsed_seconds;
        let edge = s * u * (self.reference_ticks + self.fill_residual_ticks(side) - price as f64)
            - self.fee_per_lot(price)?;
        let step = |lots: i64, time: f64| -> Result<f64> {
            Ok(self.value(lots, time)? - self.value(lots - i64::from(side), time)?)
        };
        let mut values = Vec::with_capacity(width + 1);
        values.push(0.0);
        let mut previous_capital = self.capital_money(price, after.unsigned_abs())?;
        let mut accumulated = 0.0;
        if keep {
            let cancel = self.flight(Life::Cancelling, 0.0, work)?;
            for j in 1..=width {
                // The lot over the atoms a of the queue, at x = a + j.
                let mut lot = kernel::ContinuationLot::default();
                for (ahead, weight) in queue.atoms() {
                    let x = ahead + j as i64;
                    let at = match served {
                        Some(measure) => {
                            let pmf = &self.pmfs[measure];
                            work.charge(kernel::QueueContinuation::work(pmf))?;
                            table.lot_after(measure, pmf, self.review.impact_pmf(measure)?, row.carried_ticks, x)?
                        }
                        None => {
                            let lot = table.lot(x)?;
                            kernel::ContinuationLot {
                                mark: lot.mark + lot.fill * row.price_change_ticks,
                                recede_mark: lot.recede_mark + lot.recede * row.price_change_ticks,
                                ..lot
                            }
                        }
                    };
                    lot.add(&at, weight);
                }
                // The Cancel flight in front of the receded touch, from that
                // end's own time: its changes are in `recede_mark`.
                let (flown, flown_mark) = self.flown(side, &cancel, j as i64, &kernel::LivePointRow { price_change_ticks: 0.0, ..*row }, None, work)?;
                let fill = lot.fill + lot.recede * flown;
                reach.push(fill.clamp(0.0, 1.0));
                if fill > 0.0 {
                    // The conditional mean fill time lies within the tables'
                    // longest; a lot whose mean fill time lies past the
                    // operating end takes V at the operating end, the value
                    // function's own terminal boundary.
                    let mean = if lot.fill > 0.0 { lot.fill_seconds / lot.fill } else { 0.0 };
                    let time = (later - mean).clamp((later - self.continuation.fill_seconds).max(0.0).min(later), later);
                    accumulated += fill * (edge + step(after + i64::from(side) * j as i64, time)?);
                }
                accumulated += s * u * (lot.mark + lot.recede * flown_mark + lot.recede_mark * flown);
                let capital = self.capital_money(price, after.unsigned_abs() + j as u64)?;
                accumulated -= self.capital_weight * (capital - previous_capital) * lot.rest_seconds;
                previous_capital = capital;
                values.push(accumulated - self.request_weight * (1.0 - now(j) - lot.fill).max(0.0));
            }
        } else {
            // The policy's Cancel sent now, or the order's own command in
            // flight since the cut.
            let flight = if resting { self.flight(Life::Cancelling, 0.0, work)? } else { self.flight(present.life, row.elapsed_seconds, work)? };
            for j in 1..=width {
                reach.push(0.0);
                if reachable {
                    // In front of a receded touch the other orders of the
                    // level are gone: lot j is at j. Otherwise at a + j.
                    let (mut flown, mut flown_mark) = (0.0, 0.0);
                    if receded {
                        (flown, flown_mark) = self.flown(side, &flight, j as i64, row, None, work)?;
                    } else {
                        for (ahead, weight) in queue.atoms() {
                            let (fill, mark) = self.flown(side, &flight, ahead + j as i64, row, served, work)?;
                            flown += weight * fill;
                            flown_mark += weight * mark;
                        }
                    }
                    reach[j] = flown.clamp(0.0, 1.0);
                    if flown > 0.0 {
                        accumulated += flown * (edge + step(after + i64::from(side) * j as i64, later)?);
                    }
                    accumulated += s * u * flown_mark;
                }
                let capital = self.capital_money(price, after.unsigned_abs() + j as u64)?;
                accumulated -= self.capital_weight * (capital - previous_capital) * flight.seconds * (1.0 - now(j));
                previous_capital = capital;
                values.push(accumulated - if resting { self.request_weight * (1.0 - now(j)) } else { 0.0 });
            }
        }
        if values.iter().any(|value| !value.is_finite()) {
            return Err("Unknown: remainder queue value is not finite".into());
        }
        Ok((values, reach))
    }

    fn cached_remainder<'c>(
        &self, cache: &'c mut RowCache, row: &kernel::LivePointRow, present: &Present, after: i64,
        served: Option<usize>, work: &mut dyn SolverWork,
    ) -> Result<&'c (Vec<f64>, Vec<f64>)> {
        let key = (present.slot, after, served.is_some());
        if !cache.contains_key(&key) {
            let values = self.remainder_values(row, present, after, served, work)?;
            cache.insert(key, values);
        }
        let values = cache.get(&key).ok_or("queue value cache lost an entry")?;
        if !(0..values.0.len() as i64).contains(&present.lots) {
            return Err("queue value cache does not cover its remainder".into());
        }
        Ok(values)
    }

    /// κ(n) = 2V(n) − V(n−1) − V(n+1) at `remaining` seconds left.
    fn curvature(&self, lots: i64, remaining: f64) -> Result<f64> {
        let key = (lots, remaining.to_bits());
        if let Some(&curvature) = self.curvatures.borrow().get(&key) {
            return Ok(curvature);
        }
        let curvature = 2.0 * self.value(lots, remaining)? - self.value(lots - 1, remaining)? - self.value(lots + 1, remaining)?;
        self.curvatures.borrow_mut().insert(key, curvature);
        Ok(curvature)
    }

    /// The two-sided term of a bid and an ask that both stay exposed after
    /// the row (#407 K3/K7, final design §11): each order's queue value sums
    /// its own lots' V differences from the same inventory, so the lots that
    /// both sides fill are owed
    ///   Σ_{i≤ℓ_b, j≤ℓ_a} P(K_b ≥ i, K_a ≥ j) κ(n),  n = q' + i − j.
    /// The joint tail is the product of the two lots' fill probabilities
    /// after the row: under the published continuation an order's fills and
    /// its end depend only on the events of its own side (the trades that
    /// serve it and its own touch's changes), and the two sides' events are
    /// disjoint classes of one sequence of independent events, whose
    /// subsequences are independent. (A touch change of either side used
    /// to end both orders; that shared end is gone with the policy.) The
    /// fills inside a Cancel's flight are bounded by a time window, which
    /// both sides share; they enter the product as if independent too.
    fn two_sided(
        &self, bid: &[f64], ask: &[f64], lots: [i64; 2], inventory: i64, remaining: f64, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        work.charge((lots[0].unsigned_abs() as usize).saturating_mul(lots[1].unsigned_abs() as usize))?;
        let mut total = 0.0;
        for i in 1..=lots[0] {
            if bid[i as usize] == 0.0 { continue; }
            for j in 1..=lots[1] {
                if ask[j as usize] == 0.0 { continue; }
                total += bid[i as usize] * ask[j as usize] * self.curvature(inventory + i - j, remaining)?;
            }
        }
        Ok(total)
    }

    /// `two_sided` of the orders present on opposite sides, the first of
    /// each side, each read at its own cache entry.
    fn two_sided_present(
        &self, row: &kernel::LivePointRow, present: &[Present], served: Option<usize>, cache: &mut RowCache,
        work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let find = |side: i8| present.iter().enumerate().find(|(_, order)| order.order.side == side && order.lots > 0);
        let (Some((bid_at, bid)), Some((ask_at, ask))) = (find(1), find(-1)) else { return Ok(0.0) };
        let q = self.inventory;
        let channel = |at: usize| row.measure.filter(|_| served == Some(at));
        let bids = self.cached_remainder(cache, row, bid, q, channel(bid_at), work)?.1.clone();
        let asks = &self.cached_remainder(cache, row, ask, q, channel(ask_at), work)?.1;
        self.two_sided(&bids, asks, [bid.lots, ask.lots], q, self.remaining - row.elapsed_seconds, work)
    }

    /// Point value of one branch of a live row with these orders present:
    /// the row's aggregate trade fills the order it reaches (at or inside
    /// the cut touch on side −aggressor) by the same-price FIFO law,
    /// F = min(ℓ, K) with P(K ≥ k) = T_k, and the successor inventory takes
    /// V(q', t − τ_row). Lot k fills only when the aggregate's quantity S
    /// reaches it, and the row's price change depends on S, so the fills are
    /// worth Σ_k [T_k e + s u C_k] with e = s u (M̃ − p) − fee(p) the edge at
    /// the cut's prediction price and C_k = E[ΔM̃ · 1{S ≥ A_t + k}]
    /// (`reached_change`, #407 K4): the marginal lot k adds
    /// T_k (e + ΔV_k) + s u C_k, whose price part s·E[ΔM̃ | S ≥ A_t + k] is the
    /// response to the trades large enough to reach it, not the row's mean.
    /// The reached order adds its own future after the row
    /// over every quantity of the aggregate (its unfilled lots advance by
    /// it), every other order still resting adds its queue value at its
    /// queue. One aggregate has one aggressor and one price: at most one
    /// order fills.
    fn branch_value(
        &self, row: &kernel::LivePointRow, present: &[Present], cache: &mut RowCache, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let q = self.inventory;
        let successor = self.remaining - row.elapsed_seconds;
        // A generation still to come (`PENDING`) is not in the book: the
        // row's trade does not reach it.
        let reached = row.aggressor.zip(row.measure).and_then(|(aggressor, channel)| present.iter().position(|order|
            order.slot != PENDING && order.order.side == -aggressor && order.lots > 0
                && Self::at_or_inside(order.order.side, order.order.price, self.touch.bid_ticks, self.touch.ask_ticks))
            .map(|index| (index, channel)));
        let Some((index, channel)) = reached else {
            let mut value = self.value(q, successor)?;
            for order in present.iter().filter(|order| order.lots > 0) {
                value += self.cached_remainder(cache, row, order, q, None, work)?.0[order.lots as usize];
            }
            return Ok(value + self.two_sided_present(row, present, None, cache, work)?);
        };
        let filled = present[index];
        let side = i64::from(filled.order.side);
        let tails = self.tails(channel, &filled.order, row.elapsed_seconds, filled.lots, work)?;
        let u = self.money_per_lot_tick;
        let edge = f64::from(filled.order.side) * u * (self.reference_ticks
            + self.fill_residual_ticks(filled.order.side) - filled.order.price as f64)
            - self.fee_per_lot(filled.order.price)?;
        work.charge((filled.lots.unsigned_abs() as usize + 1).saturating_mul(2))?;
        // Σ_k k P(K = k) E[ΔM̃ | K = k] = Σ_{k≥1} C_k.
        let mut value = f64::from(filled.order.side) * u * (1..=filled.lots as usize)
            .map(|k| Self::reached_change(row.carried_ticks, tails[k])).sum::<f64>();
        for k in 0..=filled.lots {
            let mass = if k < filled.lots { tails[k as usize][0] - tails[k as usize + 1][0] } else { tails[k as usize][0] }.max(0.0);
            if mass == 0.0 { continue; }
            let after = q + side * k;
            let mut outcome = self.value(after, successor)? + k as f64 * edge;
            for (other, order) in present.iter().enumerate() {
                if other != index && order.lots > 0 {
                    outcome += self.cached_remainder(cache, row, order, after, None, work)?.0[order.lots as usize];
                }
            }
            value += mass * outcome;
        }
        value += self.cached_remainder(cache, row, &filled, q, Some(channel), work)?.0[filled.lots as usize];
        // The reached order's lots that fill after the row against the
        // other side's: the lots it fills in the row already moved the other
        // order's inventory above.
        Ok(value + self.two_sided_present(row, present, Some(index), cache, work)?)
    }

    /// The weight of the value differences one branch of `branch_value`
    /// reads, in units of one adjacent difference V(n + 1) − V(n) (#407
    /// K6/K7): its V reads telescope along each order's fills, so with
    /// e the error of the published V, the branch's error is
    ///   e(q, t_r) + Σ (lots it reads away from q) · D,
    /// D the bound on |e(n + 1) − e(n)| (`PointValueStrip::step_error`):
    /// the immediate fills E[k] of the reached order, each remainder's
    /// later fills Σ_j P(lot j fills) (`remainder_values`), and the
    /// two-sided curvature κ = −ΔV(n) + ΔV(n − 1), two differences per
    /// joint fill Σ_{i,j} P(K_b ≥ i) P(K_a ≥ j). The first term is the
    /// same for every action at the same row and time and cancels between
    /// two actions.
    fn branch_lots(
        &self, row: &kernel::LivePointRow, present: &[Present], cache: &mut RowCache, work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let q = self.inventory;
        let later = |cache: &mut RowCache, order: &Present, after: i64, served: Option<usize>, work: &mut dyn SolverWork| -> Result<f64> {
            let reach = &self.cached_remainder(cache, row, order, after, served, work)?.1;
            Ok(reach.iter().take(order.lots as usize + 1).skip(1).sum())
        };
        let joint = |cache: &mut RowCache, served: Option<usize>, work: &mut dyn SolverWork| -> Result<f64> {
            let find = |side: i8| present.iter().enumerate().find(|(_, order)| order.order.side == side && order.lots > 0);
            let (Some((bid_at, bid)), Some((ask_at, ask))) = (find(1), find(-1)) else { return Ok(0.0) };
            let channel = |at: usize| row.measure.filter(|_| served == Some(at));
            let bids = later(cache, bid, q, channel(bid_at), work)?;
            let asks = later(cache, ask, q, channel(ask_at), work)?;
            Ok(2.0 * bids * asks)
        };
        let reached = row.aggressor.zip(row.measure).and_then(|(aggressor, channel)| present.iter().position(|order|
            order.slot != PENDING && order.order.side == -aggressor && order.lots > 0
                && Self::at_or_inside(order.order.side, order.order.price, self.touch.bid_ticks, self.touch.ask_ticks))
            .map(|index| (index, channel)));
        let Some((index, channel)) = reached else {
            let mut lots = 0.0;
            for order in present.iter().filter(|order| order.lots > 0) {
                lots += later(cache, order, q, None, work)?;
            }
            return Ok(lots + joint(cache, None, work)?);
        };
        let filled = present[index];
        let side = i64::from(filled.order.side);
        let tails = self.tails(channel, &filled.order, row.elapsed_seconds, filled.lots, work)?;
        let mut lots = 0.0;
        for k in 0..=filled.lots {
            let mass = if k < filled.lots { tails[k as usize][0] - tails[k as usize + 1][0] } else { tails[k as usize][0] }.max(0.0);
            if mass == 0.0 { continue; }
            let mut outcome = k as f64;
            for (other, order) in present.iter().enumerate() {
                if other != index && order.lots > 0 {
                    outcome += later(cache, order, q + side * k, None, work)?;
                }
            }
            lots += mass * outcome;
        }
        lots += later(cache, &filled, q, Some(channel), work)?;
        Ok(lots + joint(cache, Some(index), work)?)
    }

    /// Q(a, L) = Σ_r π_r [λ_r V_r(target L) + λ'_r V_r(alternate) + (1 − λ_r − λ'_r) V_r(none)
    ///   + u q ΔM_r − μ u² q² Var_r − ν_c c(L) τ_r] − ν_r·requests
    /// for every target quantity L in the action's range, from one build of
    /// each row's tails and queue values (#407 K3/K7). The branch values
    /// share the row's tail vectors and queue value cache across L, so each
    /// price row is built once and the quantities follow in one scan.
    /// With each quantity's value, the weight in adjacent value differences
    /// of its reads of V (`branch_lots`), and Σ_rows P(row) times the spread
    /// (largest less smallest) of the row's command branch values: the value
    /// moves by at most twice that times an error of the command shares.
    fn values(&self, action: &ScanAction, work: &mut dyn SolverWork) -> Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
        let lots: Vec<i64> = if action.target.is_some() { action.lots.clone().collect() } else { vec![0] };
        if lots.is_empty() || lots.iter().any(|&lots| lots < 0) {
            return Err("live action has no target quantity".into());
        }
        let maximum = *lots.last().ok_or("live action has no target quantity")?;
        let concurrent = action.concurrent.map(|(order, lots)| Present { slot: CONCURRENT, order, lots, width: lots, life: Life::Resting });
        let alternate = action.alternate.map(|(order, lots)| Present { slot: ALTERNATE, order, lots, width: lots, life: Life::AmendInFlight });
        let price = action.prices().fold(self.touch.mark_floor_ticks, i64::max);
        let fixed = self.inventory.unsigned_abs()
            + concurrent.map_or(0, |order| order.lots.unsigned_abs());
        let alternate_lots = alternate.map_or(0, |order| order.lots.unsigned_abs());
        let q = self.inventory as f64;
        let u = self.money_per_lot_tick;
        reserve_solver_items::<f64>(work, lots.len())?;
        let mut totals = vec![-self.request_weight * action.requests; lots.len()];
        let mut read = vec![0.0; lots.len()];
        let mut spread = vec![0.0; lots.len()];
        let mut cache = RowCache::new();
        for (index, row) in self.rows.iter().enumerate() {
            cache.clear();
            let hold = u * q * row.price_change_ticks - self.risk_weight * u * u * q * q * row.mark_variance_ticks;
            // The command node of the row: the target's generation is
            // live, still to come, or gone, on disjoint branches. While an
            // amendment is in flight the old generation is the live one, so
            // only a Post has a branch with no generation in the book and
            // one to come.
            let standing = match action.target {
                Some((_, life)) => self.standing(life, index)?,
                None => super::fill::Standing { live: 0.0, pending: 0.0, gone: 1.0, rejection_pending: 0.0 },
            };
            let alive = standing.live;
            let alternate_alive = if alternate.is_some() { self.standing(Life::AmendInFlight, index)?.live } else { 0.0 };
            let pending = if alternate.is_some() { 0.0 } else { standing.pending };
            // Both refusal branches share the market and fill value here.
            // `refusal_reserve` prices their different remaining collateral
            // obligations in the action comparison.
            let no_target = if action.target.is_none() {
                // The amend bound values only the old generation that
                // survives. Its complement has no target or old order.
                1.0 - alternate_alive
            } else {
                standing.gone + standing.rejection_pending
            };
            let (mut shared, mut shared_read) = (hold, 0.0);
            // The branch values present at the row (each unweighted).
            let mut branches: Vec<f64> = Vec::with_capacity(4);
            if alternate_alive > 0.0 {
                let present: Vec<Present> = alternate.into_iter().chain(concurrent).collect();
                let branch = self.branch_value(row, &present, &mut cache, work)?;
                branches.push(branch);
                shared += alternate_alive * branch;
                shared_read += alternate_alive * self.branch_lots(row, &present, &mut cache, work)?;
            }
            if no_target > 0.0 || action.target.is_some() {
                let present: Vec<Present> = concurrent.into_iter().collect();
                let branch = self.branch_value(row, &present, &mut cache, work)?;
                branches.push(branch);
                shared += no_target * branch;
                shared_read += no_target * self.branch_lots(row, &present, &mut cache, work)?;
            }
            for (((total, read), spread), &target_lots) in totals.iter_mut().zip(read.iter_mut()).zip(spread.iter_mut()).zip(&lots) {
                let (mut value, mut lots_read) = (shared, shared_read);
                let mut here = branches.clone();
                if let Some((order, life)) = action.target.filter(|_| alive > 0.0) {
                    // The target's queue values are cached at its largest
                    // quantity, so every L reads the same vectors.
                    let target = Present { slot: TARGET, order, lots: target_lots, width: maximum, life: life.after() };
                    let present: Vec<Present> = std::iter::once(target).chain(concurrent).collect();
                    let branch = self.branch_value(row, &present, &mut cache, work)?;
                    here.push(branch);
                    value += alive * branch;
                    lots_read += alive * self.branch_lots(row, &present, &mut cache, work)?;
                }
                if let Some((order, life)) = action.target.filter(|_| pending > 0.0) {
                    // The Post is accepted but not yet in the book at the
                    // row's time (final design §6: the command competes
                    // with the public events until it takes effect). The
                    // row's trade cannot fill it; the row plays out over
                    // the other order, and the whole quantity then rests
                    // from the back of its level with its queue value
                    // after the row. Its queue is the level at the cut: a
                    // trade of the row that consumed part of that level
                    // leaves fewer lots ahead than this takes, so it never
                    // adds a fill.
                    let coming = Present { slot: PENDING, order, lots: target_lots, width: maximum, life: life.after() };
                    let present: Vec<Present> = std::iter::once(coming).chain(concurrent).collect();
                    let branch = self.branch_value(row, &present, &mut cache, work)?;
                    here.push(branch);
                    value += pending * branch;
                    lots_read += pending * self.branch_lots(row, &present, &mut cache, work)?;
                }
                let gross = fixed + alternate_lots.max(target_lots.unsigned_abs());
                value -= self.capital_weight * self.capital_money(price, gross)? * row.elapsed_seconds;
                *total += row.probability * value;
                *read += row.probability * lots_read;
                if action.target.is_some_and(|(_, life)| life != Life::Resting) {
                    let (low, high) = here.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &value| (low.min(value), high.max(value)));
                    if high > low {
                        *spread += row.probability * (high - low);
                    }
                }
            }
        }
        if totals.iter().chain(&read).any(|value| !value.is_finite()) {
            return Err("Unknown: live action value is not finite".into());
        }
        if spread.iter().any(|value| !value.is_finite()) {
            return Err("Unknown: live action value is not finite".into());
        }
        Ok((totals, read, spread))
    }

    /// The decision's first prediction (#407 K7/K8) and what its label is
    /// measured against (final design §12): the same moments under the base
    /// law, the price change the filled lots carry under each, M̃ at the
    /// cut and the fee per lot the valuation charged. The label serves the
    /// Learner only: where it cannot be formed (a law, the work budget or
    /// the deadline) the decision stands and the reason is returned beside
    /// the prediction.
    fn forecast_with_label(
        &self, order_id: Option<u64>, other: Option<(u64, ScanOrder, i64)>, action: &ScanAction, target_lots: i64,
        work: &mut dyn SolverWork,
    ) -> Result<(FillMoments, std::result::Result<Option<ForecastLabel>, String>)> {
        let (forecast, lot_change_ticks) = self.forecast_under(action, target_lots, false, work)?;
        let label = self.forecast_label(order_id, other, action, target_lots, lot_change_ticks, work);
        Ok((forecast, label.map_err(|reason| reason.to_string())))
    }

    fn forecast_label(
        &self, order_id: Option<u64>, other: Option<(u64, ScanOrder, i64)>, action: &ScanAction, target_lots: i64,
        lot_change_ticks: f64, work: &mut dyn SolverWork,
    ) -> Result<Option<ForecastLabel>> {
        let Some((order, _)) = action.target else { return Ok(None) };
        let (base, base_lot_change_ticks) = self.forecast_under(action, target_lots, true, work)?;
        let other_side = match other.filter(|(_, other, _)| other.side == -order.side) {
            Some((other_id, other, lots)) => {
                let (moments, _) = self.forecast_under(&ScanAction {
                    target: Some((other, Life::Resting)), lots: lots..=lots, alternate: None, concurrent: None,
                    requests: 0.0,
                }, lots, false, work)?;
                // One aggressor per row reaches one side only: the step's
                // joint is zero.
                Some(OtherSideForecast {
                    order_id: other_id, probability: moments.probability.lower, lots: moments.lots.lower,
                    joint_probability: 0.0, joint_lots: 0.0,
                })
            }
            None => None,
        };
        Ok(Some(ForecastLabel {
            order_id,
            side: order.side,
            price_ticks: order.price,
            lots: target_lots,
            base,
            lot_change_ticks,
            base_lot_change_ticks,
            reference_ticks: self.reference_ticks,
            fee_money_per_lot: self.fee_per_lot(order.price)?,
            other_side,
        }))
    }

    /// The point fill moments of the action's target order (both
    /// generations of an Amend) through the live step, from the same rows,
    /// command laws and tails that valued it, under the released law or
    /// under its base law (`base`: removal odds 1 and no private
    /// fill-conditional price residual), with E[Σ_k ΔM̃·1{lot k filled}]:
    /// Σ_k C_k (`reached_change`) plus the residual per filled lot.
    fn forecast_under(
        &self, action: &ScanAction, target_lots: i64, base: bool, work: &mut dyn SolverWork,
    ) -> Result<(FillMoments, f64)> {
        let mut moments = super::fill::TailMoments::default();
        let mut change = 0.0;
        for (index, row) in self.rows.iter().enumerate() {
            let (Some(aggressor), Some(channel)) = (row.aggressor, row.measure) else { continue };
            let generations = action.target.map(|(order, life)| (order, life, target_lots)).into_iter()
                .chain(action.alternate.map(|(order, lots)| (order, Life::AmendInFlight, lots)));
            for (order, life, quantity) in generations {
                if order.side != -aggressor || quantity <= 0
                    || !Self::at_or_inside(order.side, order.price, self.touch.bid_ticks, self.touch.ask_ticks)
                {
                    continue;
                }
                let weight = row.probability * self.standing(life, index)?.live;
                let tails = self.tails_under(channel, &order, row.elapsed_seconds, quantity, base, work)?;
                let residual = if base { 0.0 } else { self.fill_residual_ticks(order.side) };
                moments.add(weight, (1..=quantity as usize).map(|k| tails[k][0]));
                change += weight * (1..=quantity as usize)
                    .map(|k| Self::reached_change(row.carried_ticks, tails[k]) + residual * tails[k][0]).sum::<f64>();
            }
        }
        Ok((moments.finish(), change))
    }
}

/// Coverage of one live price × quantity scan (#407 K7): the prices whose
/// quantities were all valued, those excluded by a proven upper bound, and
/// those the decision deadline left unvalued.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScanCoverage {
    pub prices_valued: u32,
    pub prices_bounded: u32,
    pub prices_uncovered: u32,
    pub quantities_valued: u64,
    /// Candidate quantities left out because their reads cross closed
    /// classes far from every boundary (`inventory::FarValues`), among the
    /// `quantities_valued`: their share is this over that.
    pub cross_class_skipped: u64,
    pub elapsed_ns: u64,
    /// The post prices of each side without an order (0 the ask, 1 the bid).
    /// Counts only: nothing reads them to value or choose.
    pub posts: [PostSideCoverage; 2],
}

/// What became of one side's post prices in a live scan. `prices` is every
/// price generated; each is in exactly one of the other counts, or was left
/// out with a reason in `Decision::omissions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostSideCoverage {
    pub prices: u32,
    /// All legal quantities valued.
    pub valued: u32,
    /// Excluded by the proven upper bound (out of every row's reach).
    pub out_of_reach: u32,
    /// No legal quantity: the inventory room is below the venue minimum.
    pub no_legal_quantity: u32,
    /// Left unvalued by the deadline or the work budget.
    pub uncovered: u32,
}

/// A valued live command, before its plan is formed.
#[derive(Debug, Clone, Copy)]
enum LiveCommand {
    Cancel { order_id: u64 },
    Post { side: i8, price: i64, lots: i64 },
    Amend { order_id: u64, price: i64, total_lots: i64 },
}

/// A reference whose policy waits everywhere is evidence that no quote has
/// a positive advantage only when quotes were valued and lost: at least one
/// quote's cycle was valued (`ReferenceSolveReport::scanned_quotes` in the
/// scan, `materialized` at its own state, the evaluation of a source policy
/// included) and no stage was stopped by its time or resources
/// (`budget_stops`). Waiting
/// because every cycle was refused, none was generated, the queue law was
/// missing or the solve was cut short is no evidence about quotes: the live
/// decision is Unknown on it (the protective path only).
/// The sign of an action's advantage Â over the baseline, judged against
/// the bounded error ε of that action difference (R3 §7, §11). Â is read
/// directly as the difference of the two values, so whatever background
/// both share cancels before it is judged; ε bounds the difference, not
/// either value. Â ≤ 0 is no edge; 0 < Â ≤ ε cannot be signed
/// (`numerical_unresolved`); Â > ε is a positive edge with its ε.
#[derive(Debug, PartialEq)]
enum Signed {
    NotPositive,
    Unresolved,
    Positive(f64),
}

fn signed_advantage(advantage: f64, error: impl FnOnce() -> f64) -> Signed {
    if advantage <= 0.0 {
        return Signed::NotPositive;
    }
    let error = error();
    if advantage <= error { Signed::Unresolved } else { Signed::Positive(error) }
}

fn reference_not_cut_to_wait(control: &super::snapshot::ControlSnapshot) -> Result<()> {
    if let super::snapshot::ContinuationApproximation::LocalReview { solve, policy, .. } = &control.active_continuation().approximation
        && policy.iter().all(Option::is_none)
        && (solve.stopped_by_budget() || solve.scanned_quotes + solve.materialized == 0)
    {
        let counts = format!("{} scanned, {} valued at their state, {} refused{}", solve.scanned_quotes, solve.materialized,
            solve.refused_quotes, solve.queue_law_unavailable.as_deref().map_or(String::new(), |reason| format!(", no queue law: {reason}")));
        return Err(if solve.stopped_by_budget() {
            // Valued quotes lost, but a quote the stopped stages did not
            // value may win: the coverage is incomplete.
            format!("Unknown: the reference waits everywhere, but its solve was stopped at [{}], so its coverage of quotes is incomplete ({counts}): a quote not valued may win",
                solve.budget_stops.join(", "))
        } else {
            format!("Unknown: the reference waits everywhere without having valued a quote ({counts}): no evidence about quotes")
        });
    }
    Ok(())
}

/// Whether the published values reach every read of V a live decision at
/// `remaining` seconds left can make: its review, `review_seconds` (this
/// decision's own, ending by the publication's review end),
/// then the queue law's reads after it (`QueueServiceLaw::after_review_seconds`).
/// The publication covers them through its validity
/// (`InventoryPolicy::finite_horizon_values`); past it, at the end of that
/// validity, the decision is Unknown before any candidate is generated.
fn published_values_reach(
    values: &super::inventory::InventoryValues, queue_law: Option<&kernel::QueueServiceLaw>, remaining: f64,
    review_seconds: f64,
) -> Result<()> {
    let after = queue_law.and_then(kernel::QueueServiceLaw::after_review_seconds).unwrap_or(0.0);
    let low = (remaining - review_seconds - after).max(0.0);
    if !values.covers_times(low, remaining) {
        return Err(format!(
            "Unknown: the published values reach [{:.3}, …] s left, the live reads need [{low:.3}, {remaining:.3}]: the publication's validity is ending",
            values.first_node()));
    }
    Ok(())
}

/// Value the live actions at the current cut and choose (#407 K7):
/// `Q(a) = Σ_r π_r [R_r(a) + V(q', t − τ_r) + U(z')]` from the cut's public
/// rows under the point law, the point command and FIFO laws, the published
/// values V and the published queue service law for the queue value U of
/// every remainder: the value of the published continuation policy from the
/// order's state at the step's end to the no-order state
/// (`LiveScan::remainder_values`), the same policy and kernel the reference
/// values b and V with. The winner is the argmax of `Q(a) − Q(Keep/Wait)`
/// when that advantage exceeds the published value error, among commands that can be sent now (one
/// command per decision; the other side follows at the next decision).
/// Keep/Wait, Cancel and the empty sides' posts are valued first, then
/// amendments. Each price row is built once and all its legal quantities
/// follow from one scan; a price outside every row's reach is excluded by
/// its proven upper bound, and prices past the deadline are recorded as
/// uncovered.
#[allow(clippy::too_many_arguments)]
fn score_live_candidates(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    queue_law: Option<&kernel::QueueServiceLaw>,
    review_ns: u64,
    horizon: f64,
    working: &DesiredState,
    decision: &mut Decision,
    work: &mut dyn SolverWork,
    check_reachable: &dyn Fn(&DesiredState) -> Result<()>,
    quote_legal: &dyn Fn(&Plan, u64) -> Result<()>,
    revalue: Option<&CandidateKind>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let continuation = control.active_continuation();
    let boundary = &continuation.inventory_boundary;
    let values = control.inventory_values.as_ref();
    let constraints = &control.constraints;
    constraints.validate()?;
    let lots = inputs.inventory_lots;
    let lattice = *values.lots().first().ok_or("empty inventory lattice")?
        ..=*values.lots().last().ok_or("empty inventory lattice")?;
    let remaining_ns = continuation.operating_end_ns.checked_sub(inputs.now_ns)
        .ok_or("live decision follows the operating end")?;
    let remaining = remaining_ns as f64 / 1e9;
    published_values_reach(values, queue_law, remaining, horizon)?;
    reference_not_cut_to_wait(control)?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        touch: inputs.touch.clone(),
        horizon_seconds: horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        mark_variation: continuation.mark_variation()?,
        price_response: continuation.price_response(),
    };
    // The public first-arrival law of this cut, shared by every action.
    let mut review = kernel::InventoryReview::new(&probe, continuation.operating_end_ns, review_ns, work)?;
    // The review is cut at the first calendar boundary inside it (final
    // design §10): the operating end, and the opening of a Funding
    // settlement window still ahead. The kernel's truncated branch holds
    // the state to that boundary, and V(q, t − v) there is the calendar
    // value: the terminal one at the operating end, the one that carries
    // the settlement before a Funding window. The rows hold no inventory
    // inside a settlement window.
    let mut until = probe.horizon_seconds.min(remaining);
    for cash in boundary.funding.iter().filter(|cash| cash.remaining_seconds < remaining) {
        let opening = remaining - cash.earliest_remaining_seconds;
        if !(opening > 0.0) {
            return Err("Unknown: live review starts inside a Funding settlement window".into());
        }
        // Strictly before the window opens, in binary64.
        until = until.min(opening.next_down());
    }
    if !(until > 0.0) {
        return Err("Unknown: no review time remains before a calendar boundary".into());
    }
    let rows = review.live_point_rows_until(until, work)?;
    let clock = super::fill::CommandClock::of(&model.execution);
    let nodes = review.command_nodes(&clock, &rows, work)?;
    let review = &review;
    let review_ms = started.elapsed().as_secs_f64() * 1e3;
    let longest = rows.iter().map(|row| row.support_upper_seconds).fold(0.0, f64::max);
    // Without the published queue service law and its continuation no
    // order remainder has a value: never treat it as worthless.
    let law = queue_law.filter(|law| law.market_parameters_sha256 == review.market_parameters_sha256())
        .ok_or("Unknown: no published queue service law values order remainders")?;
    let resting: Vec<&OrderBelief> = inputs.orders.iter().filter(|order| order.remaining_lots > 0).collect();
    // The largest own order this cut can hold: the support and the
    // exchange cap bound it only above the funded gross domain.
    let own_lots = model.support.maximum_order_lots
        .min(inputs.contract.limits.max_quantity / inputs.lot_atoms)
        .min(i64::from(continuation.maximum_gross_lots));
    // The queue positions this cut needs the continuation to cover (ask,
    // bid): every resting order behind its belief, and a new order of the
    // largest quantity this side can post behind the others' lots at each
    // price it can be placed at (the covered levels in its passive range;
    // an empty level has none ahead). A side that can post nothing needs
    // only its resting orders.
    let mut need = [-1_i8, 1].map(|side| {
        let capacity = if side > 0 { inputs.bid_lots } else { inputs.ask_lots };
        let Some(new_lots) = capacity.map(|lots| lots.min(own_lots)).filter(|lots| *lots > 0) else { return 0 };
        let prices = passive_price_ticks(inputs, side);
        let levels = if side > 0 { &inputs.book.bids } else { &inputs.book.asks };
        levels.iter().filter_map(|(&price_atoms, _)| {
            let price = price_atoms / inputs.tick_atoms;
            (price_atoms % inputs.tick_atoms == 0 && prices.contains(&price)).then(|| others_depth_lots(inputs, side, price))?
        }).max().unwrap_or(0).saturating_add(new_lots)
    });
    for order in &resting {
        if let Some(belief) = &order.queue_ahead {
            let side = usize::from(order.side > 0);
            need[side] = need[side].max(belief.deepest().saturating_add(order.remaining_lots));
        }
    }
    // Carried in memory from the Learner; solved here, on the decision
    // worker, for a law read back from the WAL or a checkpoint, or deeper
    // when the cut needs positions the held table does not reach.
    let published = match review.queue_continuation_covering(law, need, work) {
        Ok(published) => published,
        Err(reason) if solver_resource_exhausted(&reason) => {
            decision.omissions.push(("queue-continuation".into(), format!("not extended to this cut's queues: {reason}")));
            review.queue_continuation(law, work)?
        }
        Err(reason) => return Err(reason),
    };
    // A resting order without a queue law at this cut cannot be kept on a
    // valuation; it is cancelled, and nothing else is decided until the
    // cancel is confirmed (one command per decision).
    // An order still entering its queue (its effect time, or the depth
    // update after it, has not arrived) gets its law from the next committed
    // messages: the decision waits for it (Unknown, no command).
    if resting.iter().any(|order| order.queue_ahead.is_none() && order.queue_entering) {
        return Err("Unknown: a resting order is still entering its queue".into());
    }
    let lawless = resting.iter().find_map(|order| match &order.queue_ahead {
        None => Some((*order, "resting order lost its queue law")),
        Some(belief) if !published.sides[usize::from(order.side > 0)].covers(belief.deepest().saturating_add(order.remaining_lots)) =>
            Some((*order, "resting order's queue lies beyond the queue continuation")),
        Some(_) => None,
    });
    if let Some((order, reason)) = lawless {
        if !inputs.cancel_allowed || inputs.request_headroom == 0 {
            return Err(format!("Unknown: {reason}, and no cancel can be sent at this cut").into());
        }
        let key = OrderKey { id: order.order_id, generation: order.generation };
        let candidate = Candidate {
            label: format!("protect-cancel-{}", order.order_id), kind: CandidateKind::Cancel { order_id: order.order_id },
            plan: Plan { commands: vec![Command { id: inputs.next_command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
            risk_increasing: false, requests: 1,
        };
        let desired = working.propose(inputs, &candidate)?;
        check_reachable(&desired)?;
        quote_legal(&candidate.plan, review_ns)?;
        if desired.plan_from(working, inputs, inputs.next_command_id)? != candidate.plan {
            return Err("protective cancel differs from its desired transition".into());
        }
        eprintln!("live scoring: {} (model missing: {reason})", candidate.label);
        decision.omissions.push(("queue-law".into(), format!("Unknown: {reason}")));
        decision.economic_qualification = EconomicQualification::QueueLawMissing;
        decision.choice = Choice::Candidate(decision.evaluated.len());
        decision.evaluated.push(Evaluated {
            candidate, value: None, score: Interval::point(0.0), elapsed_seconds: Interval::point(horizon), rows: 0,
            command_fill_forecast: None,
            forecast_label: None,
        });
        decision.desired_state = Some(desired);
        return Ok(());
    }
    // A resting remainder follows the Keep policy after the live review.
    // Its fills take V(q', t − τ) at their conditional mean fill times,
    // which lie within the tables' longest mean fill time
    // (`QueueContinuationLaw::fill_seconds`). Past the operating end V is
    // its terminal boundary. A Funding settlement inside that window is read
    // as V's own jump there (final design §10: the settlement pays on the
    // inventory held then, and the policy continues): the strip reads V
    // below a settlement node at its left limit (`PointValueStrip::value`),
    // and the jump of a value difference, the settlement cash of one lot,
    // is inside the strip's chord bound for a fill time on either side.
    let resting_lots: i64 = resting.iter().map(|order| order.remaining_lots).sum();
    // The inventories any action can reach through the step and the
    // remainder's later fills: every order and the largest new quantity.
    let reach = own_lots.saturating_mul(2).saturating_add(resting_lots);
    let window = lots.saturating_sub(reach).max(*lattice.start())..=lots.saturating_add(reach).min(*lattice.end());
    let after_review = published.fill_seconds.max(law.in_flight_seconds);
    let earliest = (remaining - longest - after_review).max(0.0);
    let strip = values.point_strip(window, earliest, remaining, work)?;
    let scan = LiveScan {
        review: &review,
        rows,
        continuation: published,
        pmfs: review.service_pmfs()?,
        removal: model.execution.queue_removal.as_ref(),
        beliefs: resting.iter().filter_map(|order| order.queue_ahead.clone().map(|belief| (belief,
            others_depth_lots(inputs, order.side, order.price_ticks)
                .or(order.queue_track.as_ref().and_then(|track| track.others_level_lots))))).collect(),
        queues: Default::default(),
        values: strip,
        clock,
        nodes,
        fill_residual: &model.execution.fill_price_residual,
        refusal_tail: Default::default(),
        contract: inputs.contract,
        touch: inputs.touch.clone(),
        inventory: lots,
        money_per_lot_tick: inputs.money_per_lot_tick,
        fee: super::reward::MakerFee::new(inputs.contract, inputs.now_ns)?,
        risk_weight: constraints.running_risk,
        request_weight: constraints.resources[super::reward::REQUESTS],
        capital_weight: constraints.resources[super::reward::CAPITAL_SECONDS],
        remaining,
        tails: Default::default(),
        reference_ticks: review.point_reference_ticks()?,
        capital: Default::default(),
        flights: Default::default(),
        curvatures: Default::default(),
    };
    let expected_seconds: f64 = scan.rows.iter().map(|row| row.probability * row.elapsed_seconds).sum();
    // The resting orders at their queue beliefs (final design §6): the
    // distribution the Core conditioned on the committed prints, removals
    // and fills (every one has one here, in `scan.beliefs` in this order).
    let mut orders = Vec::with_capacity(resting.len());
    for (index, order) in resting.iter().enumerate() {
        orders.push((*order, ScanOrder { side: order.side, price: order.price_ticks, queue: QueueRef::Held(index) }));
    }
    let other_than = |order_id: u64| orders.iter().find(|(order, _)| order.order_id != order_id)
        .map(|(order, scan)| (*scan, order.remaining_lots));
    // A new generation joins the back of its level: the others' displayed
    // lots there are ahead of it.
    let entry_queue = |side: i8, price: i64| -> Result<QueueRef> {
        others_depth_lots(inputs, side, price).map(QueueRef::Back)
            .ok_or_else(|| "Unknown: candidate price has no queue coverage".into())
    };

    // Baseline: Keep what rests, or Wait.
    let baseline = ScanAction {
        target: orders.first().map(|(_, order)| (*order, Life::Resting)),
        lots: orders.first().map_or(0..=0, |(order, _)| order.remaining_lots..=order.remaining_lots),
        alternate: None,
        concurrent: orders.get(1).map(|(order, scan)| (*scan, order.remaining_lots)),
        requests: 0.0,
    };
    // Far from every boundary a difference across closed classes is not
    // known (`inventory::FarValues`): a baseline that reads one leaves the
    // decision Unknown; a candidate that reads one is left out alone.
    if scan.values.crosses_class(inputs.inventory_lots.saturating_sub(resting_lots)..=inputs.inventory_lots.saturating_add(resting_lots)) {
        return Err("Unknown: the baseline reads a value difference across closed classes far from every boundary (no finite-horizon constant)".into());
    }
    let (keep_values, keep_reads, keep_spread) = scan.values(&baseline, work)?;
    let keep_q = *keep_values.first().ok_or("live baseline lacks a value")?;
    let keep_read = *keep_reads.first().ok_or("live baseline lacks a value")?;
    let keep_spread = *keep_spread.first().ok_or("live baseline lacks a value")?;
    decision.evaluated[0].candidate.label = if orders.is_empty() { "wait".into() } else { "keep".into() };
    decision.evaluated[0].elapsed_seconds = Interval::point(expected_seconds);
    if let Some((order, _)) = orders.first() {
        let other = orders.get(1).map(|(other, scan)| (other.order_id, *scan, other.remaining_lots));
        let other = other.filter(|(_, other, _)| other.side == -order.side);
        let (forecast, label) = scan.forecast_with_label(Some(order.order_id), other, &baseline, order.remaining_lots, work)?;
        decision.evaluated[0].command_fill_forecast = Some(forecast);
        decision.evaluated[0].forecast_label = label.unwrap_or_else(|reason| {
            decision.omissions.push(("forecast-label".into(), reason));
            None
        });
    }
    // A revaluation (#409 M4, final design §12/§17): the baseline and the
    // one action a frozen decision chose, on the same rows and laws as
    // above, built exactly as the scan below builds that action.
    if let Some(kind) = revalue {
        let held = |order_id: u64| orders.iter().find(|(order, _)| order.order_id == order_id)
            .ok_or_else(|| -> String { "Unknown: the revalued order does not rest at the cut".into() });
        let action = match *kind {
            CandidateKind::Keep => None,
            CandidateKind::Cancel { order_id } => {
                let (order, scan_order) = held(order_id)?;
                Some(ScanAction {
                    target: Some((*scan_order, Life::Cancelling)), lots: order.remaining_lots..=order.remaining_lots,
                    alternate: None, concurrent: other_than(order_id), requests: 1.0,
                })
            }
            CandidateKind::Post { side, price_ticks, lots } => Some(ScanAction {
                target: Some((ScanOrder { side, price: price_ticks, queue: entry_queue(side, price_ticks)? }, Life::Posted)),
                lots: lots..=lots, alternate: None,
                concurrent: orders.first().map(|(order, scan)| (*scan, order.remaining_lots)), requests: 1.0,
            }),
            CandidateKind::Amend { order_id, price_ticks, total_lots } => {
                let (order, scan_order) = held(order_id)?;
                let remaining = total_lots - order.filled_lots;
                Some(ScanAction {
                    target: Some((
                        ScanOrder { side: order.side, price: price_ticks, queue: entry_queue(order.side, price_ticks)? },
                        Life::Amended,
                    )),
                    lots: remaining..=remaining, alternate: Some((*scan_order, order.remaining_lots)),
                    concurrent: other_than(order_id), requests: 1.0,
                })
            }
        };
        let chosen = match action {
            Some(action) => *scan.values(&action, work)?.0.first().ok_or("revalued action lacks a value")?,
            None => keep_q,
        };
        decision.revaluation = Some([keep_q, chosen]);
        return Ok(());
    }
    let mut coverage = LiveScanCoverage { quantities_valued: 1, ..LiveScanCoverage::default() };
    // The ordering error of two action values (#407 K5/K6). Both read V
    // with weight one at the same row and successor time, so the error of
    // that read at the current inventory is common and cancels; what is
    // left is each action's reads away from it, which telescope into
    // adjacent differences V(n + 1) − V(n) (`LiveScan::branch_lots`): their
    // expected count, the action's expected fills (now and later, and two
    // per joint fill of a two-sided pair), times D, the bound on the error
    // of one difference over the inventories either can reach
    // (`PointValueStrip::step_error`: every bounded computation error of
    // one difference, the calendar's cells and truncation, the transient
    // after a boundary, the band, the chord, the long-run solve's forward
    // error and the rounding), plus once the command laws' discretization
    // d: each command share a row reads is within it (`ConfirmationLatency
    // Law::discretization`), so an action value moves by at most 2d times
    // its branch spread (`LiveScan::values`). Together they are ε, the
    // action difference's budget (R3 §7, §11): an advantage Â with
    // Â − ε ≤ 0 cannot be signed. It orders nothing and is recorded as
    // `numerical_unresolved`, not as no positive edge.
    let discretization = scan.clock.discretization().map_or(0.0, |laws| laws.iter().copied().fold(0.0, f64::max));
    let pair_error = |lots: i64, reads: f64, spread: f64| -> f64 {
        let reach = lots.saturating_add(resting_lots);
        scan.values.step_error(inputs.inventory_lots.saturating_sub(reach)..=inputs.inventory_lots.saturating_add(reach))
            * (reads + keep_read)
            + 2.0 * discretization * (spread + keep_spread)
    };
    let mut unresolved = 0usize;
    let mut positives: Vec<(f64, LiveCommand, f64)> = Vec::new();
    let mut best_q = keep_q;
    let mut slowest = std::time::Duration::ZERO;
    // Value one action over its quantity range within the deadline. A
    // false return stops the scan: the deadline or the work budget ended it.
    let mut value_action = |action: ScanAction, command: &dyn Fn(i64) -> Option<LiveCommand>,
                            label: &str, decision: &mut Decision, coverage: &mut LiveScanCoverage,
                            positives: &mut Vec<(f64, LiveCommand, f64)>, best_q: &mut f64, work: &mut dyn SolverWork| -> Result<bool> {
        if work.time_left().is_some_and(|left| left <= slowest) {
            coverage.prices_uncovered += 1;
            return Ok(false);
        }
        let begun = std::time::Instant::now();
        let result = (|| -> Result<_> {
            let refusal_seconds = if action.target.is_some_and(|(_, life)| life == Life::Posted) {
                *scan.refusal_tail.get_or_init(|| kernel::InventoryReview::post_refusal_tail_seconds(&scan.clock, &scan.rows, work))
                    .as_ref().map_err(Clone::clone)?
            } else {
                0.0
            };
            Ok((scan.values(&action, work)?, refusal_seconds))
        })();
        slowest = slowest.max(begun.elapsed());
        match result {
            Ok(((values, reads, spreads), refusal_seconds)) => {
                coverage.prices_valued += 1;
                coverage.quantities_valued += values.len() as u64;
                let others = action.alternate.map_or(0, |(_, lots)| lots) + action.concurrent.map_or(0, |(_, lots)| lots);
                for (((q, reads), spread), target_lots) in values.into_iter().zip(reads).zip(spreads).zip(action.lots.clone()) {
                    let Some(command) = command(target_lots) else { continue };
                    let reach = (target_lots + others).saturating_add(resting_lots);
                    if scan.values.crosses_class(inputs.inventory_lots.saturating_sub(reach)..=inputs.inventory_lots.saturating_add(reach)) {
                        coverage.cross_class_skipped += 1;
                        decision.omissions.push((format!("{label}-{target_lots}"),
                            "across closed classes far from every boundary: no finite-horizon constant".into()));
                        continue;
                    }
                    // The advantage at the least favourable end of the
                    // unresolved refusals' support (its reservation cost,
                    // the infimum over the support), then judged against
                    // the action difference's error ε (R3 §11).
                    let reserve = scan.refusal_reserve(&action, target_lots, refusal_seconds)?;
                    let advantage = q - keep_q - reserve;
                    *best_q = best_q.max((keep_q + advantage).next_down());
                    match signed_advantage(advantage, || pair_error(target_lots + others, reads, spread)) {
                        Signed::NotPositive => {}
                        Signed::Unresolved => unresolved += 1,
                        Signed::Positive(error) => {
                            reserve_solver_items::<(f64, LiveCommand, f64)>(work, 1)?;
                            positives.push((advantage, command, error));
                        }
                    }
                }
                Ok(true)
            }
            Err(reason) if solver_resource_exhausted(&reason) => {
                coverage.prices_uncovered += 1;
                decision.omissions.push((label.into(), reason));
                Ok(false)
            }
            Err(reason) => {
                decision.omissions.push((label.into(), reason));
                Ok(true)
            }
        }
    };

    let mut open = true;
    // Cancel each resting order (#407 K6/K7): one request; the order rests
    // and can fill at its queue until the cancel is effective, and the
    // queue continuation Keep holds for its remainder is lost.
    if inputs.cancel_allowed && inputs.request_headroom > 0 {
        for (order, scan_order) in &orders {
            let action = ScanAction {
                target: Some((*scan_order, Life::Cancelling)),
                lots: order.remaining_lots..=order.remaining_lots,
                alternate: None, concurrent: other_than(order.order_id), requests: 1.0,
            };
            let order_id = order.order_id;
            open = value_action(action, &|_| Some(LiveCommand::Cancel { order_id }), &format!("cancel-{order_id}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
            if !open { break; }
        }
    }
    // The reach of each side: a price neither at or inside the cut touch
    // nor at or inside its own side's touch after any row is never served
    // in the step or by its remainder's queue continuation.
    let reach_bid = scan.rows.iter().map(|row| row.bid_after_ticks).fold(inputs.touch.bid_ticks, i64::min);
    let reach_ask = scan.rows.iter().map(|row| row.ask_after_ticks).fold(inputs.touch.ask_ticks, i64::max);
    let reaches = |side: i8, price: i64| if side > 0 { price >= reach_bid } else { price <= reach_ask };
    // Posts on each empty side, the side that reduces inventory first. A
    // post out of reach fills nothing and its remainder is cancelled at the
    // next decision (−ν_r ≤ 0) while it spends a request and margin over the
    // step: Q ≤ Q(Keep/Wait).
    let mut occupied = [false; 2];
    for (order, _) in &orders {
        occupied[usize::from(order.side > 0)] = true;
    }
    let (post_rows, _) = post_rows(inputs, model, occupied, work)?;
    let first_side: i8 = if lots > 0 { -1 } else { 1 };
    for side in [first_side, -first_side] {
        if !open { break; }
        let room = if side > 0 {
            lattice.end().saturating_sub(inputs.reachable_inventory_lots[1])
        } else {
            inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
        };
        // Nearest the opposite side first.
        let mut side_rows: Vec<&PostRow> = post_rows.iter().filter(|row| row.side == side).collect();
        if side > 0 { side_rows.reverse(); }
        for row in side_rows {
            let post = usize::from(side > 0);
            coverage.posts[post].prices += 1;
            if !open {
                coverage.prices_uncovered += 1;
                coverage.posts[post].uncovered += 1;
                continue;
            }
            let maximum = row.max_lots.min(room);
            if !reaches(side, row.price) || maximum < row.minimum {
                coverage.prices_bounded += 1;
                if reaches(side, row.price) {
                    coverage.posts[post].no_legal_quantity += 1;
                } else {
                    coverage.posts[post].out_of_reach += 1;
                }
                continue;
            }
            let queue = match entry_queue(side, row.price) {
                Ok(queue) => queue,
                Err(reason) => {
                    decision.omissions.push((format!("post-{side}-{}", row.price), reason));
                    continue;
                }
            };
            let action = ScanAction {
                target: Some((ScanOrder { side, price: row.price, queue }, Life::Posted)),
                lots: row.minimum..=maximum,
                alternate: None,
                concurrent: orders.first().map(|(order, scan)| (*scan, order.remaining_lots)),
                requests: 1.0,
            };
            let price = row.price;
            let legal = |target_lots: i64| (row.certified || row.legal(inputs, target_lots).unwrap_or(false))
                .then_some(LiveCommand::Post { side, price, lots: target_lots });
            let (valued, uncovered) = (coverage.prices_valued, coverage.prices_uncovered);
            open = value_action(action, &legal, &format!("post-{side}-{price}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
            coverage.posts[post].valued += coverage.prices_valued - valued;
            coverage.posts[post].uncovered += coverage.prices_uncovered - uncovered;
        }
    }
    // Amendments of each resting order. The new generation joins the back
    // of its level (the venue requeues every Modify). Out of reach it fills
    // nothing and its remainder is cancelled at the next decision (−ν_r ≤ 0), so its
    // value is at most that of the in-flight old generation alone, with the
    // same request: when that bound does not exceed the best value already
    // found, no such amendment can win.
    for (order, scan_order) in &orders {
        let capacity = if order.side > 0 { inputs.bid_lots } else { inputs.ask_lots };
        let passive = passive_price_ticks(inputs, order.side);
        let (true, Some(_), Some(covered), true) = (inputs.amend_allowed, capacity, covered_price_ticks(inputs, order.side, &passive), inputs.request_headroom > 0)
        else { continue };
        let concurrent = other_than(order.order_id);
        let bound = scan.values(&ScanAction {
            target: None, lots: 0..=0, alternate: Some((*scan_order, order.remaining_lots)), concurrent, requests: 1.0,
        }, work).ok().and_then(|(values, _, _)| values.first().copied());
        let minimum_total = order.filled_lots.checked_add(1).ok_or("amend total overflow")?;
        let maximum_total = own_lots;
        let total = order.filled_lots.checked_add(order.remaining_lots).ok_or("amend total overflow")?;
        // Extra exposure the amendment may add, within the lattice.
        let room = if order.side > 0 {
            lattice.end().saturating_sub(inputs.reachable_inventory_lots[1])
        } else {
            inputs.reachable_inventory_lots[0].saturating_sub(*lattice.start())
        };
        let maximum_total = maximum_total.min(total.saturating_add(room));
        let mut prices: Vec<i64> = covered.collect();
        if order.side > 0 { prices.reverse(); }
        for price in prices {
            if !open {
                coverage.prices_uncovered += 1;
                continue;
            }
            work.charge(1)?;
            if !reaches(order.side, price) && bound.is_some_and(|bound| bound <= best_q) {
                coverage.prices_bounded += 1;
                continue;
            }
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("amend price overflow")?;
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?.max(minimum_total);
            if maximum_total < minimum { continue; }
            let queue = match entry_queue(order.side, price) {
                Ok(queue) => queue,
                Err(_) => continue,
            };
            let action = ScanAction {
                target: Some((ScanOrder { side: order.side, price, queue }, Life::Amended)),
                lots: minimum - order.filled_lots..=maximum_total - order.filled_lots,
                alternate: Some((*scan_order, order.remaining_lots)),
                concurrent,
                requests: 1.0,
            };
            let (order_id, filled, unchanged) = (order.order_id, order.filled_lots, (price == order.price_ticks).then_some(total));
            let legal = |remaining: i64| {
                let total_lots = remaining + filled;
                let atoms = total_lots.checked_mul(inputs.lot_atoms)?;
                (unchanged != Some(total_lots) && inputs.contract.limits.check(price_atoms, atoms, false).is_ok())
                    .then_some(LiveCommand::Amend { order_id, price, total_lots })
            };
            open = value_action(action, &legal, &format!("amend-{order_id}-{price}"),
                decision, &mut coverage, &mut positives, &mut best_q, work)?;
        }
    }

    // The winner: the largest positive advantage among commands that are
    // legal to send now, in descending advantage. Without one the baseline
    // stays (#407 K7): no command is sent for an advantage that is not
    // positive.
    work.charge(positives.len().saturating_mul(usize::BITS as usize))?;
    positives.sort_by(|a, b| b.0.total_cmp(&a.0));
    let command_id = inputs.next_command_id;
    let mut chosen = None;
    for (advantage, command, error) in positives {
        let candidate = match command {
            LiveCommand::Cancel { order_id } => {
                let key = orders.iter().find(|(order, _)| order.order_id == order_id)
                    .map(|(order, _)| OrderKey { id: order.order_id, generation: order.generation })
                    .ok_or("cancelled order left the cut")?;
                Candidate {
                    label: format!("cancel-{order_id}"), kind: CandidateKind::Cancel { order_id },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(), action: Action::Cancel { key } }] },
                    risk_increasing: false, requests: 1,
                }
            }
            LiveCommand::Post { side, price, lots: quote_lots } => {
                reserve_live_candidate_storage(work, 1)?;
                post_candidate(side, price, quote_lots, inputs.next_order_id, command_id)
            }
            LiveCommand::Amend { order_id, price, total_lots } => {
                let (order, _) = orders.iter().find(|(order, _)| order.order_id == order_id)
                    .ok_or("amended order left the cut")?;
                let key = OrderKey { id: order.order_id, generation: order.generation };
                let new_generation = key.generation.checked_add(1).ok_or("order generation overflow")?;
                Candidate {
                    label: format!("amend-{order_id}-{price}-{total_lots}"),
                    kind: CandidateKind::Amend { order_id, price_ticks: price, total_lots },
                    plan: Plan { commands: vec![Command { id: command_id, after_ack: Vec::new(),
                        action: Action::Amend { key, new_generation, price, total_lots } }] },
                    risk_increasing: true, requests: 1,
                }
            }
        };
        let label = candidate.label.clone();
        let legal = working.propose(inputs, &candidate).and_then(|desired| {
            check_reachable(&desired)?;
            quote_legal(&candidate.plan, review_ns)?;
            if desired.plan_from(working, inputs, command_id)? != candidate.plan {
                return Err("live command differs from its desired transition".into());
            }
            Ok(desired)
        });
        match legal {
            Ok(desired) => {
                chosen = Some((advantage, command, candidate, desired));
                decision.advantage = Some(AdvantageBound { advantage, error });
                break;
            }
            Err(reason) => decision.omissions.push((label, reason)),
        }
    }
    if coverage.cross_class_skipped > 0 {
        let share = coverage.cross_class_skipped as f64 / coverage.quantities_valued.max(1) as f64;
        decision.omissions.push(("cross-class".into(), format!(
            "{} of {} candidate quantities ({:.1} %) read a value difference across closed classes far from every boundary and were left out",
            coverage.cross_class_skipped, coverage.quantities_valued, share * 100.0)));
    }
    if unresolved > 0 {
        let error = scan.values.step_error(inputs.inventory_lots.saturating_sub(1)..=inputs.inventory_lots.saturating_add(1));
        decision.omissions.push(("numerical_unresolved".into(), format!(
            "{unresolved} positive advantages (less unresolved reservation costs) within their computation error ε (D {error:.3e} per adjacent value difference next to the inventory, {keep_read:.3e} differences read by the baseline, the command laws' discretization {discretization:.3e}): Â − ε ≤ 0, order nothing")));
    }
    let omitted = decision.omissions.len();
    coverage.elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    decision.evaluated_count = Some(usize::try_from(coverage.quantities_valued).unwrap_or(usize::MAX));
    decision.live_scan = Some(coverage);
    let Some((advantage, command, candidate, desired)) = chosen else {
        static LAST_WAIT_LOG_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if inputs.now_ns.saturating_sub(LAST_WAIT_LOG_NS.load(std::sync::atomic::Ordering::Relaxed)) >= 10_000_000_000 {
            LAST_WAIT_LOG_NS.store(inputs.now_ns, std::sync::atomic::Ordering::Relaxed);
            eprintln!("live scoring: {} Q {keep_q:.6} best, {} prices valued, {} bounded, {} uncovered, {} quantities, {omitted} omitted, review {review_ms:.2} ms, total {elapsed_ms:.2} ms",
                decision.evaluated[0].candidate.label, coverage.prices_valued, coverage.prices_bounded,
                coverage.prices_uncovered, coverage.quantities_valued);
        }
        return Ok(());
    };
    // The winner's first prediction, from the law that valued it, with
    // the resting order on the other side of the step.
    let other_order = |order_id: u64, side: i8| orders.iter()
        .find(|(order, _)| order.order_id != order_id && order.side == -side)
        .map(|(order, scan)| (order.order_id, *scan, order.remaining_lots));
    let side_of = |order_id: u64| orders.iter().find(|(order, _)| order.order_id == order_id).map_or(0, |(order, _)| order.side);
    let forecast = match command {
        LiveCommand::Cancel { order_id } => orders.iter().find(|(order, _)| order.order_id == order_id)
            .map(|(order, scan_order)| scan.forecast_with_label(Some(order_id), other_order(order_id, side_of(order_id)), &ScanAction {
                target: Some((*scan_order, Life::Cancelling)), lots: order.remaining_lots..=order.remaining_lots,
                alternate: None, concurrent: None, requests: 1.0,
            }, order.remaining_lots, work)).transpose()?,
        LiveCommand::Post { side, price, lots: quote_lots } => Some(scan.forecast_with_label(None, other_order(0, side), &ScanAction {
            target: Some((ScanOrder { side, price, queue: entry_queue(side, price)? }, Life::Posted)),
            lots: quote_lots..=quote_lots, alternate: None, concurrent: None, requests: 1.0,
        }, quote_lots, work)?),
        LiveCommand::Amend { order_id, price, total_lots } => orders.iter().find(|(order, _)| order.order_id == order_id)
            .map(|(order, scan_order)| -> Result<(FillMoments, std::result::Result<Option<ForecastLabel>, String>)> {
                let remaining = total_lots - order.filled_lots;
                scan.forecast_with_label(Some(order_id), other_order(order_id, side_of(order_id)), &ScanAction {
                    target: Some((ScanOrder { side: order.side, price, queue: entry_queue(order.side, price)? }, Life::Amended)),
                    lots: remaining..=remaining, alternate: Some((*scan_order, order.remaining_lots)),
                    concurrent: None, requests: 1.0,
                }, remaining, work)
            }).transpose()?,
    };
    let (forecast, forecast_label) = match forecast {
        Some((forecast, label)) => (Some(forecast), label.unwrap_or_else(|reason| {
            decision.omissions.push(("forecast-label".into(), reason));
            None
        })),
        None => (None, None),
    };
    eprintln!("live scoring: {} advantage {:.6} over {} (Q {keep_q:.6}), {} prices valued, {} bounded, {} uncovered, {} quantities, {omitted} omitted, review {review_ms:.2} ms, total {elapsed_ms:.2} ms",
        candidate.label, advantage, decision.evaluated[0].candidate.label, coverage.prices_valued, coverage.prices_bounded,
        coverage.prices_uncovered, coverage.quantities_valued);
    decision.economic_qualification = EconomicQualification::PositiveEstimatedAdvantage;
    decision.choice = Choice::Candidate(decision.evaluated.len());
    decision.evaluated.push(Evaluated {
        candidate,
        value: None,
        score: Interval::point(advantage),
        elapsed_seconds: Interval::point(expected_seconds),
        rows: scan.rows.len(),
        command_fill_forecast: forecast,
        forecast_label,
    });
    decision.desired_state = Some(desired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Signed, signed_advantage};

    /// R3 §17 "预算与相对误差": candidate B + 0.030 against the baseline
    /// B + 0.010 over a common background B. The advantage is checked
    /// directly as 0.020; with an action-difference error ≤ 0.005 it is
    /// selectable, with 0.025 it is recorded as numerical_unresolved. The
    /// background's own size and error never enter.
    #[test]
    fn a_shared_background_cancels_before_the_advantage_is_judged() {
        for background in [0.0_f64, 49.68, 1.0e6] {
            let advantage = (background + 0.030) - (background + 0.010);
            assert!((advantage - 0.020).abs() < 1e-9, "{background}: {advantage}");
            assert_eq!(signed_advantage(advantage, || 0.005), Signed::Positive(0.005));
            assert_eq!(signed_advantage(advantage, || 0.025), Signed::Unresolved);
        }
        assert_eq!(signed_advantage(0.0, || unreachable!()), Signed::NotPositive);
        assert_eq!(signed_advantage(-0.005, || unreachable!()), Signed::NotPositive);
    }
}
