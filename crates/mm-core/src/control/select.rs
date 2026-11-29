//! Legal reference actions, inventory-policy rows, published-action execution,
//! and identification probes. Hard protection, authorization and venue
//! legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::{ConditionalFillForecast, FillContext, FillMoments, OrderForecast};
use super::interval::Interval;
use super::inventory::{InventoryQuery, InventoryState};
use super::kernel::{self, CommandTransition, KernelInput, KernelOrder, RestingAge};
use super::market::Touch;
use super::model::{CommandEffect, CommandGeometry, CommandOperation, Model};
use super::reward::{MixtureScratch, REQUESTS, ValueVector, conditional_interval_mixture};
use super::snapshot::LocalContinuation;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub now_ns: u64,
    pub inventory_lots: i64,
    pub touch: Touch,
    pub book: &'a crate::facts::Book,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub memory_h: Vec<Vec<f64>>,
    pub memory_error_by_decay: Vec<f64>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    /// Every command identity that still owns an order, including waiting commands.
    pub(crate) unresolved_order_ids: std::collections::BTreeSet<u64>,
    pub(crate) reachable_inventory_lots: [i64; 2],
    pub(crate) own_price_bounds: Vec<(i8, i64)>,
    /// Reports or commands whose quantity cannot yet be allocated to an order.
    pub(crate) unallocated_execution: bool,
    /// Additional lot capacity before checking the price-specific rules.
    pub bid_lots: Option<i64>,
    pub ask_lots: Option<i64>,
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
    /// The independent identification authorization is active (final design §11).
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
    /// Paired vector advantage for Keep and the selected economic action, or
    /// when a joint outstanding-execution bound requires vector scoring.
    pub value: Option<ValueVector>,
    /// Economic advantage or identification information, per the decision mode.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Next public step for the observed resting orders or an identification probe.
    pub resting_forecasts: Vec<OrderForecast>,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
    /// Value of the target active quote versus leaving it absent, including
    /// queue-conditioned residuals and one request but before command races.
    pub reference_fifo_value: Option<Interval>,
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
    /// The economically selected resting inventory obligations, before venue execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_state: Option<DesiredState>,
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

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        let chosen = self.chosen().ok_or("execution plan requires a chosen candidate")?;
        if self.identification {
            return Ok(chosen.candidate.plan.clone());
        }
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

fn order_forecast(input: &KernelInput<'_>, rows: &[kernel::StepRow], index: usize) -> Result<(OrderForecast, u64)> {
    let order = &input.orders[index];
    let mut probability = Vec::with_capacity(rows.len());
    let mut lots = Vec::with_capacity(rows.len());
    let mut markout = Vec::with_capacity(rows.len());
    let mut calibrated_rows = 0;
    let mut conditional = Vec::new();
    let mut evidence_until_ns = u64::MAX;
    let mark_support = input.mark_support_ticks.sub(Interval::point(input.touch.mark_ticks as f64))?;
    for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
        let moments = row.fill_moments(index, order.remaining_lots)?;
        if let Some(key) = row.fill_key(input, index)? {
            if row.has_calibrated_execution_for(index) {
                let evidence = input.execution.fill_cell(key, input.now_ns)
                    .ok_or("calibrated row has no current fill evidence")?;
                evidence_until_ns = evidence_until_ns.min(evidence.valid_until_ns);
            }
            conditional.push(ConditionalFillForecast {
                key,
                trade_lot_support: row.trade_lot_support,
                moments,
                structural_fill_tails: row.structural_fill_tails(index).unwrap_or_default().to_vec(),
            });
        } else if row.has_calibrated_execution_for(index) {
            return Err("calibrated row has no fill key".into());
        }
        probability.push((row.probability, moments.probability));
        lots.push((row.probability, moments.lots));
        calibrated_rows += usize::from(row.has_calibrated_execution_for(index));
        let joint = match moments.lot_mark_ticks {
            Some(joint) => joint,
            None => moments.lots.mul(mark_support)?,
        };
        markout.push((row.probability, joint));
    }
    let expected_lots = conditional_interval_mixture(&lots)?.clamp(0.0, order.remaining_lots as f64)?;
    let lot_mark_ticks = (calibrated_rows > 0).then(|| conditional_interval_mixture(&markout)).transpose()?;
    let mark_ticks_given_fill = lot_mark_ticks.filter(|_| expected_lots.lower > 0.0)
        .map(|joint| joint.div_positive(expected_lots)?.clamp(mark_support.lower, mark_support.upper)).transpose()?;
    Ok((OrderForecast {
        order: order.key.clone(),
        context: FillContext::new(&input.touch, order, &input.law.features, input.features)?,
        price_ticks: order.price_ticks,
        moments: FillMoments {
            probability: conditional_interval_mixture(&probability)?.probability()?,
            lots: expected_lots,
            lot_mark_ticks,
        },
        mark_ticks_given_fill,
        calibrated_rows,
        conditional,
    }, evidence_until_ns))
}

/// Information in a structural matched-price probe, comparing the two
/// endpoints of the current service support as equally weighted hypotheses.
/// The endpoint experiment is a ranking diagnostic.
fn fill_parameter_information(
    evaluator: &mut kernel::Evaluator,
    input: &KernelInput<'_>,
    order: usize,
) -> Result<f64> {
    let support = input.execution.service_fraction;
    if support.lower == support.upper {
        return Ok(0.0);
    }
    let mut law = (*input.execution).clone();
    law.fill_cells.clear();
    law.service_fraction = Interval::point(support.lower);
    let low_input = KernelInput {
        execution: &law,
        ..(*input).clone()
    };
    let low = order_fill_probability(&evaluator.evaluate(&low_input)?, order, true)?;
    law.service_fraction = Interval::point(support.upper);
    let high_input = KernelInput {
        execution: &law,
        ..(*input).clone()
    };
    let high = order_fill_probability(&evaluator.evaluate(&high_input)?, order, true)?;
    let separation = high.sub(low)?.lower.max(low.sub(high)?.lower).max(0.0);
    // Pinsker applied to each Bernoulli law against their midpoint mixture.
    Ok(0.5 * separation.powi(2))
}

/// Structural probe prices from covered depth and legal price boundaries.
fn identification_prices(
    inputs: &ControlInputs<'_>,
    side: i8,
    opposite_own_tick: Option<i64>,
) -> std::collections::BTreeSet<i64> {
    let mut prices = std::collections::BTreeSet::new();
    let Some(coverage) = inputs.book.coverage.as_ref() else { return prices; };
    let tick = inputs.tick_atoms;
    let limits = &inputs.contract.limits;
    let ceiling_tick = |atoms: i64| atoms.div_euclid(tick) + i64::from(atoms.rem_euclid(tick) != 0);
    let (mut low, mut high, levels) = if side > 0 {
        let opposite = opposite_own_tick.map_or(inputs.touch.ask_ticks, |own| own.min(inputs.touch.ask_ticks));
        (ceiling_tick(coverage.bid_floor), opposite.saturating_sub(1), &inputs.book.bids)
    } else {
        let opposite = opposite_own_tick.map_or(inputs.touch.bid_ticks, |own| own.max(inputs.touch.bid_ticks));
        (opposite.saturating_add(1), coverage.ask_ceiling / tick, &inputs.book.asks)
    };
    low = low.max(1).max(ceiling_tick(limits.min_price));
    if limits.max_price > 0 {
        high = high.min(limits.max_price / tick);
    }
    if low > high {
        return prices;
    }
    prices.extend([low, high]);
    let own_prices = inputs.orders.iter().filter(|order| order.side == side && order.remaining_lots > 0)
        .map(|order| order.price_ticks);
    for price in levels.keys().map(|atoms| atoms / tick).chain(own_prices) {
        if (low..=high).contains(&price) {
            prices.insert(price);
            if price > low {
                prices.insert(price - 1);
            }
            if price < high {
                prices.insert(price + 1);
            }
        }
    }
    prices
}

/// Generate the supported active set and independent identification probes.
pub(crate) fn active_set(
    inputs: &ControlInputs<'_>, model: &Model,
) -> Result<Vec<Candidate>> {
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
            .filter(|o| o.resting && !o.command_pending && !inputs.unresolved_order_ids.contains(&o.order_id) && o.remaining_lots > 0)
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
        .own_price_bounds
        .iter()
        .filter(|(side, _)| *side < 0)
        .map(|(_, price)| *price)
        .min();
    let own_best_bid = inputs
        .own_price_bounds
        .iter()
        .filter(|(side, _)| *side > 0)
        .map(|(_, price)| *price)
        .max();
    let crosses_own = |side: i8, price: i64| -> bool {
        if side > 0 {
            own_best_ask.is_some_and(|ask| price >= ask)
        } else {
            own_best_bid.is_some_and(|bid| price <= bid)
        }
    };
    for (side, capacity) in [(1i8, inputs.bid_lots), (-1i8, inputs.ask_lots)] {
        let Some(max_lots) = capacity else { continue; };
        let touch = if side > 0 { inputs.touch.bid_ticks } else { inputs.touch.ask_ticks };
        let mut evidence_by_price = std::collections::BTreeMap::<i64, Vec<FillContext>>::new();
        if inputs.identification_only {
            if max_lots == 0 {
                continue;
            }
            let opposite_own_tick = if side > 0 { own_best_ask } else { own_best_bid };
            evidence_by_price.extend(
                identification_prices(inputs, side, opposite_own_tick).into_iter()
                    .map(|price| (price, Vec::new())),
            );
        } else {
            for cell in &model.execution.fill_cells {
                let context = cell.key.context;
                if cell.valid_until_ns <= inputs.now_ns || context.spread_ticks != spread || context.quote.side != side
                {
                    continue;
                }
                let offset = context.quote.passive_offset_ticks;
                let price = if side > 0 { touch.checked_sub(offset) } else { touch.checked_add(offset) };
                if let Some(price) = price {
                    evidence_by_price.entry(price).or_default().push(context);
                }
            }
        }
        for (price, evidence) in evidence_by_price {
            if price <= 0 || crosses_own(side, price)
                || (side > 0 && price >= inputs.touch.ask_ticks)
                || (side < 0 && price <= inputs.touch.bid_ticks)
            {
                continue;
            }
            let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
            let Some(ahead) = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms) else {
                continue;
            };
            let minimum = inputs.contract.minimum_post_lots(price_atoms)?;
            let query_context = FillContext::new(
                &inputs.touch,
                &super::kernel::KernelOrder {
                    key: crate::joint::control::OrderKey { id: 0, generation: 0 },
                    side, price_ticks: price, remaining_lots: max_lots,
                    ahead_lots: Interval::point(ahead as f64),
                    resting_age: super::kernel::RestingAge::Entry,
                },
                &model.market.features, &inputs.features,
            )?;
            let shared_maximum = evidence.iter().filter(|context| {
                context.shares_service_domain(query_context)
            }).map(|context| context.quote.remaining_lots)
                .max().unwrap_or(0).min(model.support.maximum_order_lots);
            let post_maximum = if inputs.identification_only { minimum } else { shared_maximum };
            let post_sizes = minimum..=post_maximum.min(max_lots);
            for q in post_sizes.filter(|&q| q >= minimum && q <= max_lots) {
                let atoms = q.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
                if !inputs.contract.capabilities.post_only
                    || inputs.contract.limits.check(price_atoms, atoms, false).is_err()
                {
                    continue;
                }
                let id = order_id;
                order_id = order_id.checked_add(1).ok_or("order id overflow")?;
                out.push(post_candidate(side, price, q, id, next_command()));
            }
            if inputs.amend_allowed && !inputs.identification_only {
                for incumbent in inputs.orders.iter().filter(|o| {
                    o.side == side && o.resting && !o.command_pending && !inputs.unresolved_order_ids.contains(&o.order_id) && o.remaining_lots > 0
                }) {
                    let maximum = shared_maximum
                        .min(max_lots.saturating_add(incumbent.remaining_lots))
                        .min(model.support.maximum_order_lots.saturating_sub(incumbent.filled_lots));
                    for lots in 1..=maximum {
                        if (price == incumbent.price_ticks && lots == incumbent.remaining_lots)
                            || lots.saturating_sub(incumbent.remaining_lots) > max_lots
                        {
                            continue;
                        }
                        let total = lots.checked_add(incumbent.filled_lots).ok_or("amendment quantity overflow")?;
                        let atoms = total.checked_mul(inputs.lot_atoms).ok_or("amendment quantity overflow")?;
                        if total > model.support.maximum_order_lots
                            || inputs.contract.limits.check(price_atoms, atoms, false).is_err()
                        {
                            continue;
                        }
                        out.push(Candidate {
                            label: format!("amend-{}-{price}-{lots}", incumbent.order_id),
                            kind: CandidateKind::Amend {
                                order_id: incumbent.order_id,
                                price_ticks: price,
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
                                        new_generation: incumbent.generation.checked_add(1).ok_or("order generation overflow")?,
                                        price,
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
    }
    Ok(out)
}

/// The own orders the kernel sees under a candidate.
fn resting_orders(inputs: &ControlInputs<'_>) -> Result<Vec<KernelOrder>> {
    inputs.orders.iter().filter(|order| order.resting && !order.command_pending
        && !inputs.unresolved_order_ids.contains(&order.order_id) && order.remaining_lots > 0)
        .map(|order| {
            Ok(KernelOrder {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
                ahead_lots: order.queue_ahead_lots.ok_or("active order has no queue coverage")?,
                resting_age: order.confirmed_resting_since_ns
                    .and_then(|since| inputs.now_ns.checked_sub(since))
                    .map_or(RestingAge::Unknown, RestingAge::Confirmed),
            })
        })
        .collect()
}

fn resting_lots(orders: &[KernelOrder], maximum: i64) -> Result<[u64; 2]> {
    let mut resting = [0_u64; 2];
    for order in orders {
        if order.remaining_lots > maximum {
            return Err("Unknown: order outside model support".into());
        }
        let side = match order.side {
            1 => 0,
            -1 => 1,
            _ => return Err("invalid successor order side".into()),
        };
        let lots = u64::try_from(order.remaining_lots).map_err(|_| "negative order quantity")?;
        resting[side] = resting[side].checked_add(lots).ok_or("resting quantity overflow")?;
    }
    Ok(resting)
}

fn command_transition(inputs: &ControlInputs<'_>, candidate: &Candidate) -> Result<CommandTransition> {
    let requested = |key: OrderKey, side: i8, price: i64, lots: i64| -> Result<KernelOrder> {
        let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("candidate price overflow")?;
        let ahead = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms)
            .ok_or("candidate price has no queue coverage")?;
        Ok(KernelOrder {
            key, side, price_ticks: price, remaining_lots: lots,
            ahead_lots: Interval::new(0.0, ahead as f64)?,
            resting_age: RestingAge::Entry,
        })
    };
    let action = &candidate.plan.commands.first().ok_or("candidate has no command")?.action;
    Ok(match action {
        Action::Post { key, side, price, lots } => CommandTransition {
            operation: CommandOperation::Post,
            previous: None,
            requested: Some(requested(key.clone(), *side, *price, *lots)?),
        },
        Action::Cancel { key } => CommandTransition {
            operation: CommandOperation::Cancel,
            previous: Some(key.clone()),
            requested: None,
        },
        Action::Amend { key, new_generation, price, total_lots } => {
            let previous = inputs.orders.iter()
                .find(|order| order.order_id == key.id && order.generation == key.generation && order.resting)
                .ok_or("amendment targets no matching resting generation")?;
            let remaining = total_lots.checked_sub(previous.filled_lots)
                .filter(|&lots| lots > 0).ok_or("amendment has no requested residual")?;
            CommandTransition {
                operation: CommandOperation::Amend,
                previous: Some(key.clone()),
                requested: Some(requested(OrderKey { id: key.id, generation: *new_generation },
                    previous.side, *price, remaining)?),
            }
        }
        Action::Reduce { .. } => return Err("reduce has no passive command race".into()),
    })
}

/// Assemble the reference rows from one committed cut without sending.
pub(crate) fn inventory_reference_rows(
    inputs: &ControlInputs<'_>,
    model: &Model,
    continuation: &LocalContinuation,
    lattice: &std::ops::RangeInclusive<i64>,
    lots: i64,
    candidates: &[&Candidate],
    horizon_seconds: f64,
    waiting_capital: f64,
    command_capital_upper: f64,
    disposal: &ValueVector,
    review: &mut Option<kernel::InventoryReviewKernel>,
    work: &mut usize,
) -> Result<(InventoryState, Vec<InventoryState>)> {
    let fee_rounding_scale = inputs.contract.fee_schedule.as_ref()
        .filter(|fees| fees.usable_at(inputs.now_ns / 1_000_000))
        .ok_or("Unknown: reference cycle lacks a current fee schedule")?.rounding_scale;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        mark_support_ticks: Interval::new(
            model.support.minimum_mark_ticks as f64,
            model.support.maximum_mark_ticks as f64,
        )?,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        memory_error_by_decay: &inputs.memory_error_by_decay,
        features: &inputs.features,
        inventory_lots: lots,
        touch: inputs.touch.clone(),
        // Inventory continuation is the no-resting-order reference baseline.
        // Actual orders are valued separately by LocalContinuation so their
        // residual value is not counted again in H(q).
        orders: Vec::new(),
        horizon_seconds,
        funding_at_horizon: None,
        money_per_lot_tick: inputs.money_per_lot_tick,
        maker_fee_rate: inputs.maker_fee_rate,
        mark_variance_ticks2_per_second: continuation.mark_variance_ticks2_per_second,
        capital_money: waiting_capital,
        requests: 0.0,
    };
    if review.is_none() {
        *review = Some(kernel::InventoryReviewKernel::new(&probe, work)?);
    }
    let review = review.as_mut().ok_or("reference market review unavailable")?;
    let waiting = review.waiting_state(lots, waiting_capital, disposal.clone(), work)?;
    let command_probe = KernelInput { capital_money: command_capital_upper, requests: 1.0, ..probe };
    let mut alternatives = Vec::new();
    // A pending order command or execution report that cannot be assigned to
    // an order changes executable quantity and the command/event joint law.
    // Keep the inventory-only waiting continuation, but do not qualify a new
    // quote from a cut whose executable obligations are incomplete.
    if inputs.unallocated_execution || !inputs.unresolved_order_ids.is_empty() {
        return Ok((waiting, alternatives));
    }
    for &candidate in candidates {
        if !matches!(candidate.kind, CandidateKind::Post { .. }) {
            return Err("inventory-only reference cycle requires a new quote".into());
        }
        let command = command_transition(inputs, candidate)?;
        match kernel::command_inventory_state(
            &command_probe, review, &command, continuation, fee_rounding_scale,
            lattice, disposal.clone(), work,
        ) {
            Ok(mut state) => {
                if let CandidateKind::Post { side, price_ticks, lots: quote_lots } = &candidate.kind {
                    state.reference_action = Some(super::inventory::ReferenceQuote {
                        inventory_lots: lots,
                        side: *side,
                        price_ticks: *price_ticks,
                        lots: *quote_lots,
                        improvement_per_second: Interval::point(0.0),
                        ranking_margin_per_second: None,
                    });
                }
                alternatives.push(state);
            }
            Err(reason) if reason.starts_with("Unknown:") => {}
            Err(reason) => return Err(reason),
        }
    }
    Ok((waiting, alternatives))
}

fn post_candidate(side: i8, price: i64, lots: i64, order_id: u64, command_id: u64) -> Candidate {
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

fn supported_reference_post(
    inputs: &ControlInputs<'_>, model: &Model, side: i8, price: i64, lots: i64,
) -> Result<bool> {
    let (capacity, passive) = match side {
        1 => (inputs.bid_lots, price < inputs.touch.ask_ticks),
        -1 => (inputs.ask_lots, price > inputs.touch.bid_ticks),
        _ => return Ok(false),
    };
    if inputs.identification_only || price <= 0 || lots <= 0 || !passive
        || !inputs.contract.capabilities.post_only
        || capacity.is_none_or(|maximum| lots > maximum)
        || lots > model.support.maximum_order_lots
        || inputs.own_price_bounds.iter().any(|&(own_side, own_price)| {
            if side > 0 { own_side < 0 && price >= own_price }
            else { own_side > 0 && price <= own_price }
        })
    {
        return Ok(false);
    }
    let price_atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
    let Some(ahead) = super::execution::covered_depth_lots(inputs.book, side, price_atoms, inputs.lot_atoms) else {
        return Ok(false);
    };
    let quantity_atoms = lots.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
    if lots < inputs.contract.minimum_post_lots(price_atoms)?
        || inputs.contract.limits.check(price_atoms, quantity_atoms, false).is_err()
    {
        return Ok(false);
    }
    let query = FillContext::new(
        &inputs.touch,
        &KernelOrder {
            key: OrderKey { id: inputs.next_order_id, generation: 0 },
            side,
            price_ticks: price,
            remaining_lots: lots,
            ahead_lots: Interval::point(ahead as f64),
            resting_age: RestingAge::Entry,
        },
        &model.market.features,
        &inputs.features,
    )?;
    Ok(model.execution.fill_cells.iter().any(|cell| {
        inputs.now_ns < cell.valid_until_ns
            && lots <= cell.key.context.quote.remaining_lots
            && cell.key.context.shares_service_domain(query)
    }))
}

/// Evaluate only the published target and single commands on working orders.
/// The public first-step law and inventory lookup are shared across candidates.
pub(crate) fn follow_reference(
    inputs: &ControlInputs<'_>,
    model: &Model,
    control: &super::snapshot::ControlSnapshot,
    review_ns: u64,
    target: Option<&super::inventory::ReferenceQuote>,
    quote_legal: impl Fn(&Plan) -> Result<()>,
) -> Result<Decision> {
    let working = DesiredState::at_cut(inputs);
    let horizon = review_ns.checked_sub(inputs.now_ns).filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")? as f64 / 1e9;
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: control.sha256()?,
        evaluated: vec![Evaluated {
            candidate: Candidate {
                label: "keep".into(), kind: CandidateKind::Keep,
                plan: Plan::default(), risk_increasing: false, requests: 0,
            },
            value: None, score: Interval::point(0.0),
            elapsed_seconds: Interval::new(0.0, horizon)?, rows: 0,
            resting_forecasts: Vec::new(), command_fill_forecast: None,
            reference_fifo_value: None,
        }],
        baseline: 0, choice: Choice::Baseline, desired_state: Some(working.clone()),
        review_ns, omissions: Vec::new(), horizon_seconds: horizon, identification: false,
    };
    let comparison = (|| -> Result<()> {
        if inputs.unallocated_execution || !inputs.unresolved_order_ids.is_empty()
            || inputs.orders.iter().any(|order| order.remaining_lots > 0 && (!order.resting || order.command_pending))
        {
            return Err("outstanding execution requires reconciliation".into());
        }
        if inputs.funding.is_some_and(|(seconds, _)| seconds <= horizon) {
            return Err("reference review crosses a Funding settlement".into());
        }
        let mut candidates = Vec::new();
        let mut same_side = false;
        for order in inputs.orders.iter().filter(|order| order.remaining_lots > 0) {
            let key = OrderKey { id: order.order_id, generation: order.generation };
            let single = |action| Plan { commands: vec![Command {
                id: inputs.next_command_id, after_ack: Vec::new(), action,
            }] };
            if inputs.cancel_allowed {
                candidates.push(Candidate {
                    label: format!("cancel-{}", order.order_id),
                    kind: CandidateKind::Cancel { order_id: order.order_id },
                    plan: single(Action::Cancel { key: key.clone() }),
                    risk_increasing: false, requests: 1,
                });
            }
            let Some(target) = target.filter(|target| target.side == order.side) else { continue };
            same_side = true;
            if !inputs.amend_allowed || (target.price_ticks == order.price_ticks && target.lots == order.remaining_lots) {
                continue;
            }
            let total_lots = order.filled_lots.checked_add(target.lots).ok_or("amendment total overflow")?;
            let new_generation = order.generation.checked_add(1).ok_or("amendment generation overflow")?;
            candidates.push(Candidate {
                label: format!("amend-{}-{}-{}", order.order_id, target.price_ticks, target.lots),
                kind: CandidateKind::Amend { order_id: order.order_id, price_ticks: target.price_ticks, total_lots },
                plan: single(Action::Amend { key, new_generation, price: target.price_ticks, total_lots }),
                risk_increasing: true, requests: 1,
            });
        }
        if let Some(target) = target.filter(|_| !same_side) {
            if supported_reference_post(inputs, model, target.side, target.price_ticks, target.lots)? {
                candidates.push(post_candidate(target.side, target.price_ticks, target.lots,
                    inputs.next_order_id, inputs.next_command_id));
            } else {
                decision.omissions.push(("post".into(), "reference post outside current quote support".into()));
            }
        }
        if candidates.is_empty() && working.orders.is_empty() {
            return Ok(());
        }
        let fees = inputs.contract.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(inputs.now_ns / 1_000_000))
            .ok_or("live comparison lacks a current fee schedule")?;
        let fee_quantum = 10_f64.powi(-i32::from(fees.rounding_scale)).next_up();
        let continuation = &control.continuation;
        let probe = KernelInput {
            now_ns: inputs.now_ns,
            mark_support_ticks: Interval::new(model.support.minimum_mark_ticks as f64,
                model.support.maximum_mark_ticks as f64)?,
            law: &model.market, execution: &model.execution,
            memory_h: &inputs.memory_h, memory_error_by_decay: &inputs.memory_error_by_decay,
            features: &inputs.features, inventory_lots: inputs.inventory_lots,
            touch: inputs.touch.clone(), orders: resting_orders(inputs)?, horizon_seconds: horizon,
            funding_at_horizon: None, money_per_lot_tick: inputs.money_per_lot_tick,
            maker_fee_rate: inputs.maker_fee_rate,
            mark_variance_ticks2_per_second: continuation.mark_variance_ticks2_per_second,
            capital_money: inputs.capital_money, requests: 0.0,
        };
        let rows = kernel::evaluate(&probe)?;
        decision.evaluated[0].rows = rows.len();
        decision.evaluated[0].resting_forecasts = (0..probe.orders.len())
            .map(|index| order_forecast(&probe, &rows, index).map(|(forecast, _)| forecast))
            .collect::<Result<Vec<_>>>()?;
        if candidates.is_empty() {
            return Ok(());
        }
        if inputs.request_headroom == 0 {
            return Err("no economic request headroom".into());
        }
        let mut inventory = InventoryQuery::new(&control.inventory_values);
        let remaining = |elapsed: Interval| {
            Interval::point(inputs.seconds_to_expiry).sub(elapsed)?.clamp(0.0, inputs.seconds_to_expiry)
        };
        let mut step = |row: &kernel::StepRow, orders: &[KernelOrder], position: i64| -> Result<ValueVector> {
            let residuals = orders.iter().enumerate().map(|(index, order)| {
                let filled = row.fills.iter().find(|fill| fill.order == index)
                    .map_or(Interval::point(0.0), |fill| fill.lots);
                (order, order.remaining_lots - filled.upper.ceil() as i64,
                    order.remaining_lots - filled.lower.floor() as i64)
            }).collect::<Vec<_>>();
            let resting = resting_lots(orders, model.support.maximum_order_lots)?;
            let fills = row.signed_fill_bounds(orders)?;
            let (value, _) = continuation.evaluate_fill_range(&mut inventory, position, resting, fills,
                &residuals, remaining(row.time_support_seconds)?)?;
            let mut reward = row.reward.clone();
            let rounding = row.fills.iter().map(|fill| fill.lots.upper).sum::<f64>() * fee_quantum;
            reward.profit = reward.profit.add(Interval::new(-rounding, rounding)?)?;
            reward.add(&value)
        };
        let keep = rows.iter().map(|row| {
            let branches = row.realizations(&probe)?.into_iter().map(|(mass, execution)| {
                Ok((mass, step(&execution, &probe.orders, probe.inventory_lots)?))
            }).collect::<Result<Vec<_>>>()?;
            ValueVector::conditional_mixture(&branches)
        }).collect::<Result<Vec<_>>>()?;
        let mut score_scratch = MixtureScratch::default();
        let mut best_score = 0.0;
        for candidate in candidates {
            let result = (|| -> Result<(DesiredState, ValueVector, Interval)> {
                quote_legal(&candidate.plan)?;
                let command = command_transition(inputs, &candidate)?;
                let previous = command.previous(&probe.orders)?;
                let requested = command.requested_at_cut(&probe.orders)?;
                let closed = probe.orders.iter().filter(|order| Some(&order.key) != command.previous.as_ref())
                    .cloned().collect::<Vec<_>>();
                let geometry = CommandGeometry::at_touch(&probe.touch, previous, command.requested.as_ref())?;
                let mut request = ValueVector::zero();
                request.resources[REQUESTS] = Interval::point(1.0);
                let path_bound = continuation.evaluate_unsettled(probe.inventory_lots, &probe.orders,
                    &command, inputs.seconds_to_expiry)?.add(&request)?;
                if !closed.is_empty() {
                    return Err("concurrent orders lack qualified joint command outcomes".into());
                }
                let worst_price = probe.orders.iter().chain(command.requested.iter())
                    .map(|order| order.price_ticks)
                    .fold(model.support.maximum_mark_ticks, i64::max)
                    .checked_mul(inputs.tick_atoms).ok_or("command margin price overflow")?;
                let gross_quantity = i64::from(continuation.maximum_gross_lots)
                    .checked_mul(inputs.lot_atoms).ok_or("command margin quantity overflow")?;
                let capital_upper = (inputs.contract.required_margin(
                    inputs.contract.notional(worst_price, gross_quantity)?,
                )? as f64 / 10_f64.powi(i32::from(inputs.contract.money_decimals))).next_up();
                // Private outcomes are conditional on the event and arrival band.
                // Public quantity rows can subdivide a band, but their private
                // outcome probabilities are not separately identified.
                let mut groups = std::collections::BTreeMap::new();
                for (row, keep) in rows.iter().zip(&keep).filter(|(row, _)| row.probability.upper > 0.0) {
                    let key = row.command_effect_key(command.operation, geometry);
                    let cell = probe.execution.command_effect(key, probe.now_ns)
                        .ok_or("current command geometry lacks private outcome evidence")?;
                    let mut settle = |orders: &[KernelOrder]| -> Result<ValueVector> {
                        let (value, _) = continuation.evaluate_fill_range(&mut inventory,
                            probe.inventory_lots, resting_lots(orders, model.support.maximum_order_lots)?, (0, 0),
                            &orders.iter().map(|order| (order, order.remaining_lots, order.remaining_lots)).collect::<Vec<_>>(),
                            remaining(row.time_support_seconds)?)?;
                        Ok(value)
                    };
                    let mut branches = Vec::new();
                    for (mass, effect) in cell.outcomes() {
                        let branch = match effect {
                            CommandEffect::Applied | CommandEffect::PostEffectiveBeforeCut
                            | CommandEffect::Rejected | CommandEffect::OldGenerationTerminated => {
                                let orders = match effect {
                                    CommandEffect::Applied | CommandEffect::PostEffectiveBeforeCut => &requested,
                                    CommandEffect::Rejected => &probe.orders,
                                    _ => &closed,
                                };
                                let capital = Interval::new(0.0, capital_upper)?.mul(row.time_support_seconds)?;
                                let mut reward = row.command_terminal(&probe, probe.inventory_lots, &[], capital)?.reward;
                                reward.resources[REQUESTS] = Interval::point(1.0);
                                reward.add(&settle(orders)?)?
                            }
                            _ => path_bound.clone(),
                        };
                        branches.push((mass, branch.sub(keep)?));
                    }
                    use std::collections::btree_map::Entry;
                    match groups.entry(key) {
                        Entry::Vacant(entry) => { entry.insert((row.probability, branches)); }
                        Entry::Occupied(mut entry) => {
                            let (mass, bounds) = entry.get_mut();
                            *mass = mass.add(row.probability)?.probability()?;
                            for ((_, value), (_, branch)) in bounds.iter_mut().zip(branches) {
                                *value = value.hull(&branch)?;
                            }
                        }
                    }
                }
                let rows = groups.into_values().map(|(mass, branches)| {
                    Ok((mass, ValueVector::conditional_mixture(&branches)?))
                }).collect::<Result<Vec<_>>>()?;
                let marginal_scores = rows.iter().map(|(mass, delta)| {
                    control.constraints.score(delta).map(|score| (*mass, score))
                }).collect::<Result<Vec<_>>>()?;
                let score = score_scratch.interval(marginal_scores.into_iter())?;
                Ok((working.propose(inputs, &candidate)?, ValueVector::conditional_mixture(&rows)?, score))
            })();
            match result {
                Ok((desired, value, score)) => {
                    let plan = desired.plan_from(&working, inputs, inputs.next_command_id)?;
                    if plan != candidate.plan {
                        return Err("live candidate differs from its desired transition".into());
                    }
                    if score.lower > best_score {
                        best_score = score.lower;
                        decision.choice = Choice::Candidate(decision.evaluated.len());
                        decision.desired_state = Some(desired);
                    }
                    decision.evaluated.push(Evaluated {
                        candidate, value: Some(value), score, rows: rows.len(),
                        elapsed_seconds: Interval::new(0.0, horizon)?, resting_forecasts: Vec::new(),
                        command_fill_forecast: None, reference_fifo_value: None,
                    });
                }
                Err(reason) => decision.omissions.push((candidate.label, reason.to_string())),
            }
        }
        Ok(())
    })();
    if let Err(reason) = comparison {
        decision.choice = Choice::Unknown(reason.to_string());
        decision.desired_state = None;
    } else if matches!(decision.choice, Choice::Baseline) {
        if let Some((_, reason)) = decision.omissions.first() {
            decision.choice = Choice::Unknown(reason.clone());
        } else if decision.evaluated.iter().skip(1).any(|value| value.score.upper > 0.0) {
            decision.choice = Choice::Unknown("live command advantage overlaps zero".into());
        }
    }
    Ok(decision)
}

pub(crate) fn identify(
    inputs: &ControlInputs<'_>,
    model: &Model,
    basis_sha256: String,
    review_ns: u64,
    admitted_reserve: impl Fn(&Plan) -> Result<Option<i128>>,
) -> Result<Decision> {
    let horizon_seconds = review_ns.checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0).ok_or("identification review elapsed")? as f64 / 1e9;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    let mut best = None;
    let mut shared_evaluator = None;
    if [inputs.bid_lots, inputs.ask_lots].into_iter().flatten().any(|lots| lots > 0) {
        omissions.push(("identification-price-domain".into(),
            "interior ticks between structural probe prices are unscored".into()));
    }
    for candidate in active_set(inputs, model)? {
        if !matches!(candidate.kind, CandidateKind::Keep | CandidateKind::Post { .. }) {
            continue;
        }
        let is_post = matches!(candidate.kind, CandidateKind::Post { .. });
        let reserve = if is_post {
            let admitted = if candidate.requests <= inputs.request_headroom {
                admitted_reserve(&candidate.plan)?
            } else {
                None
            };
            let Some(reserve) = admitted else {
                omissions.push((candidate.label.clone(), "identification quote gate, authorization or budget".into()));
                continue;
            };
            reserve
        } else {
            0
        };
        let result = (|| -> Result<(f64, usize, Vec<OrderForecast>)> {
            let resting = resting_orders(inputs)?;
            let orders = if is_post {
                command_transition(inputs, &candidate)?.requested_at_cut(&resting)?
            } else {
                resting
            };
            if orders.is_empty() {
                return Ok((0.0, 0, Vec::new()));
            }
            let probe = KernelInput {
                now_ns: inputs.now_ns,
                        mark_support_ticks: Interval::new(model.support.minimum_mark_ticks as f64, model.support.maximum_mark_ticks as f64)?,
                law: &model.market,
                execution: &model.execution,
                memory_h: &inputs.memory_h,
                memory_error_by_decay: &inputs.memory_error_by_decay,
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
            let evaluator = match &mut shared_evaluator {
                Some(evaluator) => evaluator,
                slot @ None => slot.insert(kernel::Evaluator::new(&probe)?),
            };
            let rows = evaluator.evaluate(&probe)?;
            let (gain, forecasts) = if is_post {
                let index = probe.orders.len() - 1;
                (fill_parameter_information(evaluator, &probe, index)?,
                    vec![order_forecast(&probe, &rows, index)?.0])
            } else {
                (0.0, (0..probe.orders.len()).map(|index| order_forecast(&probe, &rows, index).map(|(forecast, _)| forecast))
                    .collect::<Result<Vec<_>>>()?)
            };
            Ok((gain, rows.len(), forecasts))
        })();
        match result {
            Ok((gain, rows, resting_forecasts)) => {
                let score = if reserve == 0 { gain } else { gain / reserve as f64 };
                let rank = (reserve == 0, score);
                if score > 0.0 && best.is_none_or(|(_, current)| rank > current) {
                    best = Some((evaluated.len(), rank));
                }
                evaluated.push(Evaluated {
                    candidate,
                    value: None,
                    score: Interval::point(score),
                    elapsed_seconds: Interval::new(0.0, horizon_seconds)?,
                    rows,
                    resting_forecasts,
                    command_fill_forecast: None,
                    reference_fifo_value: None,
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
        desired_state: None,
        review_ns,
        omissions,
        horizon_seconds,
        identification: true,
    })
}
