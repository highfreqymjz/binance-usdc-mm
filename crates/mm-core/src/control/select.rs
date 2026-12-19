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
    pub(crate) displayed_touch: [Option<i64>; 2],
    pub(crate) book: &'a crate::facts::Book,
    pub(crate) own_bounds: [&'a std::collections::BTreeMap<(i64,i64),i128>; 2],
    pub(crate) external_ladder: Vec<[Option<i64>; 2]>,
    pub(crate) calibration: super::fair::Calibration,
    pub(crate) memory: Vec<Vec<f64>>,
    pub(crate) features: Option<Vec<f64>>,
    pub(crate) displays: Option<super::market::Displays<'a>>,
    pub(crate) joint_extra_lots: i64,
    pub(crate) holding_by_side: [Option<f64>; 2],
    pub(crate) feedback: super::risk::Feedback,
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
        && !o.awaiting_rank()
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
    // Only a positive remaining budget starts the economic search; without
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
        let mut projection = super::fair::Projection::new(model);
        let mut frozen = None;
        let mut evaluate = |bounds| target_at(inputs, model, continuation,
            bounds, &mut projection, Some(&mut frozen), || work.check_deadline());
        let mut base = evaluate(None)?;
        // Joint and isolated actions each require a fresh allocation.
        use super::quote::{Eligibility, Side, Target};
        let covered = |t: &Target| [0, 1].map(|s| {
            matches!(t.sides[s], Side::Quote { .. })
                || (t.sides[s] == Side::Hold && t.eligibility[s] == Eligibility::RetainPriority)
        });
        let mut admit = |t: &mut super::quote::Target| -> Result<(DesiredState, Plan)> {
            let mut check = |(desired, plan): (DesiredState, Plan)| {
                check_reachable(&desired)?;
                if !plan.commands.is_empty() {
                    quote_legal(&plan, review_ns, &work)?;
                }
                Ok::<_, String>((desired, plan))
            };
            // Request count and request-window costs cannot change with lots.
            // Reject that action pattern once before iterating quantities.
            let result = check(reconcile(inputs, t)?);
            if result.is_ok() { return result; }
            // The economic and scenario caps cover every positive prefix.
            // At fixed prices peer_limit uses the action and level, never the
            // proposed size. Reconcile each integer pair with actual funding.
            let original = t.sides;
            let mut room = [0_i64; 2];
            for s in 0..2 {
                if let Side::Quote { price, lots } = original[s] {
                    let atoms = price.checked_mul(inputs.tick_atoms).ok_or("quote price overflow")?;
                    room[s] = (lots - inputs.contract.minimum_post_lots(atoms)?).max(0);
                }
            }
            for loss in 1..=room[0].saturating_add(room[1]) {
                for bid in (loss-room[1]).max(0)..=loss.min(room[0]) {
                    work.check_deadline()?;
                    for (s, reduction) in [bid, loss-bid].into_iter().enumerate() {
                        if let Side::Quote { price, lots } = original[s] {
                            t.size_lots[s] = lots - reduction;
                            t.sides[s] = Side::Quote { price, lots: lots - reduction };
                        }
                    }
                    if let Ok(pair) = reconcile(inputs, t).and_then(&mut check) { return Ok(pair); }
                }
            }
            result
        };
        let origin = base.price_ticks;
        let depth = i64::try_from(base.fair.ladder.len()).map_err(|_| "price domain overflow")?;
        let capacity = [0, 1].map(|s| {
            let last = if s == 0 {
                inputs.touch.bid_ticks.saturating_sub(depth.saturating_sub(1)).max(1)
            } else {
                inputs.touch.ask_ticks.saturating_add(depth.saturating_sub(1)).min((1_i64 << 53)-1)
            };
            (if s == 0 { origin[s].saturating_sub(last) }
            else { last.saturating_sub(origin[s]) }).max(0)
        });
        let eligibility = base.eligibility;
        let proposed = base.sides;
        let admitted = admit(&mut base);
        let present = covered(&base);
        let mut winner = admitted.map(|pair| (base, pair));
        // An in-flight side cannot be replaced. Missing operation evidence is
        // independent of price. Queue withdrawal must precede ordinary work.
        let searchable = (0..2).all(|s| present[s] || matches!(
            eligibility[s], Eligibility::BelowMinimum | Eligibility::DepthUnavailable |
                Eligibility::RiskLimited | Eligibility::ExternalUncertain
        ));
        if searchable && !(winner.is_ok() && present == [true; 2])
            && !matches!(decision.choice, Choice::Cancel { .. })
        {
            // Increasing total outward displacement, then smaller bid displacement.
            // Each lattice point is repriced under every possible external display.
            'grid: for radius in 1..=capacity[0].saturating_add(capacity[1]) {
                for bid in (radius-capacity[1]).max(0)..=radius.min(capacity[0]) {
                    work.check_deadline()?;
                    let prices = [origin[0]-bid, origin[1]+(radius-bid)];
                    let mut candidate = evaluate(Some(prices))?;
                    if candidate.price_ticks != prices || covered(&candidate) != [true; 2] {
                        continue;
                    }
                    if let Ok(pair) = admit(&mut candidate) {
                        winner = Ok((candidate, pair));
                        break 'grid;
                    }
                }
            }
        }
        // A joint request may exceed the remaining request window even
        // though an individual action fits. Solve again with a vacant
        // side fixed at zero. Never suppress a live order or cancellation.
        if let Err(reason) = &winner {
            let reason = reason.clone();
            let first = usize::from(inputs.inventory_lots > 0);
            for skip in [1-first, first] {
                if !matches!(proposed[skip], Side::Quote{..})
                    || inputs.orders.iter().any(|o| o.remaining_lots > 0 && usize::from(o.side < 0) == skip)
                    || matches!(proposed[1-skip], Side::Hold) { continue; }
                work.check_deadline()?;
                let mut isolated = inputs.clone();
                isolated.entry[skip] = false;
                let mut t = target_at(&isolated, model, continuation,
                    Some(origin), &mut projection, Some(&mut frozen), || work.check_deadline())?;
                t.deferred[skip] = Some(reason.clone());
                if let Ok(pair) = admit(&mut t) && !pair.1.commands.is_empty() {
                    winner = Ok((t, pair));
                    break;
                }
            }
        }
        let (target, (desired, plan)) = winner?;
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
) -> Result<super::quote::Target> {
    target_at(inputs, model, continuation, Some(prices),
        &mut super::fair::Projection::new(model), None, || Ok(()))
}

fn target_at(
    inputs: &ControlInputs<'_>,
    model: &super::model::Model,
    continuation: &super::snapshot::LocalContinuation,
    price_bounds: Option<[i64; 2]>,
    projection: &mut super::fair::Projection<'_>,
    mut frozen: Option<&mut Option<(super::fair::Fair, super::fair::Integrals)>>,
    mut charge: impl FnMut() -> Result<()>,
) -> Result<super::quote::Target> {
    let target = if let Some(set) = &inputs.displays {
        use super::quote::Side;
        let mut cut = (*inputs).clone();
        let mut common: Option<super::quote::Target> = None;
        let mut bounds = [f64::INFINITY, f64::NEG_INFINITY];
        let mut envelope = super::quote::ScenarioRisk {
            price_limits: [i64::MAX, i64::MIN],
            uncertainty_ticks: 0.,
            risk_limit_lots: [i64::MAX; 2],
            size_factor: [f64::INFINITY; 2],
        };
        for s in 0..2 {
            if set.affected[s] {
                cut.locked[s] = true;
                cut.displayed_touch[s] = None;
                for row in &mut cut.external_ladder {
                    row[s] = None;
                }
            }
        }
        let held = [0usize, 1].map(|s| inputs.orders.iter()
            .filter(|o| usize::from(o.side < 0) == s)
            .map(|o| o.remaining_lots).max().unwrap_or(0));
        let mut common_price = None;
        let mut forecasts = std::collections::BTreeMap::new();
        loop {
            let mut price_conflict = false;
            let mut prior_integrals = None;
            let mut populated = false;
            for j in 0..set.count {
                charge()?;
                let (touch, features) = set.at(j, &model.market, inputs.official_mark)?;
                if populated && cut.touch == touch && cut.features.as_ref() == Some(&features) {
                    continue;
                }
                populated = true;
                for s in 0..2 {
                    if set.affected[s] {
                        cut.displayed_touch[s] = set.displayed_lots(s, &touch);
                        if let Some(row) = cut.external_ladder.first_mut() {
                            row[s] = Some(touch.depth_lots[s]);
                        }
                    }
                }
                cut.touch = touch;
                cut.features = Some(features);
                // Only the passive boundary changes on the second pass.
                let forecast = if common_price.is_some() {
                    forecasts.remove(&j).ok_or("scenario projection missing")?
                } else {
                    projection.project(&cut, continuation)?
                };
                let (mut next, integrals) = super::quote::target(&cut, continuation, model, forecast, common_price.or(price_bounds))?;
                if let Some(prev) = &common {
                    price_conflict |= (0..2).any(|s| !cut.locked[s] && prev.price_ticks[s] != next.price_ticks[s]);
                }
                envelope.price_limits[0] = envelope.price_limits[0].min(next.price_ticks[0]);
                envelope.price_limits[1] = envelope.price_limits[1].max(next.price_ticks[1]);
                envelope.uncertainty_ticks =
                    envelope.uncertainty_ticks.max(next.fair.uncertainty_ticks);
                for s in 0..2 {
                    envelope.risk_limit_lots[s] =
                        envelope.risk_limit_lots[s].min(next.risk[s].risk_limit_lots);
                    envelope.size_factor[s] = envelope.size_factor[s].min(next.risk[s].size_factor);
                }
                bounds = [bounds[0].min(next.fair.mid), bounds[1].max(next.fair.mid)];
                for s in 0..2 {
                    if cut.locked[s] || next.eligibility[s] == super::quote::Eligibility::Pending {
                        continue;
                    }
                    let side = next.sides[s];
                    next.sides[s] = if let Some(prev) = &common {
                        match (prev.sides[s], side) {
                            (Side::Quote { price, lots }, Side::Quote { price: p, lots: n })
                                if p == price
                                    && prev.fair.horizon_ns == next.fair.horizon_ns =>
                            {
                                Side::Quote {
                                    price,
                                    lots: lots.min(n),
                                }
                            }
                            (Side::Hold, Side::Hold)
                                if prev.eligibility[s] == next.eligibility[s]
                                    && prev.fair.horizon_ns == next.fair.horizon_ns =>
                            {
                                Side::Hold
                            }
                            _ => Side::Withdraw,
                        }
                    } else {
                        side
                    };
                    next.size_lots[s] = match next.sides[s] {
                        Side::Quote { lots, .. } => lots,
                        Side::Withdraw => 0,
                        Side::Hold => held[s],
                    };
                    if matches!(next.sides[s], Side::Withdraw) && next.eligibility[s] != super::quote::Eligibility::QueueLost {
                        next.eligibility[s] = super::quote::Eligibility::ExternalUncertain;
                    }
                }
                if let Some(previous) = common.replace(next)
                    && let Some((index, counts)) = prior_integrals.take()
                {
                    forecasts.insert(index, (previous.fair, counts));
                }
                if common_price.is_none() { prior_integrals = Some((j, integrals)); }
            }
            // Changing a tick changes queue, service, minimum and exit capacity.
            // Reproject only on disagreement, never transplant size to another level.
            if price_conflict && common_price.is_none() {
                common_price = Some(envelope.price_limits);
                if let (Some(previous), Some((index, counts))) = (common.take(), prior_integrals) {
                    forecasts.insert(index, (previous.fair, counts));
                }
                envelope.risk_limit_lots = [i64::MAX; 2];
                envelope.size_factor = [f64::INFINITY; 2];
                continue;
            }
            let mut t = common.ok_or("empty external support")?;
            for s in 0..2 {
                if let Side::Quote { price, lots } = t.sides[s]
                    && (price != envelope.price_limits[s] || lots > envelope.risk_limit_lots[s])
                {
                    return Err("quote outside scenario bounds".into());
                }
            }
            t.scenario_risk = Some(envelope);
            t.external_bounds = Some((bounds, set.count));
            break t;
        }
    } else {
        let forecast = match frozen.as_deref_mut().and_then(Option::take) {
            Some(pair) => pair,
            None => projection.project(inputs, continuation)?,
        };
        let (t, counts) = super::quote::target(inputs, continuation, model, forecast, price_bounds)?;
        if let Some(slot) = frozen { *slot = Some((t.fair.clone(), counts)); }
        t
    };
    Ok(target)
}
