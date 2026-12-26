//! Continuous quote control and protective withdrawal.
use super::execution::OrderBelief;
use super::market::Touch;
use super::model::CommandOperation;
use crate::Result;
use crate::joint::control::{Action, OrderKey, Plan};
use serde::{Deserialize, Serialize};

/// Everything the controller reads at a cut, assembled by the Core from
/// committed facts. Prices in ticks, quantities in lots.
#[derive(Clone)]
pub struct ControlInputs<'a> {
    pub(crate) funding: crate::engine::QuoteFunding<'a>,
    pub(crate) displayed_touch: [Option<i64>; 2],
    pub(crate) mid_bounds: Option<[f64; 2]>,
    pub(crate) external_ladder: Vec<[Option<i64>; 2]>,
    pub(crate) calibration: super::fair::Calibration,
    pub(crate) memory: Vec<Vec<f64>>,
    pub(crate) features: Option<Vec<f64>>,
    pub(crate) joint_extra_lots: i64,
    pub(crate) lattice: [i64; 2],
    pub(crate) entry: [bool; 2],
    pub(crate) exit_supported: [bool; 2],
    pub(crate) locked: [bool; 2],
    pub(crate) pending_clock: [Option<(usize,u64)>;2],
    pub(crate) next_order_id: u64,
    pub now_ns: u64,
    /// The reconciled economic wealth enclosure (positive) of the cut.
    pub(crate) economic_wealth: Option<super::interval::Interval>,
    pub(crate) official_mark: &'a crate::facts::OfficialMark,
    pub inventory_lots: i64,
    pub(crate) spell: super::model::Spell,
    pub(crate) directional_age_ns: Option<u64>,
    pub touch: Touch,
    pub(crate) economic_bbo: Option<&'a crate::facts::Ticker>,
    /// Same side-specific evidence policy as the independent send check.
    pub(crate) depth: crate::engine::DepthEvidence,
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
    pub orders: Vec<OrderBelief>,
    // Authoritative command and fill details stay in the Core.
    pub(crate) pending_orders: Vec<u64>,
    pub(crate) reduction_outstanding: bool,
    pub(crate) reachable_inventory_lots: [i64; 2],
    /// The support [lower, upper] of the lots by which the inventory at the
    /// cut differs from the booked position: unbooked executions of
    /// unsettled terminal reports and the possible fills of protective
    /// reduce-only orders and Reduce commands
    /// (`State::unallocated_inventory_lots`). Unknown when an unsettled
    /// report names no order of the Core.
    pub(crate) unallocated: std::result::Result<[i64; 2], String>,
    pub cancel_allowed: bool,
    /// Venue requests still admissible for economic commands at the cut.
    pub request_headroom: u32,
    /// Each fixed request window at the cut and what one economic Post,
    /// Cancel and Amend costs in it. A missing baseline gives zero
    /// headroom. Invalid window accounting blocks command admission.
    pub(crate) request_windows: std::result::Result<Vec<RequestWindow>, String>,
    /// Next official Funding settlement on the decision clock.
    pub funding_review_limit_ns: u64,
    pub(crate) earliest_funding_ns: u64,
    pub next_command_id: u64,
}

/// One fixed request window at the cut with the cost of one economic Post,
/// Cancel and Amend in it (0: not charged there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestWindow {
    pub state: crate::request_budget::WindowState,
    pub costs: [u64; 3],
}

impl ControlInputs<'_> {
    fn admits_cancel(&self) -> Result<bool> {
        if self.request_headroom == 0 {
            return Ok(false);
        }
        let windows = self.request_windows.as_ref().map_err(|reason| {
            format!("Unknown: request windows unavailable at the decision cut: {reason}")
        })?;
        Ok(windows
            .iter()
            .all(|w| w.costs[CommandOperation::Cancel.index()] <= w.state.remaining))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderExposure {
    pub side: i8,
    pub order_id: u64,
    pub generation: u64,
    pub price_ticks: i64,
    pub lots: i64,
    /// The label's endpoint (the decision's review time).
    pub endpoint_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Quote { plan: Plan },
    Cancel { key: OrderKey, command_id: u64 },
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
    pub(crate) fn resting_key(&self, s: usize) -> Option<OrderKey> {
        self.orders
            .iter()
            .find(|o| usize::from(o.side < 0) == s)
            .map(|o| o.key)
    }
    pub fn dual(&self) -> bool {
        self.quote_coordinates().iter().all(Option::is_some)
    }

    pub(crate) fn quote_coordinates(&self) -> [Option<(i64, i64)>; 2] {
        std::array::from_fn(|s| {
            self.orders
                .iter()
                .find(|o| usize::from(o.side < 0) == s)
                .map(|o| (o.price_ticks, o.remaining_lots))
        })
    }

    fn at_cut(inputs: &ControlInputs<'_>) -> Self {
        let mut orders: Vec<_> = inputs
            .orders
            .iter()
            .filter(|order| order.remaining_lots > 0)
            .map(|order| DesiredQuote {
                key: OrderKey {
                    id: order.order_id,
                    generation: order.generation,
                },
                side: order.side,
                price_ticks: order.price_ticks,
                remaining_lots: order.remaining_lots,
            })
            .collect();
        orders.sort_unstable_by_key(|quote| (quote.key.id, quote.key.generation));
        Self {
            orders,
            reachable_inventory_lots: inputs.reachable_inventory_lots,
        }
    }

    fn withdraw(&self, inputs: &ControlInputs<'_>, key: OrderKey) -> Result<Self> {
        if inputs.pending_orders.contains(&key.id)
            || !inputs
                .orders
                .iter()
                .any(|o| o.order_id == key.id && o.generation == key.generation && invalid_queue(o))
        {
            return Err("withdrawal requires a confirmed generation with invalid queue evidence".into());
        }
        let mut target = self.clone();
        let index = target
            .orders
            .iter()
            .position(|o| o.key == key)
            .ok_or("missing withdrawal target")?;
        target.orders.remove(index);
        // Reachable inventory still includes the old order until confirmation.
        Ok(target)
    }
}

// The reachable interval already includes every unconfirmed remainder.
pub(super) fn closing_order(i: &ControlInputs<'_>, o: &OrderBelief) -> bool {
    let [low, high] = i.reachable_inventory_lots;
    if o.side > 0 { i.inventory_lots < 0 && high <= 0 }
    else { i.inventory_lots > 0 && low >= 0 }
}

pub(super) fn invalid_queue(o: &OrderBelief) -> bool {
    o.remaining_lots > 0
        && o.resting
        && !o.reduce_only
        && !o.command_pending
        && o.queue_ahead.as_ref().is_some_and(|q| q.validate().is_err())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub now_ns: u64,
    pub model_sha256: String,
    pub basis_sha256: String,
    pub choice: Choice,
    /// The mathematical target survives a failed admission for attribution.
    /// Only the separately certified plan can contain admitted actions.
    #[serde(deserialize_with = "Option::deserialize")]
    pub target: Option<Box<super::quote::Target>>,
    pub desired_state: Option<DesiredState>,
    pub review_ns: u64,
    pub economic_until_ns: u64,
}

fn reconcile(i: &ControlInputs<'_>, target: &super::quote::Target) -> Result<(DesiredState, Plan)> {
    use super::quote::Side;
    use crate::joint::control::Command;
    let mut desired = DesiredState::at_cut(i);
    let mut plan = Plan::default();
    let mut posts = 0;
    let mut sides = if i.inventory_lots > 0 { [1, 0] } else { [0, 1] };
    sides.sort_by_key(|&s| (
        !matches!(target.eligibility[s], super::quote::Eligibility::QueueLost),
        !matches!(target.sides[s], Side::Withdraw),
    ));
    for s in sides {
        let side = if s == 0 { 1_i8 } else { -1 };
        let mut orders = i
            .orders
            .iter()
            .filter(|o| o.side == side && o.remaining_lots > 0);
        let old = orders.next();
        if orders.next().is_some() {
            return Err("duplicate working side".into());
        }
        if target.deferred[s].is_some() || matches!(target.sides[s], Side::Hold) {
            continue;
        }
        if i.locked[s]
            || old.is_some_and(|o| {
                o.command_pending || !o.resting || o.reduce_only
            })
        {
            return Err("working side changed".into());
        }
        let key = old.map(|o| OrderKey {
            id: o.order_id,
            generation: o.generation,
        });
        desired.orders.retain(|o| o.side != side);
        let action = match target.sides[s] {
            Side::Hold => unreachable!(),
            Side::Withdraw => {
                let Some(key) = key else { continue };
                Action::Cancel { key }
            }
            Side::Quote { price, lots } => {
                if !i.entry[s] || lots <= 0 {
                    return Err("entry unavailable".into());
                }
                let (next, action) = if let (Some(key), Some(o)) = (key, old) {
                    let generation = key.generation.checked_add(1).ok_or("generation overflow")?;
                    let total_lots = o
                        .filled_lots
                        .checked_add(lots)
                        .ok_or("amend quantity overflow")?;
                    (
                        OrderKey {
                            id: key.id,
                            generation,
                        },
                        Action::Amend {
                            key,
                            new_generation: generation,
                            price,
                            total_lots,
                        },
                    )
                } else {
                    let key = OrderKey {
                        id: i.next_order_id.checked_add(posts).ok_or("order overflow")?,
                        generation: 0,
                    };
                    posts += 1;
                    (
                        key,
                        Action::Post {
                            key,
                            side,
                            price,
                            lots,
                        },
                    )
                };
                let extra = (lots - old.map_or(0, |o| o.remaining_lots)).max(0);
                let endpoint = &mut desired.reachable_inventory_lots[1 - s];
                *endpoint = endpoint
                    .checked_add(i64::from(side) * extra)
                    .ok_or("inventory overflow")?;
                desired.orders.push(DesiredQuote {
                    key: next,
                    side,
                    price_ticks: price,
                    remaining_lots: lots,
                });
                action
            }
        };
        if matches!(action, Action::Cancel { .. }) && !i.cancel_allowed {
            return Err("cancel unavailable".into());
        }
        let id = i
            .next_command_id
            .checked_add(plan.commands.len() as u64)
            .ok_or("command overflow")?;
        plan.commands.push(Command { id, action });
    }
    desired.orders.sort_unstable_by_key(|o| o.key.id);
    if !plan.commands.is_empty() {
        plan.validate()?;
        if plan.commands.len() > i.request_headroom as usize {
            return Err("command capacity".into());
        }
        for w in i.request_windows.as_ref().map_err(Clone::clone)? {
            let cost = plan
                .commands
                .iter()
                .try_fold(0u64, |v, cmd| {
                    v.checked_add(
                        w.costs[match cmd.action {
                            Action::Post { .. } => 0,
                            Action::Cancel { .. } => 1,
                            Action::Amend { .. } => 2,
                            Action::Reduce { .. } => unreachable!(),
                        }],
                    )
                })
                .ok_or("request cost overflow")?;
            if cost > w.state.remaining {
                return Err("request window exhausted".into());
            }
        }
    }
    Ok((desired, plan))
}

impl Decision {
    pub(crate) fn intent_plan(&self) -> Result<Plan> {
        if let Choice::Quote { plan, .. } = &self.choice {
            return Ok(plan.clone());
        }
        let Choice::Cancel { key, command_id } = self.choice else {
            return Err("no protective withdrawal".into());
        };
        let plan = Plan {
            commands: vec![crate::joint::control::Command {
                id: command_id,
                action: Action::Cancel { key },
            }],
        };
        plan.validate()?;
        Ok(plan)
    }

    pub(crate) fn selected_plan(&self, inputs: &ControlInputs<'_>) -> Result<Plan> {
        if let Choice::Quote { plan } = &self.choice {
            let target = self.target.as_deref().ok_or("missing continuous target")?;
            let (desired, current) = reconcile(inputs, target)?;
            if &current != plan || self.desired_state.as_ref() != Some(&desired) {
                return Err("quote diff changed".into());
            }
            return Ok(current);
        }
        let Choice::Cancel { key, command_id } = self.choice else {
            return Err("no protective withdrawal".into());
        };
        if command_id != inputs.next_command_id
            || !inputs.cancel_allowed
            || !inputs.admits_cancel()?
        {
            return Err("withdrawal admission changed".into());
        }
        let target = DesiredState::at_cut(inputs).withdraw(inputs, key)?;
        if self.desired_state.as_ref() != Some(&target) {
            return Err("withdrawal target changed".into());
        }
        self.intent_plan()
    }
}

thread_local! {
    /// Host budget on the calling thread, including the worker's freshness limit.
    pub static EVENT_THREAD_COMPUTE_BUDGET_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// A pending cancellation retains the actual remaining exposure until ACK.
pub(crate) fn fill_exposures_of_decision(
    inputs: &ControlInputs<'_>,
    decision: &Decision,
) -> Result<Vec<OrderExposure>> {
    let plan = decision.intent_plan()?;
    let order = |side, order_id, generation, price_ticks, lots| OrderExposure {
        side,
        order_id,
        generation,
        price_ticks,
        lots,
        endpoint_ns: decision.review_ns,
    };
    let mut targets = [None, None];
    for o in inputs
        .orders
        .iter()
        .filter(|o| !o.reduce_only && o.remaining_lots > 0)
    {
        let side = usize::from(o.side < 0);
        if targets[side].is_some() {
            return Err("multiple exposed orders on one side".into());
        }
        targets[side] = Some(order(
            o.side,
            o.order_id,
            o.generation,
            o.price_ticks,
            o.remaining_lots,
        ));
    }
    for command in plan.commands {
        match command.action {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                let slot = &mut targets[usize::from(side < 0)];
                if slot.is_some() {
                    return Err("duplicate posted exposure".into());
                }
                *slot = Some(order(side, key.id, key.generation, price, lots));
            }
            Action::Amend {
                key,
                price,
                total_lots,
                ..
            } => {
                let o = inputs
                    .orders
                    .iter()
                    .find(|o| o.order_id == key.id && o.generation == key.generation)
                    .ok_or("missing amended exposure")?;
                let exposure = targets[usize::from(o.side < 0)]
                    .as_mut()
                    .ok_or("missing working exposure")?;
                exposure.lots = exposure.lots.max(
                    total_lots
                        .checked_sub(o.filled_lots)
                        .ok_or("amend exposure overflow")?,
                );
                exposure.price_ticks = price;
            }
            Action::Cancel { .. } => {}
            Action::Reduce { .. } => return Err("unexpected protection command".into()),
        }
    }
    Ok(targets.into_iter().flatten().collect())
}

pub(crate) fn continuous_decision(
    model: &super::model::Model,
    inputs: &ControlInputs<'_>,
    control: &super::snapshot::ControlSnapshot,
    epochs: &super::snapshot::EpochTrace,
    latest_review_ns: u64,
    economic_until_ns: u64,
    started: std::time::Instant,
    check_solver_resources: fn(usize) -> Result<()>,
    // The engine's send-boundary checks of a plan at the review deadline,
    // charged to the decision's work.
    mut quote_legal: impl FnMut(&Plan, u64, &super::inventory::ResourceLimitedWork) -> Result<()>,
) -> Result<Decision> {
    let room_ns = latest_review_ns
        .checked_sub(inputs.now_ns)
        .filter(|elapsed| *elapsed > 0)
        .ok_or("published reference review deadline has elapsed")?;
    // The decision worker sets this from the configured ceiling, less the
    // time the cut waited in its queue, and from half the market freshness
    // left (`DecisionWorker`).
    let budget_ns = EVENT_THREAD_COMPUTE_BUDGET_NS.with(std::cell::Cell::get);
    // Only a positive remaining budget starts the quote calculation; without
    // one the decision is Unknown (no fabricated completed decision), and
    // due obligations are served by the protective path, which does not
    // depend on it.
    if budget_ns == 0 {
        return Err("Unknown: no event-thread decision budget remains".into());
    }
    let mut work = super::inventory::ResourceLimitedWork::new(
        check_solver_resources,
        started,
        std::time::Duration::from_nanos(room_ns.min(budget_ns)),
    )?;
    let review_ns = latest_review_ns;
    let working = DesiredState::at_cut(inputs);
    let mut decision = Decision {
        now_ns: inputs.now_ns,
        model_sha256: epochs.model_sha256.clone(),
        basis_sha256: epochs.control_sha256.clone(),
        target: None,
        choice: Choice::Unknown("Unknown: incomplete market cut".into()),
        desired_state: None,
        review_ns,
        economic_until_ns,
    };
    let execute = (|| -> Result<()> {
        // Ordinary valuation requires settled delivery. Keep the protective
        // cancellation path independent of pricing and the release table.
        let continuation = control.continuation.as_ref();
        let check_reachable = |state: &DesiredState| {
            continuation.check_portfolio(inputs.inventory_lots, state.reachable_inventory_lots)
        };
        if let Some(o) = inputs.orders.iter().filter(|o| invalid_queue(o) && !closing_order(inputs, o))
            .min_by_key(|o| (o.side < 0) != (inputs.inventory_lots > 0)) {
            if !inputs.cancel_allowed || !inputs.admits_cancel()? {
                return Err("Unknown: mandatory queue withdrawal lacks command capacity".into());
            }
            let key = OrderKey {
                id: o.order_id,
                generation: o.generation,
            };
            let target = working.withdraw(inputs, key)?;
            check_reachable(&target)?;
            decision.choice = Choice::Cancel {
                key,
                command_id: inputs.next_command_id,
            };
            decision.desired_state = Some(target);
            if let Err(reason) = quote_legal(&decision.intent_plan()?, review_ns, &mut work) {
                decision.choice = Choice::Unknown(reason.clone());
                return Err(reason);
            }
            // The certified standalone withdrawal remains available if
            // valuation or the combined prefix cannot be admitted.
        }
        let support = *inputs.unallocated.as_ref().map_err(Clone::clone)?;
        if review_ns >= inputs.earliest_funding_ns {
            return Err("Unknown: reference review reaches funding settlement".into());
        }
        if review_ns >= inputs.funding_review_limit_ns {
            return Err("Unknown: reference review exceeds exchange clock proof".into());
        }
        check_reachable(&working)?;
        // Preserve the specific refusal for uncovered obligations.
        if continuation.released.is_none() {
            if inputs.inventory_lots != 0
                || support != [0, 0]
                || !inputs.pending_orders.is_empty()
                || inputs.reduction_outstanding
                || inputs.orders.iter().any(|order| order.remaining_lots > 0)
            {
                return Err(
                    "Unknown: exact settled-flat continuation has unresolved obligations".into(),
                );
            }
        }
        if support != [0, 0] || inputs.reduction_outstanding {
            return Err("Unknown: unresolved delivery or position".into());
        }
        work.check_deadline()?;
        let mut target = target_at(inputs, model, continuation, None, Some(&work))?;
        work.check_deadline()?;
        // Defer only an additional vacant Post when the request window
        // cannot carry both actions. Never drop a protective withdrawal,
        // invent another price, or transfer the deferred leg's allocation.
        use super::quote::Side;
        let first = usize::from(inputs.inventory_lots > 0);
        let active = [0, 1].map(|s| inputs.orders.iter().any(|o|
            o.remaining_lots > 0 && usize::from(o.side < 0) == s));
        let (desired, plan) = match reconcile(inputs, &target) {
            Err(reason) if matches!(reason.as_str(), "command capacity" | "request window exhausted") => {
                let skip = [1-first, first].into_iter().find(|&s|
                    !active[s] && matches!(target.sides[s], Side::Quote { .. })
                    && !matches!(target.sides[1-s], Side::Hold)
                    && (active[1-s] || matches!(target.sides[1-s], Side::Quote { .. })))
                    .ok_or_else(|| reason.clone())?;
                target.deferred[skip] = Some(reason);
                target.sides[skip] = Side::Hold;
                target.size_lots[skip] = 0;
                reconcile(inputs, &target)?
            }
            result => result?,
        };
        check_reachable(&desired)?;
        if !plan.commands.is_empty() {
            quote_legal(&plan, review_ns, &work)?;
        }
        decision.target = Some(Box::new(target));
        if work.expired() {
            return Err("Unknown: quote review budget elapsed".into());
        }
        if let Choice::Cancel { key, .. } = decision.choice
            && !matches!(plan.commands.first().map(|x| &x.action), Some(Action::Cancel { key: first }) if *first == key)
        {
            return Err("mandatory withdrawal must precede quote changes".into());
        }
        decision.choice = Choice::Quote { plan };
        decision.desired_state = Some(desired);
        Ok(())
    })();
    if let Err(reason) = execute {
        if matches!(decision.choice, Choice::Cancel { .. }) {
            decision.target = None;
        } else {
            decision.choice = Choice::Unknown(reason);
            decision.desired_state = None;
        }
    }
    Ok(decision)
}

/// Funded exposure bounds used to verify the remainder after a real fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingAudit {
    pub reachable_atoms: [i64; 2],
    pub gross_atoms: i64,
    pub reserved_atoms: i64,
}

pub(crate) fn current_target(
    inputs: &ControlInputs<'_>,
    model: &super::model::Model,
    continuation: &super::snapshot::LocalContinuation,
    prices: [i64; 2],
    signed: [Option<i64>; 2],
) -> Result<super::quote::Target> {
    target_at(inputs, model, continuation, Some((prices,signed)),None)
}

fn target_at(
    inputs: &ControlInputs<'_>,
    model: &super::model::Model,
    continuation: &super::snapshot::LocalContinuation,
    price_bounds: Option<([i64;2],[Option<i64>;2])>,
    work: Option<&super::inventory::ResourceLimitedWork>,
) -> Result<super::quote::Target> {
    let forecast = super::fair::Projection::new(model).project(inputs, continuation)?;
    super::quote::target(inputs, continuation, model, forecast, price_bounds, work)
}
