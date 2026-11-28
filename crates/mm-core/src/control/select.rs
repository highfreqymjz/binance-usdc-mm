//! `Controller::select` (final design §9, §14.2): the legal active set at the
//! current cut, each candidate's one-step vector value under the published
//! continuation, the scalarized ranking against the no-request baseline,
//! and the decision or its `Unknown` reason. Hard protection, authorization
//! and venue legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::interval::Interval;
use super::kernel::{self, FundingTerm, KernelInput, KernelOrder};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::reward::ValueVector;
use super::snapshot::ControlSnapshot;
use super::space::MarketBins;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
pub struct ControlInputs<'a> {
    pub now_ns: u64,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub features: Vec<f64>,
    pub imbalance: f64,
    pub orders: Vec<OrderBelief>,
    /// Smallest and largest legal new lots on each side (min notional, LOT_SIZE,
    /// margin, mandate exposure), None when that side may not add risk.
    pub bid_lots: Option<(i64, i64)>,
    pub ask_lots: Option<(i64, i64)>,
    pub amend_allowed: bool,
    pub cancel_allowed: bool,
    pub money_per_lot_tick: f64,
    pub maker_fee_rate: f64,
    pub capital_money: f64,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Seconds until the next funding settlement and its rate, if known.
    pub funding: Option<(f64, f64)>,
    pub seconds_to_expiry: f64,
    pub next_order_id: u64,
    pub next_command_id: u64,
    /// The snapshot does not allow economic action but the independent
    /// identification authorization is live and the execution law is not
    /// identified (final design §11): the active set is the baseline, the
    /// cancels and the smallest legal post per side, ranked by the expected
    /// information about the fill outcome, not by economic value.
    pub identification_only: bool,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    pub candidate: Candidate,
    /// Paired one-step vector advantage over Keep for economic decisions.
    pub value: Option<ValueVector>,
    /// Economic advantage or identification information, per the decision mode.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// First index in the common action-before reduced state support.
    pub state_index: Option<usize>,
    /// All feasible indices when the action-before queue classes are ambiguous.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_support: Vec<usize>,
    /// Probability that the order the candidate posts or amends executes
    /// (at least partially) within the step; None for Keep and Cancel.
    pub fill_probability: Option<Interval>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// The no-request baseline (Keep): nothing beats it provably.
    Baseline,
    /// The index into `Decision::evaluated`.
    Candidate(usize),
    /// The ranking against the baseline is not resolved by the enclosures.
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    /// Economic snapshot identity or the independent identification mandate identity.
    pub basis_sha256: String,
    pub evaluated: Vec<Evaluated>,
    pub baseline: usize,
    pub choice: Choice,
    /// When the step is reviewed at the latest (ns).
    pub review_ns: u64,
    /// Candidates generated but not evaluated, with the reason.
    pub omissions: Vec<(String, String)>,
    pub horizon_seconds: f64,
    /// The choice was made under the identification authorization, by
    /// expected information about the fill outcome rather than by value.
    pub identification: bool,
}
impl Decision {
    pub fn chosen(&self) -> Option<&Evaluated> {
        match self.choice {
            Choice::Candidate(index) => self.evaluated.get(index),
            _ => None,
        }
    }
}

fn order_fill_probability(
    rows: &[kernel::StepRow],
    order: usize,
    conditional_price_match: bool,
) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for row in rows {
        if let Some(fill) = row
            .fills
            .iter()
            .find(|fill| fill.order == order && fill.lots.upper > 0.0)
        {
            let lower = if conditional_price_match && fill.lots.lower > 0.0 {
                row.probability.lower
            } else {
                0.0
            };
            total = total.add(Interval::new(lower, row.probability.upper)?)?;
        }
    }
    total.probability()
}

/// Sensitivity of the service model under matched-price observations.
/// This ranks identification attempts, whose observations must record the
/// match. It supplies no unconditional fill probability or operating gate.
fn fill_parameter_information(
    evaluator: &mut kernel::Evaluator,
    input: &KernelInput<'_>,
    order: usize,
) -> Result<f64> {
    const STEP: f64 = 0.25;
    let center = input.execution.service_fraction.midpoint();
    let lower = (center - STEP).max(0.0);
    let upper = (center + STEP).min(1.0);
    let mut law = (*input.execution).clone();
    law.service_fraction = Interval::point(lower);
    let low_input = KernelInput {
        execution: &law,
        ..(*input).clone()
    };
    let low = order_fill_probability(&evaluator.evaluate(&low_input)?, order, true)?;
    law.service_fraction = Interval::point(upper);
    let high_input = KernelInput {
        execution: &law,
        ..(*input).clone()
    };
    let high = order_fill_probability(&evaluator.evaluate(&high_input)?, order, true)?;
    let derivative = (high.lower - low.upper)
        .max(low.lower - high.upper)
        .max(0.0)
        / (upper - lower);
    // Bernoulli variance is at most 1/4. Use that bound for the information score.
    Ok(4.0 * derivative * derivative)
}

/// Generate the active set (final design §14.2): the baseline, every
/// cancel, and on each permitted side the posts at the external touch, one
/// tick inside it when the spread allows, and one level behind it, each
/// with the legal minimum, the legal maximum, the inventory-flattening lots
/// and the incumbent lots; and the amendments of each resting order to the
/// same prices.
pub fn active_set(inputs: &ControlInputs<'_>) -> Result<Vec<Candidate>> {
    let mut out = vec![Candidate {
        label: "keep".into(),
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    }];
    let mut command_id = inputs.next_command_id;
    let mut order_id = inputs.next_order_id;
    let mut next_command = || {
        let id = command_id;
        command_id += 1;
        id
    };
    if inputs.cancel_allowed {
        for order in inputs
            .orders
            .iter()
            .filter(|o| o.resting && !o.command_pending && o.remaining_lots > 0)
        {
            out.push(Candidate {
                label: format!("cancel-{}", order.order_id),
                kind: CandidateKind::Cancel {
                    order_id: order.order_id,
                },
                plan: Plan {
                    commands: vec![Command {
                        id: next_command(),
                        after_ack: Vec::new(),
                        action: Action::Cancel {
                            key: OrderKey {
                                id: order.order_id,
                                generation: order.generation,
                            },
                        },
                    }],
                },
                risk_increasing: false,
                requests: 1,
            });
        }
    }
    let spread = inputs.touch.spread_ticks();
    // Self-trade guard (final design §14.1): no post or amendment may price
    // across an own order of the other side, resting or pending.
    let own_best_ask = inputs
        .orders
        .iter()
        .filter(|o| o.side < 0 && o.remaining_lots > 0)
        .map(|o| o.price_ticks)
        .min();
    let own_best_bid = inputs
        .orders
        .iter()
        .filter(|o| o.side > 0 && o.remaining_lots > 0)
        .map(|o| o.price_ticks)
        .max();
    let crosses_own = |side: i8, price: i64| -> bool {
        if side > 0 {
            own_best_ask.is_some_and(|ask| price >= ask)
        } else {
            own_best_bid.is_some_and(|bid| price <= bid)
        }
    };
    for (side, legal) in [(1i8, inputs.bid_lots), (-1i8, inputs.ask_lots)] {
        let Some((min_lots, max_lots)) = legal else {
            continue;
        };
        if min_lots <= 0 || max_lots <= 0 || (!inputs.identification_only && max_lots < min_lots) {
            continue;
        }
        let touch = if side > 0 {
            inputs.touch.bid_ticks
        } else {
            inputs.touch.ask_ticks
        };
        let side_index = if side > 0 { 0 } else { 1 };
        let mut prices = vec![("join", touch)];
        if spread > 1 {
            prices.push(("improve", touch + i64::from(side)));
        }
        prices.push((
            "behind",
            touch - i64::from(side) * inputs.touch.next_gap_ticks[side_index],
        ));
        let flatten =
            (-inputs.inventory_lots).signum() == i64::from(side) && inputs.inventory_lots != 0;
        let mut lots = Vec::new();
        if !inputs.identification_only {
            lots.extend([min_lots, max_lots]);
            if flatten {
                lots.push(inputs.inventory_lots.abs().clamp(min_lots, max_lots));
            }
            for incumbent in inputs.orders.iter().filter(|o| o.side == side && o.remaining_lots > 0) {
                lots.push(incumbent.remaining_lots.clamp(min_lots, max_lots));
            }
            lots.sort_unstable();
            lots.dedup();
        }
        for (name, price) in &prices {
            if *price <= 0 || crosses_own(side, *price) {
                continue;
            }
            let identification_lots;
            let quantities = if inputs.identification_only {
                let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("post price overflow")?;
                let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
                if minimum > max_lots {
                    continue;
                }
                identification_lots = [minimum];
                &identification_lots[..]
            } else {
                &lots[..]
            };
            for &q in quantities {
                let id = order_id;
                order_id += 1;
                out.push(Candidate {
                    label: format!("post-{}-{name}-{q}", if side > 0 { "bid" } else { "ask" }),
                    kind: CandidateKind::Post {
                        side,
                        price_ticks: *price,
                        lots: q,
                    },
                    plan: Plan {
                        commands: vec![Command {
                            id: next_command(),
                            after_ack: Vec::new(),
                            action: Action::Post {
                                key: OrderKey { id, generation: 0 },
                                side,
                                price: *price,
                                lots: q,
                            },
                        }],
                    },
                    risk_increasing: true,
                    requests: 1,
                });
            }
        }
        if inputs.amend_allowed && !inputs.identification_only {
            for incumbent in inputs.orders.iter().filter(|o| {
                o.side == side && o.resting && !o.command_pending && o.remaining_lots > 0
            }) {
                for (name, price) in &prices {
                    if *price <= 0 || *price == incumbent.price_ticks || crosses_own(side, *price) {
                        continue;
                    }
                    let total = incumbent
                        .remaining_lots
                        .clamp(min_lots, max_lots)
                        .checked_add(incumbent.filled_lots)
                        .ok_or("amendment quantity overflow")?;
                    out.push(Candidate {
                        label: format!("amend-{}-{name}", incumbent.order_id),
                        kind: CandidateKind::Amend {
                            order_id: incumbent.order_id,
                            price_ticks: *price,
                            total_lots: total,
                        },
                        plan: Plan {
                            commands: vec![Command {
                                id: next_command(),
                                after_ack: Vec::new(),
                                action: Action::Amend {
                                    key: OrderKey {
                                        id: incumbent.order_id,
                                        generation: incumbent.generation,
                                    },
                                    new_generation: incumbent.generation + 1,
                                    price: *price,
                                    total_lots: total,
                                },
                            }],
                        },
                        risk_increasing: true,
                        requests: 1,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// The own orders the kernel sees under a candidate.
fn orders_under(
    inputs: &ControlInputs<'_>,
    candidate: &Candidate,
    effective_at: Option<f64>,
) -> Result<Vec<KernelOrder>> {
    let mut orders: Vec<KernelOrder> = inputs
        .orders
        .iter()
        .filter(|o| o.remaining_lots > 0)
        .map(|o| -> Result<KernelOrder> {
            Ok(KernelOrder {
                order_id: Some(o.order_id),
                side: o.side,
                price_ticks: o.price_ticks,
                remaining_lots: o.remaining_lots,
                ahead_lots: o
                    .queue_ahead_lots
                    .ok_or("active order has no queue coverage")?,
                // Pending placement can already be resting before its receipt.
                active_after_seconds: 0.0,
                inactive_from_seconds: None,
            })
        })
        .collect::<Result<_>>()?;
    let ahead_at = |side: i8, price: i64| -> Result<Interval> {
        let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("candidate price overflow")?;
        let lots = super::execution::covered_depth_lots(
            inputs.book, side, price_atoms, inputs.lot_atoms,
        ).ok_or("candidate price has no queue coverage")?;
        Interval::new(0.0, lots as f64)
    };
    let Some(latency) = effective_at else {
        return Ok(orders);
    };
    match &candidate.kind {
        CandidateKind::Keep => {}
        CandidateKind::Cancel { order_id } => {
            let order = orders
                .iter_mut()
                .find(|order| order.order_id == Some(*order_id))
                .ok_or("cancel targets no active order")?;
            order.inactive_from_seconds = Some(latency);
        }
        CandidateKind::Post {
            side,
            price_ticks,
            lots,
        } => orders.push(KernelOrder {
            order_id: None,
            side: *side,
            price_ticks: *price_ticks,
            remaining_lots: *lots,
            ahead_lots: ahead_at(*side, *price_ticks)?,
            active_after_seconds: latency,
            inactive_from_seconds: None,
        }),
        CandidateKind::Amend {
            order_id,
            price_ticks,
            total_lots,
        } => {
            let existing = orders
                .iter_mut()
                .find(|order| order.order_id == Some(*order_id))
                .ok_or("amendment targets no active order")?;
            existing.inactive_from_seconds = Some(latency);
            let side = existing.side;
            let already_filled = inputs
                .orders
                .iter()
                .find(|order| order.order_id == *order_id)
                .ok_or("amendment targets no authoritative order")?;
            let requested = total_lots.saturating_sub(already_filled.filled_lots);
            orders.push(KernelOrder {
                order_id: Some(*order_id),
                side,
                price_ticks: *price_ticks,
                remaining_lots: requested,
                ahead_lots: ahead_at(side, *price_ticks)?,
                active_after_seconds: latency,
                inactive_from_seconds: None,
            });
        }
    }
    Ok(orders)
}

/// Evaluate the active set and choose.
pub fn decide(
    inputs: &ControlInputs<'_>,
    model: &Model,
    snapshot: &ControlSnapshot,
) -> Result<Decision> {
    let model_sha256 = model.sha256()?;
    if snapshot.model_sha256 != model_sha256 {
        return Err("control snapshot belongs to another model".into());
    }
    if !snapshot.covers(inputs.now_ns) {
        return Err("control snapshot outside its validity".into());
    }
    let space = &snapshot.space;
    let rates = crate::joint::hawkes::Memory::rates_at(
        &model.market.parameters,
        &inputs.memory_h,
        &inputs.features,
    )?;
    let buy = model.market.channel_for_aggressor(1)?;
    let sell = model.market.channel_for_aggressor(-1)?;
    let market = space.market_index(
        inputs.imbalance,
        rates[buy],
        rates[sell],
        inputs.touch.spread_ticks(),
    )?;
    let representative = &space.representatives[market];
    if representative.observations == 0 {
        return Err("market state has no observed support".into());
    }
    let mut horizon = space.review_seconds.min(inputs.seconds_to_expiry);
    if let Some(proof) = &model.execution.qualification {
        if !model.execution.qualified_at(inputs.now_ns) {
            return Err("operating execution qualification is outside its validity".into());
        }
        horizon = horizon.min((proof.valid_until_ns - inputs.now_ns) as f64 / 1e9);
    }
    let mut funding_at_horizon = None;
    if let Some((seconds, rate)) = inputs.funding
        && seconds <= horizon
    {
        horizon = seconds;
        funding_at_horizon = Some(FundingTerm { rate });
    }
    if !horizon.is_finite() || horizon <= 0.0 {
        return Err("no review horizon remains before the authorization end".into());
    }
    let candidates = active_set(inputs)?;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    let classify = |orders: &[KernelOrder], side: i8, touch_ticks: i64| {
        space.classify(
            side,
            touch_ticks,
            orders
                .iter()
                .filter(|o| o.side == side && o.remaining_lots > 0)
                .map(|o| (o.price_ticks, o.ahead_lots)),
        )
    };
    let baseline_candidate = candidates
        .iter()
        .find(|candidate| matches!(candidate.kind, CandidateKind::Keep))
        .ok_or("active set has no Keep candidate")?;
    let starting_orders = orders_under(inputs, baseline_candidate, None)?;
    let inventory = space.inventory.position(inputs.inventory_lots)?.0;
    let mut state_support = Vec::new();
    let asks = classify(&starting_orders, -1, inputs.touch.ask_ticks);
    for bid_class in classify(&starting_orders, 1, inputs.touch.bid_ticks) {
        for ask_class in asks.clone() {
            state_support.push(space.index(&super::space::ReducedState {
                inventory, market, bid_class, ask_class,
            })?);
        }
    }
    let state_index = *state_support.first().ok_or("empty action-before state support")?;
    if state_support.len() == 1 {
        state_support.clear();
    }
    let probe = KernelInput {
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        features: &inputs.features,
        inventory_lots: inputs.inventory_lots,
        touch: inputs.touch.clone(),
        orders: starting_orders,
        horizon_seconds: horizon,
        funding_at_horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        maker_fee_rate: inputs.maker_fee_rate,
        mark_variance_ticks2_per_second: representative.mark_variance_ticks2_per_second,
        capital_money: inputs.capital_money,
        requests: 0.0,
    };
    let mut evaluator = kernel::Evaluator::new(&probe)?;
    for candidate in candidates {
        if candidate.requests > inputs.request_headroom {
            omissions.push((candidate.label.clone(), "request headroom".into()));
            continue;
        }
        let result = (|| -> Result<Evaluated> {
            let operation = match &candidate.kind {
                CandidateKind::Keep => None,
                CandidateKind::Post { .. } => Some(CommandOperation::Post),
                CandidateKind::Cancel { .. } => Some(CommandOperation::Cancel),
                CandidateKind::Amend { .. } => Some(CommandOperation::Amend),
            };
            if operation.is_some() && !model.execution.qualified_at(inputs.now_ns) {
                return Err("Unknown: command effects lack current execution qualification".into());
            }
            let orders = orders_under(inputs, &candidate, Some(0.0))?;
            let kernel_input = KernelInput {
                orders: orders.clone(),
                ..probe.clone()
            };
            let mut alternatives = vec![probe.clone(), kernel_input.clone()];
            if let CandidateKind::Amend { order_id, .. } = &candidate.kind {
                // The venue can cancel the old generation as the amendment outcome.
                let mut cancelled = probe.clone();
                cancelled.orders.retain(|order| order.order_id != Some(*order_id));
                alternatives.push(cancelled);
            }
            let partition = evaluator.evaluate_alternatives(&alternatives, true)?;
            let [keep_rows, rows, remaining_rows @ ..] = partition.as_slice() else {
                return Err("missing command branches".into());
            };
            if keep_rows.len() != rows.len() {
                return Err("candidate does not share Keep's public event partition".into());
            }
            // The order the candidate places or moves: the last pushed for a
            // post, the amended one for an amendment.
            let watched = match &candidate.kind {
                CandidateKind::Post { .. } => Some(orders.len() - 1),
                CandidateKind::Amend { order_id, .. } => {
                    orders.iter().rposition(|o| o.order_id == Some(*order_id))
                }
                _ => None,
            };
            let mut fill_probability = watched.map(|_| Interval::point(0.0));
            let mut value = ValueVector::zero();
            let mut elapsed = Interval::point(0.0);
            for (row_index, (keep, row)) in keep_rows.iter().zip(rows).enumerate() {
                if keep.probability != row.probability
                    || keep.time_support_seconds != row.time_support_seconds
                    || keep.event != row.event
                    || keep.trade_lot_support != row.trade_lot_support
                {
                    return Err("candidate does not share Keep's public event law".into());
                }
                elapsed = elapsed.add(row.elapsed_seconds.mul(row.probability)?)?;
                let Some(operation) = operation else {
                    continue;
                };
                let effect = model.execution.command_effect(operation, row)?;
                if let Some((index, total)) = watched.zip(fill_probability.as_mut())
                    && row.fills.iter().any(|fill| fill.order == index && fill.lots.upper > 0.0)
                {
                    let joint = effect.applied.mul(row.probability)?.probability()?;
                    // The public mark has not identified the execution price.
                    *total = total.add(Interval::new(0.0, joint.upper)?)?;
                }
                // Successor reduced state.
                let successor_rates = row.successor_rates(&kernel_input)?;
                let imbalance_bin = space.imbalance.bin(inputs.imbalance)?;
                let spread_bin = space.spread.bin((row.ask_after_ticks - row.bid_after_ticks) as f64)?;
                let mut successor_markets = Vec::new();
                let sell_bins = space.sell_rate.support(successor_rates[sell])?;
                for buy_rate in space.buy_rate.support(successor_rates[buy])? {
                    for sell_rate in sell_bins.clone() {
                        let market = space.market_index_from_bins(MarketBins {
                            imbalance: imbalance_bin, buy_rate, sell_rate, spread: spread_bin,
                        })?;
                        if space.representatives[market].observations == 0 {
                            return Err("successor market state has no observed support".into());
                        }
                        successor_markets.push(market);
                    }
                }
                let remaining = Interval::new(
                    (inputs.seconds_to_expiry - row.time_support_seconds.upper).max(0.0),
                    (inputs.seconds_to_expiry - row.time_support_seconds.lower).max(0.0),
                )?;
                let states = |event: &kernel::StepRow,
                              orders: &[KernelOrder]|
                 -> Result<Vec<(i64, usize, usize)>> {
                    let mut states = Vec::new();
                    for (inventory, orders) in event.successors(inputs.inventory_lots, orders)? {
                        let asks = classify(&orders, -1, event.ask_after_ticks);
                        for bid in classify(&orders, 1, event.bid_after_ticks) {
                            states.extend(asks.clone().map(|ask| (inventory, bid, ask)));
                        }
                    }
                    states.sort_unstable();
                    states.dedup();
                    Ok(states)
                };
                let continuation = |states: &[(i64, usize, usize)], market, time| -> Result<ValueVector> {
                    let mut value: Option<ValueVector> = None;
                    for &(inventory, bid, ask) in states {
                        let state =
                            snapshot.continuation(inventory, market, bid, ask, time)?;
                        value = Some(match value {
                            Some(previous) => previous.hull(&state)?,
                            None => state,
                        });
                    }
                    value.ok_or("empty successor support".into())
                };
                let keep_states = states(keep, &probe.orders)?;
                let compare = |action: &kernel::StepRow, input: &KernelInput<'_>| -> Result<ValueVector> {
                    let action_states = states(action, &input.orders)?;
                    let continuation_delta = if action_states == keep_states && action_states.len() == 1 {
                        snapshot.enclose_over_time(remaining, |time| {
                            for &market in &successor_markets {
                                continuation(&keep_states, market, time)?;
                            }
                            Ok(ValueVector::zero())
                        })?
                    } else {
                        let delta_at = |time| -> Result<ValueVector> {
                            let mut value: Option<ValueVector> = None;
                            for &market in &successor_markets {
                                let delta = continuation(&action_states, market, time)?
                                    .sub(&continuation(&keep_states, market, time)?)?;
                                value = Some(match value {
                                    Some(previous) => previous.hull(&delta)?,
                                    None => delta,
                                });
                            }
                            value.ok_or("empty successor market support".into())
                        };
                        snapshot.enclose_over_time(remaining, delta_at)?
                    };
                    kernel::paired_reward_delta(keep, &probe, action, input)?.add(&continuation_delta)
                };
                let mut branches = vec![(effect.rejected, ValueVector::zero())];
                if effect.applied.upper > 0.0 {
                    branches.push((effect.applied, compare(row, &kernel_input)?));
                }
                for (branch, input) in remaining_rows.iter().zip(&alternatives[2..]) {
                    let action = branch.get(row_index).ok_or("command branches differ in public support")?;
                    if action.probability != keep.probability
                        || action.time_support_seconds != keep.time_support_seconds
                        || action.event != keep.event
                        || action.trade_lot_support != keep.trade_lot_support
                    {
                        return Err("command branches differ in public support".into());
                    }
                    if effect.old_generation_terminated.upper > 0.0 {
                        branches.push((effect.old_generation_terminated, compare(action, input)?));
                    }
                }
                let step = ValueVector::conditional_mixture(&branches)?;
                value = value.add(&step.scale(row.probability)?)?;
            }
            // The request is spent at time zero, before any first arrival.
            let requests = &mut value.resources[super::reward::REQUESTS];
            *requests = requests.add(Interval::point(f64::from(candidate.requests)))?;
            let score = if matches!(candidate.kind, CandidateKind::Keep) {
                Interval::point(0.0)
            } else {
                snapshot.score(&value)?
            };
            Ok(Evaluated {
                candidate: candidate.clone(),
                value: Some(value),
                score,
                elapsed_seconds: elapsed,
                rows: rows.len(),
                state_index: Some(state_index),
                state_support: state_support.clone(),
                fill_probability: fill_probability.map(Interval::probability).transpose()?,
            })
        })();
        match result {
            Ok(item) => evaluated.push(item),
            Err(reason) => omissions.push((candidate.label.clone(), reason)),
        }
    }
    let baseline = evaluated
        .iter()
        .position(|e| matches!(e.candidate.kind, CandidateKind::Keep))
        .ok_or("the baseline could not be evaluated")?;
    let choice = {
        // Candidates that provably beat the baseline, best lower bound first.
        let mut beating: Vec<usize> = (0..evaluated.len())
            .filter(|i| *i != baseline && evaluated[*i].score.lower > 0.0)
            .collect();
        beating.sort_by(|a, b| {
            evaluated[*b]
                .score
                .lower
                .partial_cmp(&evaluated[*a].score.lower)
                .expect("finite scores")
                .then_with(|| {
                    let notional = |index: usize| {
                        evaluated[index].value.as_ref().map(|value| value.maker_notional.lower)
                    };
                    notional(*b).partial_cmp(&notional(*a)).expect("finite Maker notional")
                })
        });
        if let Some(&best) = beating.first() {
            Choice::Candidate(best)
        } else {
            let unresolved: Vec<&str> = evaluated
                .iter()
                .enumerate()
                .filter(|(i, e)| *i != baseline && e.score.upper > 0.0)
                .map(|(_, e)| e.candidate.label.as_str())
                .collect();
            if !omissions.is_empty() {
                Choice::Unknown(format!(
                    "{} candidate evaluations unavailable",
                    omissions.len()
                ))
            } else if unresolved.is_empty() {
                Choice::Baseline
            } else {
                Choice::Unknown(format!(
                    "ranking against the baseline unresolved for {}",
                    unresolved.join(", ")
                ))
            }
        }
    };
    let review_ns = inputs
        .now_ns
        .checked_add((horizon * 1e9).ceil() as u64)
        .ok_or("review clock overflow")?;
    let review_ns = model.execution.qualification.as_ref()
        .map_or(review_ns, |proof| review_ns.min(proof.valid_until_ns));
    Ok(Decision {
        now_ns: inputs.now_ns,
        model_sha256,
        basis_sha256: snapshot.sha256()?,
        evaluated,
        baseline,
        choice,
        review_ns,
        omissions,
        horizon_seconds: horizon,
        identification: false,
    })
}

/// Rank authorized probes using only the local fill-information statistic.
pub(crate) fn identify(
    inputs: &ControlInputs<'_>,
    model: &Model,
    basis_sha256: String,
    review_ns: u64,
    admits: impl Fn(&Plan) -> Result<bool>,
) -> Result<Decision> {
    let horizon_seconds = review_ns.checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0).ok_or("identification review elapsed")? as f64 / 1e9;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    let mut best: Option<(usize, f64)> = None;
    for candidate in active_set(inputs)? {
        if !matches!(candidate.kind, CandidateKind::Keep | CandidateKind::Post { .. }) {
            continue;
        }
        let is_post = matches!(candidate.kind, CandidateKind::Post { .. });
        if is_post && (candidate.requests > inputs.request_headroom || !admits(&candidate.plan)?) {
            omissions.push((candidate.label.clone(), "identification quote gate, authorization or budget".into()));
            continue;
        }
        let result = (|| -> Result<(f64, usize)> {
            if !is_post {
                return Ok((0.0, 0));
            }
            let orders = orders_under(inputs, &candidate, Some(0.0))?;
            let index = orders.len().checked_sub(1).ok_or("identification probe has no order")?;
            let probe = KernelInput {
                law: &model.market,
                execution: &model.execution,
                memory_h: &inputs.memory_h,
                features: &inputs.features,
                inventory_lots: inputs.inventory_lots,
                touch: inputs.touch.clone(),
                orders,
                horizon_seconds,
                funding_at_horizon: None,
                money_per_lot_tick: inputs.money_per_lot_tick,
                maker_fee_rate: inputs.maker_fee_rate,
                // Only fill events are read from the kernel in this statistic.
                mark_variance_ticks2_per_second: Interval::point(0.0),
                capital_money: inputs.capital_money,
                requests: 0.0,
            };
            let mut evaluator = kernel::Evaluator::new(&probe)?;
            let rows = evaluator.evaluate(&probe)?.len();
            Ok((fill_parameter_information(&mut evaluator, &probe, index)?, rows))
        })();
        match result {
            Ok((gain, rows)) => {
                if gain > 0.0 && best.is_none_or(|(_, current)| gain > current) {
                    best = Some((evaluated.len(), gain));
                }
                evaluated.push(Evaluated {
                    candidate,
                    value: None,
                    score: Interval::point(gain),
                    elapsed_seconds: Interval::new(0.0, horizon_seconds)?,
                    rows,
                    state_index: None,
                    state_support: Vec::new(),
                    fill_probability: None,
                });
            }
            Err(reason) => omissions.push((candidate.label.clone(), reason)),
        }
    }
    let choice = match best {
        Some((index, _)) => Choice::Candidate(index),
        None if !omissions.is_empty() => Choice::Unknown("no admissible informative identification probe".into()),
        None => Choice::Baseline,
    };
    Ok(Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256,
        evaluated,
        baseline: 0,
        choice,
        review_ns,
        omissions,
        horizon_seconds,
        identification: true,
    })
}
