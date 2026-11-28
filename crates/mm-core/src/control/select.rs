//! `Controller::select` (final design §9, §14.2): the legal active set at the
//! current cut, each candidate's one-step vector value under the published
//! continuation, the scalarized ranking against the no-request baseline,
//! and the decision or its `Unknown` reason. Hard protection, authorization
//! and venue legality are revalidated by the Core before anything is sent.
use super::execution::OrderBelief;
use super::fill::{ConditionalFillForecast, FillContext, FillMoments, OrderForecast};
use super::interval::Interval;
use super::kernel::{self, CommandTransition, FundingTerm, KernelInput, KernelOrder};
use super::market::Touch;
use super::model::{CommandOperation, Model};
use super::reward::{OperatingConstraints, REQUESTS, ValueVector, conditional_interval_mixture};
use super::snapshot::LocalContinuation;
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
    pub memory_error_by_decay: Vec<f64>,
    pub features: Vec<f64>,
    pub orders: Vec<OrderBelief>,
    pub(crate) pending_execution: bool,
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
    /// Paired one-step vector advantage over Keep for economic decisions.
    pub value: Option<ValueVector>,
    /// Economic advantage or identification information, per the decision mode.
    pub score: Interval,
    pub elapsed_seconds: Interval,
    pub rows: usize,
    /// Next public step for the requested resting order generations.
    pub resting_forecasts: Vec<OrderForecast>,
    /// Fill forecast from the same command branches used to compute value.
    #[serde(deserialize_with = "Option::deserialize")]
    pub command_fill_forecast: Option<FillMoments>,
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

fn order_forecast(input: &KernelInput<'_>, rows: &[kernel::StepRow], index: usize) -> Result<OrderForecast> {
    let order = &input.orders[index];
    let mut probability = Vec::with_capacity(rows.len());
    let mut lots = Vec::with_capacity(rows.len());
    let mut markout = Vec::with_capacity(rows.len());
    let mut calibrated_rows = 0;
    let mut conditional = Vec::new();
    let mark_support = input.mark_support_ticks.sub(Interval::point(input.touch.mark_ticks as f64))?;
    for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
        let moments = row.fill_moments(index, order.remaining_lots)?;
        if let Some(key) = row.fill_key(input, index)? {
            conditional.push(ConditionalFillForecast { key, moments });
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
    Ok(OrderForecast {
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
    })
}

fn used_fill_evidence_until(input: &KernelInput<'_>, rows: &[kernel::StepRow]) -> Result<u64> {
    let mut deadline = u64::MAX;
    for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
        for order in (0..input.orders.len()).filter(|&order| row.has_calibrated_execution_for(order)) {
            let key = row.fill_key(input, order)?.ok_or("calibrated row has no fill key")?;
            let cell = input.execution.fill_cell(key, input.now_ns)
                .ok_or("calibrated row has no current fill evidence")?;
            deadline = deadline.min(cell.valid_until_ns);
        }
    }
    Ok(deadline)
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
fn active_set(inputs: &ControlInputs<'_>, model: &Model) -> Result<Vec<Candidate>> {
    let mut out = vec![Candidate {
        label: "keep".into(),
        kind: CandidateKind::Keep,
        plan: Plan::default(),
        risk_increasing: false,
        requests: 0,
    }];
    if inputs.pending_execution {
        return Ok(out);
    }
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
    let market_bands = FillContext::market_bands(&inputs.touch, &model.market.features, &inputs.features);
    for (side, capacity) in [(1i8, inputs.bid_lots), (-1i8, inputs.ask_lots)] {
        let Some(max_lots) = capacity else { continue; };
        let touch = if side > 0 { inputs.touch.bid_ticks } else { inputs.touch.ask_ticks };
        let mut evidence_by_price = std::collections::BTreeMap::<i64, Vec<(i64, u32)>>::new();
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
                    || (context.imbalance, context.reference_imbalance) != market_bands
                {
                    continue;
                }
                let offset = context.quote.passive_offset_ticks;
                let price = if side > 0 { touch.checked_sub(offset) } else { touch.checked_add(offset) };
                if let Some(price) = price {
                    evidence_by_price.entry(price).or_default().push((context.quote.remaining_lots, context.ahead_band));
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
            let mut quantities = if inputs.identification_only {
                vec![minimum]
            } else {
                let band = FillContext::ahead_band(ahead as f64);
                evidence.into_iter().filter_map(|(lots, ahead_band)| (ahead_band == band).then_some(lots)).collect::<Vec<_>>()
            };
            quantities.sort_unstable();
            quantities.dedup();
            for &q in quantities.iter().filter(|&&q| q >= minimum && q <= max_lots) {
                let atoms = q.checked_mul(inputs.lot_atoms).ok_or("quote quantity overflow")?;
                if !inputs.contract.capabilities.post_only
                    || inputs.contract.limits.check(price_atoms, atoms, false).is_err()
                {
                    continue;
                }
                let id = order_id;
                order_id = order_id.checked_add(1).ok_or("order id overflow")?;
                out.push(Candidate {
                    label: format!("post-{side}-{price}-{q}"),
                    kind: CandidateKind::Post {
                        side,
                        price_ticks: price,
                        lots: q,
                    },
                    plan: Plan {
                        commands: vec![Command {
                            id: next_command(),
                            after_ack: Vec::new(),
                            action: Action::Post {
                                key: OrderKey { id, generation: 0 },
                                side,
                                price,
                                lots: q,
                            },
                        }],
                    },
                    risk_increasing: true,
                    requests: 1,
                });
            }
            if inputs.amend_allowed && !inputs.identification_only {
                for incumbent in inputs.orders.iter().filter(|o| {
                    o.side == side && o.resting && !o.command_pending && o.remaining_lots > 0
                }) {
                    for &lots in &quantities {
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
    inputs.orders.iter().filter(|order| order.resting && order.remaining_lots > 0)
        .map(|order| {
            Ok(KernelOrder {
                key: OrderKey { id: order.order_id, generation: order.generation },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
                ahead_lots: order.queue_ahead_lots.ok_or("active order has no queue coverage")?,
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

/// Inputs from the installed economic publication needed at this cut.
pub(crate) struct EconomicInputs<'a> {
    pub continuation: &'a LocalContinuation,
    pub inventory_values: &'a super::inventory::InventoryValues,
    pub constraints: &'a OperatingConstraints,
    pub basis_sha256: String,
    pub review_seconds: f64,
    pub valid_until_ns: u64,
}

/// Evaluate the active set and choose.
pub(crate) fn decide(
    inputs: &ControlInputs<'_>,
    model: &Model,
    economic: EconomicInputs<'_>,
    quote_legal: impl Fn(&Action) -> Result<()>,
) -> Result<Decision> {
    if inputs.pending_execution || inputs.orders.iter().any(|order| !order.resting || order.command_pending) {
        return Err("Unknown: a live command or order still requires reconciliation".into());
    }
    let continuation = economic.continuation;
    let mut horizon = economic.review_seconds.min(inputs.seconds_to_expiry)
        .min(economic.valid_until_ns.saturating_sub(inputs.now_ns) as f64 / 1e9);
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
    let candidates = active_set(inputs, model)?;
    let mut evaluated = Vec::new();
    let mut omissions = Vec::new();
    if [inputs.bid_lots, inputs.ask_lots].into_iter().flatten().any(|lots| lots > 0)
        || (inputs.amend_allowed && !inputs.orders.is_empty())
    {
        omissions.push(("quote-domain".into(), "price and quantity points without current fill evidence are unvalued".into()));
    }
    let mark_support_ticks = Interval::new(
        model.support.minimum_mark_ticks as f64,
        model.support.maximum_mark_ticks as f64,
    )?;
    let probe = KernelInput {
        now_ns: inputs.now_ns,
        mark_support_ticks,
        law: &model.market,
        execution: &model.execution,
        memory_h: &inputs.memory_h,
        memory_error_by_decay: &inputs.memory_error_by_decay,
        features: &inputs.features,
        inventory_lots: inputs.inventory_lots,
        touch: inputs.touch.clone(),
        orders: resting_orders(inputs)?,
        horizon_seconds: horizon,
        funding_at_horizon,
        money_per_lot_tick: inputs.money_per_lot_tick,
        maker_fee_rate: inputs.maker_fee_rate,
        mark_variance_ticks2_per_second: continuation.mark_variance_ticks2_per_second,
        capital_money: inputs.capital_money,
        requests: 0.0,
    };
    let mut evaluator = kernel::Evaluator::new(&probe)?;
    let rows = evaluator.evaluate(&probe)?;
    let baseline_evidence_until = used_fill_evidence_until(&probe, &rows)?;
    let baseline_forecasts = (0..probe.orders.len())
        .map(|index| order_forecast(&probe, &rows, index)).collect::<Result<Vec<_>>>()?;
    let baseline_elapsed = conditional_interval_mixture(
        &rows.iter().map(|row| (row.probability, row.elapsed_seconds)).collect::<Vec<_>>(),
    )?;
    let remaining_after = |elapsed: Interval| -> Result<Interval> {
        if elapsed.lower >= inputs.seconds_to_expiry {
            return Ok(Interval::point(0.0));
        }
        Interval::point(inputs.seconds_to_expiry).sub(elapsed)?.clamp(0.0, inputs.seconds_to_expiry)
    };
    let step_value = |row: &kernel::StepRow, orders: &[KernelOrder]| -> Result<ValueVector> {
        let remaining = remaining_after(row.time_support_seconds)?;
        let mark = row.mark_change_ticks;
        let spread = row.ask_after_ticks.checked_sub(row.bid_after_ticks).ok_or("successor spread overflow")?;
        let support = &model.support;
        if mark.lower < (support.minimum_mark_ticks - inputs.touch.mark_ticks) as f64
            || mark.upper > (support.maximum_mark_ticks - inputs.touch.mark_ticks) as f64
            || !(support.minimum_spread_ticks..=support.maximum_spread_ticks).contains(&spread)
        {
            return Err("Unknown: successor market outside local continuation evidence".into());
        }

        let resting = resting_lots(orders, support.maximum_order_lots)?;
        let (minimum_fill, maximum_fill) = row.signed_fill_bounds(orders)?;
        // Each bound is affine in signed fill until inventory changes sign.
        let flat_fill = inputs.inventory_lots.saturating_neg().clamp(minimum_fill, maximum_fill);
        let at_fill = |fill: i64| -> Result<ValueVector> {
            let inventory = inputs.inventory_lots.checked_add(fill).ok_or("successor inventory overflow")?;
            if inventory.unsigned_abs() > support.maximum_inventory_lots as u64 {
                return Err("Unknown: successor inventory outside model support".into());
            }
            let mut residual = resting;
            let side = if fill < 0 { 1 } else { 0 };
            residual[side] = residual[side].checked_sub(fill.unsigned_abs())
                .ok_or("fill exceeds resting quantity")?;
            continuation.evaluate(economic.inventory_values, inventory, residual, remaining)
        };
        let mut value = at_fill(minimum_fill)?;
        if maximum_fill != minimum_fill {
            value = value.hull(&at_fill(maximum_fill)?)?;
            if minimum_fill < flat_fill && flat_fill < maximum_fill {
                value = value.hull(&at_fill(flat_fill)?)?;
            }
        }
        row.reward.add(&value)
    };
    let resting_value = |public: &kernel::StepRow| -> Result<ValueVector> {
        let branches = public.realizations(&probe)?.into_iter().map(|(probability, row)| {
            Ok((probability, step_value(&row, &probe.orders)?))
        }).collect::<Result<Vec<_>>>()?;
        ValueVector::conditional_mixture(&branches)
    };
    let mut keep_values = vec![None; rows.len()];
    let mut evaluated_evidence_until = Vec::new();
    for candidate in candidates {
        if candidate.requests > inputs.request_headroom {
            omissions.push((candidate.label.clone(), "request headroom".into()));
            continue;
        }
        let result = (|| -> Result<(Evaluated, u64)> {
            let mut evidence_until = baseline_evidence_until;
            let mut value = ValueVector::zero();
            let mut score = Interval::point(0.0);
            let mut elapsed = baseline_elapsed;
            let mut resting_forecasts = baseline_forecasts.clone();
            let mut command_fill_forecast = None;
            if !matches!(candidate.kind, CandidateKind::Keep) {
                quote_legal(&candidate.plan.commands[0].action)?;
                let command = command_transition(inputs, &candidate)?;
                let path_bound = continuation.evaluate_unsettled(
                    probe.inventory_lots, &probe.orders, &command, inputs.seconds_to_expiry,
                )?;
                let requested = KernelInput {
                    orders: command.requested_at_cut(&probe.orders)?,
                    ..probe.clone()
                };
                let requested_rows = evaluator.evaluate(&requested)?;
                evidence_until = evidence_until.min(used_fill_evidence_until(&requested, &requested_rows)?);
                resting_forecasts = (0..requested.orders.len())
                    .map(|index| order_forecast(&requested, &requested_rows, index))
                    .collect::<Result<Vec<_>>>()?;
                if candidate.risk_increasing
                    && let Some(order) = &command.requested
                {
                    let forecast = resting_forecasts.iter().find(|forecast| forecast.order == order.key)
                        .ok_or("Unknown: requested order lacks a fill forecast")?;
                    if forecast.calibrated_rows == 0 {
                        return Err("Unknown: requested order lacks qualified conditional fill and Mark evidence".into());
                    }
                }
                let mut event_values = Vec::new();
                let mut event_scores = Vec::new();
                let mut event_times = Vec::new();
                let mut event_fill_probability = Vec::new();
                let mut event_fill_lots = Vec::new();
                let mut event_fill_mark = Vec::new();
                let fill_order = command.previous(&probe.orders)?.or(command.requested.as_ref())
                    .ok_or("command has no executable quote")?;
                let maximum_lots = command.requested.as_ref().map_or(fill_order.remaining_lots, |requested| {
                    fill_order.remaining_lots.max(requested.remaining_lots)
                });
                let unknown_lots = Interval::new(0.0, maximum_lots as f64)?;
                let unknown_mark = probe.mark_support_ticks
                    .sub(Interval::point(probe.touch.mark_ticks as f64))?.mul(unknown_lots)?;
                let zero = Interval::point(0.0);
                let no_fill = [zero; 3];
                let unknown_fill = [Interval::new(0.0, 1.0)?, unknown_lots, unknown_mark];
                let closed_orders: Vec<_> = probe.orders.iter()
                    .filter(|order| command.previous.as_ref() != Some(&order.key))
                    .cloned().collect();
                for (index, public) in rows.iter().enumerate().filter(|(_, row)| row.probability.upper > 0.0) {
                    let keep = match &mut keep_values[index] {
                        Some(value) => value,
                        slot @ None => slot.insert(resting_value(public)?),
                    };
                    let elapsed_support = Interval::new(0.0, public.time_support_seconds.upper)?;
                    let key = public.command_effect_key(&probe, &command)?;
                    let mut branches = Vec::new();
                    let mut fills = Vec::new();
                    if let Some(cell) = probe.execution.command_effect(key, probe.now_ns) {
                        let cut_reward = kernel::clean_command_reward(&probe, elapsed_support)?;
                        let remaining = remaining_after(elapsed_support)?;
                        let successors = [&requested.orders, &probe.orders, &closed_orders];
                        for (orders, probability) in successors.into_iter().zip(cell.probabilities) {
                            if probability.upper == 0.0 {
                                continue;
                            }
                            let resting = resting_lots(orders, model.support.maximum_order_lots)?;
                            let value = continuation.evaluate(economic.inventory_values, probe.inventory_lots, resting, remaining)?;
                            branches.push((probability, cut_reward.add(&value)?.sub(keep)?));
                            fills.push((probability, no_fill));
                        }
                        for probability in cell.probabilities[3..].iter().copied() {
                            if probability.upper > 0.0 {
                                branches.push((probability, path_bound.sub(keep)?));
                                fills.push((probability, unknown_fill));
                            }
                        }
                        for fill in cell.settled_fills.iter().filter(|fill| fill.probability.upper > 0.0) {
                            let fee_rate = fill.maker_fee_millibp as f64
                                / crate::contracts::FEE_RATE_DENOMINATOR as f64;
                            let fee_matches = inputs.contract.fee_schedule.as_ref().is_some_and(|fees| {
                                fees.maker_fee_millibp == fill.maker_fee_millibp
                                    && fees.rounding_scale == fill.fee_rounding_scale
                            });
                            let delta = if fee_matches {
                                let inventory = probe.inventory_lots.checked_add(
                                    i64::from(fill_order.side) * fill.shape.lots,
                                ).ok_or("settled command inventory overflow")?;
                                if inventory.unsigned_abs() > model.support.maximum_inventory_lots as u64 {
                                    return Err("Unknown: settled command inventory outside model support".into());
                                }
                                let mut resting = resting_lots(&closed_orders, model.support.maximum_order_lots)?;
                                if !fill.shape.terminal {
                                    let side = usize::from(fill_order.side < 0);
                                    let residual = fill_order.remaining_lots.checked_sub(fill.shape.lots)
                                        .filter(|&lots| lots > 0).ok_or("invalid settled command residual")?;
                                    resting[side] = resting[side].checked_add(residual as u64)
                                        .ok_or("settled command resting quantity overflow")?;
                                }
                                let reward = kernel::settled_command_fill_reward(
                                    &probe, fill_order, fill.shape.lots, elapsed_support,
                                    fee_rate, fill.fee_rounding_scale,
                                )?;
                                reward.add(&continuation.evaluate(economic.inventory_values, inventory, resting, remaining)?)?.sub(keep)?
                            } else {
                                path_bound.sub(keep)?
                            };
                            branches.push((fill.probability, delta));
                            fills.push((fill.probability, if fee_matches {
                                [Interval::point(1.0), Interval::point(fill.shape.lots as f64), zero]
                            } else {
                                unknown_fill
                            }));
                        }
                    } else {
                        branches.push((Interval::point(1.0), path_bound.sub(keep)?));
                        fills.push((Interval::point(1.0), unknown_fill));
                    }
                    let mix_fill = |component: usize| {
                        let values: Vec<_> = fills.iter().map(|&(mass, fill)| (mass, fill[component])).collect();
                        conditional_interval_mixture(&values)
                    };
                    event_fill_probability.push((public.probability, mix_fill(0)?));
                    event_fill_lots.push((public.probability, mix_fill(1)?));
                    event_fill_mark.push((public.probability, mix_fill(2)?));
                    let delta = ValueVector::conditional_mixture(&branches)?;
                    let scores = branches.iter().map(|(probability, delta)| {
                        Ok((*probability, economic.constraints.score(delta)?))
                    }).collect::<Result<Vec<_>>>()?;
                    let event_score = conditional_interval_mixture(&scores)?;
                    event_values.push((public.probability, delta));
                    event_scores.push((public.probability, event_score));
                    event_times.push((public.probability, elapsed_support));
                }
                value = ValueVector::conditional_mixture(&event_values)?;
                command_fill_forecast = Some(FillMoments {
                    probability: conditional_interval_mixture(&event_fill_probability)?.probability()?,
                    lots: conditional_interval_mixture(&event_fill_lots)?.clamp(0.0, maximum_lots as f64)?,
                    lot_mark_ticks: Some(conditional_interval_mixture(&event_fill_mark)?),
                });
                elapsed = conditional_interval_mixture(&event_times)?;
                let request_count = Interval::point(f64::from(candidate.requests));
                value.resources[REQUESTS] = value.resources[REQUESTS].add(request_count)?;
                let request_cost = request_count.scale(economic.constraints.resources[REQUESTS])?;
                score = conditional_interval_mixture(&event_scores)?.sub(request_cost)?;
            }
            Ok((Evaluated {
                candidate: candidate.clone(),
                value: Some(value),
                score,
                elapsed_seconds: elapsed,
                rows: rows.len(),
                resting_forecasts,
                command_fill_forecast,
            }, evidence_until))
        })();
        match result {
            Ok((item, evidence_until)) => {
                evaluated.push(item);
                evaluated_evidence_until.push(evidence_until);
            }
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
    let fill_evidence_until = match &choice {
        Choice::Candidate(index) => evaluated_evidence_until[*index],
        Choice::Baseline | Choice::Unknown(_) => baseline_evidence_until,
    };
    let review_ns = model.execution.qualification.as_ref()
        .map_or(review_ns, |proof| review_ns.min(proof.valid_until_ns))
        .min(economic.valid_until_ns)
        .min(fill_evidence_until);
    Ok(Decision {
        now_ns: inputs.now_ns,
        model_sha256: model.sha256()?,
        basis_sha256: economic.basis_sha256,
        evaluated,
        baseline,
        choice,
        review_ns,
        omissions,
        horizon_seconds: horizon,
        identification: false,
    })
}

/// Rank authorized probes by structural information per reserved loss unit.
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
                    vec![order_forecast(&probe, &rows, index)?])
            } else {
                (0.0, (0..probe.orders.len()).map(|index| order_forecast(&probe, &rows, index))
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
