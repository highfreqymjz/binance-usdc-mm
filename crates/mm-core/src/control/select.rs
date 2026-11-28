//! `Controller::select` (final design §9, §14.2): the legal active set at the
//! current cut, each candidate's one-step vector value under the published
//! continuation, the scalarized ranking against the no-request baseline,
//! and the decision or its `Unknown` reason. Hard protection, authorization
//! and venue legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::interval::Interval;
use super::kernel::{self, FundingTerm, KernelInput, KernelOrder};
use super::market::Touch;
use super::model::Model;
use super::reward::ValueVector;
use super::snapshot::ControlSnapshot;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
pub struct ControlInputs {
    pub now_ns: u64,
    pub inventory_lots: i64,
    pub touch: Touch,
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
    Cancel { order_id: u64 },
    Post { side: i8, price_ticks: i64, lots: i64 },
    Amend { order_id: u64, price_ticks: i64, total_lots: i64 },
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
    /// E[r − g τ + H_T(t′, s′)] − H_T(t, s): the one-step vector value.
    pub value: ValueVector,
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Reduced state index of the current state under the candidate.
    pub state_index: usize,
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
    pub snapshot_sha256: String,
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

/// Generate the active set (final design §14.2): the baseline, every
/// cancel, and on each permitted side the posts at the external touch, one
/// tick inside it when the spread allows, and one level behind it, each
/// with the legal minimum, the legal maximum, the inventory-flattening lots
/// and the incumbent lots; and the amendments of each resting order to the
/// same prices.
pub fn active_set(inputs: &ControlInputs) -> Result<Vec<Candidate>> {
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
        for order in inputs.orders.iter().filter(|o| o.resting && !o.command_pending && o.remaining_lots > 0) {
            out.push(Candidate {
                label: format!("cancel-{}", order.order_id),
                kind: CandidateKind::Cancel { order_id: order.order_id },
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
        if min_lots <= 0 || max_lots < min_lots {
            continue;
        }
        let touch = if side > 0 { inputs.touch.bid_ticks } else { inputs.touch.ask_ticks };
        let side_index = if side > 0 { 0 } else { 1 };
        let mut prices = vec![("join", touch)];
        if spread > 1 {
            prices.push(("improve", touch + i64::from(side)));
        }
        prices.push((
            "behind",
            touch - i64::from(side) * inputs.touch.next_gap_ticks[side_index],
        ));
        let flatten = (-inputs.inventory_lots).signum() == i64::from(side)
            && inputs.inventory_lots != 0;
        let mut lots = vec![min_lots, max_lots];
        if flatten {
            lots.push(inputs.inventory_lots.abs().clamp(min_lots, max_lots));
        }
        for incumbent in inputs.orders.iter().filter(|o| o.side == side && o.remaining_lots > 0) {
            lots.push(incumbent.remaining_lots.clamp(min_lots, max_lots));
        }
        lots.sort_unstable();
        lots.dedup();
        if inputs.identification_only {
            // One identification order of the smallest legal size.
            lots = vec![min_lots];
        }
        for (name, price) in &prices {
            if *price <= 0 || crosses_own(side, *price) {
                continue;
            }
            for &q in &lots {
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
            for incumbent in inputs
                .orders
                .iter()
                .filter(|o| o.side == side && o.resting && !o.command_pending && o.remaining_lots > 0)
            {
                for (name, price) in &prices {
                    if *price <= 0 || *price == incumbent.price_ticks || crosses_own(side, *price) {
                        continue;
                    }
                    let total = incumbent.remaining_lots.clamp(min_lots, max_lots);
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
fn orders_under(inputs: &ControlInputs, model: &Model, candidate: &Candidate) -> Result<Vec<KernelOrder>> {
    let latency = model.execution.activation_latency_seconds.midpoint();
    let mut orders: Vec<KernelOrder> = inputs
        .orders
        .iter()
        .filter(|o| o.remaining_lots > 0)
        .map(|o| KernelOrder {
            order_id: Some(o.order_id),
            side: o.side,
            price_ticks: o.price_ticks,
            remaining_lots: o.remaining_lots,
            ahead_lots: o.queue_ahead_lots,
            active_after_seconds: if o.resting { 0.0 } else { latency },
        })
        .collect();
    let ahead_at = |side: i8, price: i64| -> Interval {
        let side_index = if side > 0 { 0 } else { 1 };
        let touch = if side > 0 { inputs.touch.bid_ticks } else { inputs.touch.ask_ticks };
        if price == touch {
            Interval::point(inputs.touch.depth_lots[side_index] as f64)
        } else if (side > 0 && price > touch) || (side < 0 && price < touch) {
            Interval::point(0.0)
        } else {
            let next = touch - i64::from(side) * inputs.touch.next_gap_ticks[side_index];
            if price == next {
                Interval::point(inputs.touch.next_depth_lots[side_index] as f64)
            } else {
                // Deeper than the displayed coverage: unknown, enclosed by
                // the displayed depth of the two levels at least.
                Interval::new(
                    0.0,
                    (inputs.touch.depth_lots[side_index] + inputs.touch.next_depth_lots[side_index]) as f64,
                )
                .unwrap_or(Interval::point(0.0))
            }
        }
    };
    match &candidate.kind {
        CandidateKind::Keep => {}
        CandidateKind::Cancel { order_id } => {
            // The cancel takes effect after the latency; until then the
            // order can still execute. The kernel does not model the race
            // inside the step: the cancelled order is removed and the
            // residual execution risk is reported through the elapsed
            // enclosure of the row (a cancel row has no fill).
            orders.retain(|o| o.order_id != Some(*order_id));
        }
        CandidateKind::Post { side, price_ticks, lots } => orders.push(KernelOrder {
            order_id: None,
            side: *side,
            price_ticks: *price_ticks,
            remaining_lots: *lots,
            ahead_lots: ahead_at(*side, *price_ticks),
            active_after_seconds: latency,
        }),
        CandidateKind::Amend { order_id, price_ticks, total_lots } => {
            let Some(existing) = orders.iter_mut().find(|o| o.order_id == Some(*order_id)) else {
                return Err("amendment targets no resting order".into());
            };
            existing.price_ticks = *price_ticks;
            existing.remaining_lots = *total_lots;
            existing.ahead_lots = ahead_at(existing.side, *price_ticks);
            existing.active_after_seconds = latency;
        }
    }
    Ok(orders)
}

/// Evaluate the active set and choose.
pub fn decide(inputs: &ControlInputs, model: &Model, snapshot: &ControlSnapshot) -> Result<Decision> {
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
    let market = space.market_index(inputs.imbalance, rates[buy], rates[sell], inputs.touch.spread_ticks())?;
    let representative = &space.representatives[market];
    let mut horizon = space.review_seconds.min(inputs.seconds_to_expiry);
    let mut funding_at_horizon = None;
    if let Some((seconds, rate)) = inputs.funding
        && seconds <= horizon
    {
        horizon = seconds.max(1e-3);
        funding_at_horizon = Some(FundingTerm { rate });
    }
    if !horizon.is_finite() || horizon <= 0.0 {
        return Err("no review horizon remains before the authorization end".into());
    }
    let remaining_after = (inputs.seconds_to_expiry - horizon).max(0.0);
    let candidates = active_set(inputs)?;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    let classify = |orders: &[KernelOrder], side: i8, touch_ticks: i64| -> usize {
        space.classify(
            side,
            touch_ticks,
            orders
                .iter()
                .filter(|o| o.side == side && o.remaining_lots > 0)
                .map(|o| (o.price_ticks, o.ahead_lots)),
        )
    };
    for candidate in candidates {
        if candidate.requests > inputs.request_headroom {
            omissions.push((candidate.label.clone(), "request headroom".into()));
            continue;
        }
        let result = (|| -> Result<Evaluated> {
            let orders = orders_under(inputs, model, &candidate)?;
            let current_state = super::space::ReducedState {
                inventory: space.inventory.position(inputs.inventory_lots)?.0,
                market,
                bid_class: classify(&orders, 1, inputs.touch.bid_ticks),
                ask_class: classify(&orders, -1, inputs.touch.ask_ticks),
            };
            let current = snapshot.continuation(
                inputs.inventory_lots,
                market,
                current_state.bid_class,
                current_state.ask_class,
                inputs.seconds_to_expiry,
            )?;
            let kernel_input = KernelInput {
                law: &model.market,
                execution: &model.execution,
                memory_h: &inputs.memory_h,
                features: &inputs.features,
                inventory_lots: inputs.inventory_lots,
                touch: inputs.touch.clone(),
                orders: orders.clone(),
                horizon_seconds: horizon,
                funding_at_horizon,
                money_per_lot_tick: inputs.money_per_lot_tick,
                maker_fee_rate: inputs.maker_fee_rate,
                mark_variance_ticks2_per_second: representative.mark_variance_ticks2_per_second,
                capital_money: inputs.capital_money,
                requests: f64::from(candidate.requests),
            };
            let rows = kernel::evaluate(&kernel_input)?;
            // The order the candidate places or moves: the last pushed for a
            // post, the amended one for an amendment.
            let watched = match &candidate.kind {
                CandidateKind::Post { .. } => Some(orders.len() - 1),
                CandidateKind::Amend { order_id, .. } => {
                    orders.iter().position(|o| o.order_id == Some(*order_id))
                }
                _ => None,
            };
            let mut fill_probability = watched.map(|_| Interval::point(0.0));
            let mut value = ValueVector::zero();
            let mut elapsed = Interval::point(0.0);
            for row in &rows {
                if let (Some(index), Some(total)) = (watched, fill_probability.as_mut())
                    && row.fills.iter().any(|fill| fill.order == index && fill.lots.upper > 0.0)
                {
                    *total = total.add(row.probability)?;
                }
                // Successor reduced state.
                let successor_rates = crate::joint::hawkes::Memory::rates_at(
                    &model.market.parameters,
                    &row.memory_after,
                    &inputs.features,
                )?;
                let successor_market = space.market_index(
                    inputs.imbalance,
                    successor_rates[buy],
                    successor_rates[sell],
                    row.ask_after_ticks - row.bid_after_ticks,
                )?;
                let mut orders_after = orders.clone();
                for fill in &row.fills {
                    orders_after[fill.order].remaining_lots =
                        (orders_after[fill.order].remaining_lots - fill.lots.midpoint().round() as i64).max(0);
                }
                for order in &mut orders_after {
                    order.active_after_seconds = 0.0;
                }
                let successor = snapshot.continuation(
                    row.inventory_after_lots.clamp(
                        -space.inventory.maximum_lots(),
                        space.inventory.maximum_lots(),
                    ),
                    successor_market,
                    classify(&orders_after, 1, row.bid_after_ticks),
                    classify(&orders_after, -1, row.ask_after_ticks),
                    remaining_after,
                )?;
                let step = row
                    .reward
                    .sub(&snapshot.gain.scale(row.elapsed_seconds)?)?
                    .add(&successor.sub(&current)?)?;
                value = value.add(&step.scale(row.probability)?)?;
                elapsed = elapsed.add(row.elapsed_seconds.mul(row.probability)?)?;
            }
            let score = snapshot.score(&value)?;
            Ok(Evaluated {
                candidate: candidate.clone(),
                value,
                score,
                elapsed_seconds: elapsed,
                rows: rows.len(),
                state_index: space.index(&current_state)?,
                fill_probability: fill_probability.map(|p| p.probability()).transpose()?,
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
    let baseline_score = evaluated[baseline].score;
    let choice = if inputs.identification_only {
        // Expected information about the fill outcome of one smallest legal
        // post (final design §11, the low-dimensional approximation): the
        // Bernoulli entropy of its fill probability. A post whose outcome is
        // already (nearly) certain identifies nothing.
        let entropy = |p: f64| -> f64 {
            if p <= 0.0 || p >= 1.0 {
                0.0
            } else {
                -(p * p.ln() + (1.0 - p) * (1.0 - p).ln())
            }
        };
        let mut best: Option<(usize, f64)> = None;
        for (i, item) in evaluated.iter().enumerate() {
            if !matches!(item.candidate.kind, CandidateKind::Post { .. }) {
                continue;
            }
            let Some(p) = item.fill_probability else {
                continue;
            };
            let gain = entropy(p.midpoint());
            if gain > 0.0 && best.is_none_or(|(_, current)| gain > current) {
                best = Some((i, gain));
            }
        }
        match best {
            Some((i, _)) => Choice::Candidate(i),
            None => Choice::Baseline,
        }
    } else {
        // Candidates that provably beat the baseline, best lower bound first.
        let mut beating: Vec<usize> = (0..evaluated.len())
            .filter(|i| *i != baseline && evaluated[*i].score.lower > baseline_score.upper)
            .collect();
        beating.sort_by(|a, b| {
            evaluated[*b]
                .score
                .lower
                .partial_cmp(&evaluated[*a].score.lower)
                .expect("finite scores")
        });
        if let Some(&best) = beating.first() {
            Choice::Candidate(best)
        } else {
        let unresolved: Vec<&str> = evaluated
            .iter()
            .enumerate()
            .filter(|(i, e)| *i != baseline && e.score.upper > baseline_score.upper)
            .map(|(_, e)| e.candidate.label.as_str())
            .collect();
        if unresolved.is_empty() {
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
    Ok(Decision {
        now_ns: inputs.now_ns,
        model_sha256,
        snapshot_sha256: snapshot.sha256()?,
        evaluated,
        baseline,
        choice,
        review_ns,
        omissions,
        horizon_seconds: horizon,
        identification: inputs.identification_only,
    })
}
