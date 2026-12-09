//! The A0 pieces of the frozen shared interface (#485/#406; final design
//! §1, §2; the full table and units are in the `control` module doc):
//!
//! ```text
//! CoreCut → predict → stage → project → build_rows → evaluate → score
//!         → Desired/Diff → freeze_prediction → mature
//! ```
//!
//! `StageCut` is the CoreCut decomposition shared by every plan of one
//! cut: the market condition leaf, the FIFO queue belief and the Core's
//! obligations; the legal domain is `reference::Domain` of the same cut.
//! Order
//! responsibility stays with the Core: the model state names orders by
//! their real key and generation and carries every unresolved command;
//! `stage` never invents an order or drops an obligation.
//!
//! `stage(cut, plan)` is the model's post-submission state law S_a: the
//! Core's commitments at the cut, then the plan's commands as model Send
//! events (each request counted once, in j_a) or waiting intents, with the
//! Core's normalized FIFO beliefs (the two sides' filtered beliefs taken as
//! their product: each side's belief is filtered by the Core on its own
//! level) and, for every command already in flight, the posterior of its
//! hidden answer phase given no answer by its age (§3:
//! p ← p exp(aD₀)/(p exp(aD₀)1)). A working order without a FIFO belief is
//! Unknown: no uniform or depth-bound default.

use super::interval::Interval;
use super::kernel::generator::ModelState;
use super::kernel::joint_fill;
use super::kernel::phases::PhaseLaw;
use super::reward::ValueVector;
use super::select::ControlInputs;
use crate::Result;

/// One command of a candidate plan, as the model sees it at stage.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlanIntent {
    /// Sent at the decision: a model Send event.
    Send { side: usize, command: joint_fill::PendingCommand },
    /// Held until its predecessors' receipts.
    Wait { side: usize, command: joint_fill::DeferredCommand },
}

pub(crate) type QueueOrder<'a> = Option<(&'a super::execution::OrderBelief, Option<i64>)>;

/// The Core's commitments at the cut as one model state (every queue at
/// its deepest belief atom; `stage` replaces them by the belief), with the
/// working orders whose FIFO belief it reads.
pub(crate) fn core_cut_state<'a>(cut: &'a ControlInputs<'_>) -> Result<(joint_fill::State, [QueueOrder<'a>; 2])> {
    let mut orders = [None; 2];
    let mut queue_orders = [None; 2];
    for order in cut.orders.iter().filter(|order| order.remaining_lots > 0) {
        if order.reduce_only {
            return Err("joint economic kernel requires protective-order successor evidence".into());
        }
        let pending_post = cut.pending.iter().any(|command| {
            command.order_id == order.order_id
                && command.operation == super::model::CommandOperation::Post
        });
        if pending_post && !order.resting {
            continue;
        }
        if !matches!(order.side, -1 | 1) {
            return Err("joint Core cut has an order on an invalid side".into());
        }
        let side = usize::from(order.side < 0);
        if orders[side].is_some() {
            return Err("joint Core cut has more than one working order on a side".into());
        }
        let ahead = order
            .queue_ahead
            .as_ref()
            .and_then(|belief| belief.deepest().try_into().ok())
            .or_else(|| order.same_level_ahead_lots.and_then(|lots| lots.max(0).try_into().ok()))
            .unwrap_or(0);
        orders[side] = Some(joint_fill::Order {
            key: crate::joint::control::OrderKey { id: order.order_id, generation: order.generation },
            price_ticks: order.price_ticks,
            ahead,
            remaining: order.remaining_lots as u64,
        });
        let price_atoms = order.price_ticks.checked_mul(cut.tick_atoms)
            .ok_or("joint working order price exceeds native precision")?;
        let fallback = super::execution::covered_depth_lots(
            cut.book, order.side, price_atoms, cut.lot_atoms,
        );
        queue_orders[side] = Some((order, fallback));
    }

    let mut pending = [None; 2];
    let mut awaiting_receipt = [None; 2];
    let mut deferred = [None; 2];
    for command in &cut.pending {
        if !matches!(command.side, -1 | 1) {
            return Err("joint Core command has an invalid physical side".into());
        }
        let side = usize::from(command.side < 0);
        if command.waiting_after_ack.is_none() && pending[side].is_some() {
            return Err("joint Core cut has more than one command on a side".into());
        }
        if command.command_id == 0 {
            return Err("joint Core command has no committed identity".into());
        }
        let observed_order = cut.orders.iter()
            .find(|order| order.order_id == command.order_id)
            .filter(|order| order.resting && order.remaining_lots > 0);
        let (generation, kind, replacement, observed_outcome) = match command.operation {
            super::model::CommandOperation::Post => {
                if let Some(order) = observed_order {
                    if order.generation != command.order_generation {
                        return Err("joint observed Post generation differs from its Core command".into());
                    }
                    let sent_ns = command.sent_ns
                        .ok_or("joint observed Post has no durable send time")?;
                    if sent_ns > cut.now_ns {
                        return Err("joint observed Post send follows the Core cut".into());
                    }
                    (
                        order.generation,
                        joint_fill::CommandKind::Post,
                        Some(joint_fill::RequestedOrder {
                            price_ticks: order.price_ticks,
                            lots: u64::try_from(order.remaining_lots)
                                .map_err(|_| "joint observed Post remainder is negative")?,
                        }),
                        Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                    )
                } else if command.fully_filled_generation == Some(command.order_generation) {
                    let (_, price, _) = command.post.ok_or("joint filled Post lost its order intent")?;
                    let sent_ns = command.sent_ns.or(command.attempted_ns)
                        .ok_or("joint filled Post has no durable attempt")?;
                    (
                        command.order_generation,
                        joint_fill::CommandKind::Post,
                        Some(joint_fill::RequestedOrder { price_ticks: price, lots: 0 }),
                        Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                    )
                } else {
                    let (_, price, lots) = command.post.ok_or("joint Post lost its order intent")?;
                    let remaining = lots.checked_sub(command.booked_filled_lots)
                        .filter(|&remaining| remaining > 0 && remaining <= lots)
                        .ok_or("joint Post remainder contradicts the Core cut")?;
                    (
                        command.order_generation,
                        joint_fill::CommandKind::Post,
                        Some(joint_fill::RequestedOrder {
                            price_ticks: price,
                            lots: u64::try_from(remaining)
                                .map_err(|_| "joint Post quantity is negative")?,
                        }),
                        None,
                    )
                }
            }
            super::model::CommandOperation::Cancel => (
                command.order_generation,
                joint_fill::CommandKind::Cancel,
                None,
                None,
            ),
            super::model::CommandOperation::Amend => {
                let new_generation = command.new_generation
                    .ok_or("joint Amend lost its requested generation")?;
                let (price, total) = command.amend.ok_or("joint Amend lost its order intent")?;
                if let Some(order) = observed_order.filter(|order| order.generation == new_generation) {
                    let sent_ns = command.sent_ns
                        .ok_or("joint observed Amend has no durable send time")?;
                    if sent_ns > cut.now_ns {
                        return Err("joint observed Amend send follows the Core cut".into());
                    }
                    (
                        new_generation,
                        joint_fill::CommandKind::Amend {
                            previous_generation: command.order_generation,
                        },
                        Some(joint_fill::RequestedOrder {
                            price_ticks: order.price_ticks,
                            lots: u64::try_from(order.remaining_lots)
                                .map_err(|_| "joint observed Amend remainder is negative")?,
                        }),
                        Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                    )
                } else {
                    let lots = total.saturating_sub(command.booked_filled_lots).max(0);
                    let observed = if command.fully_filled_generation == Some(new_generation) {
                        let sent_ns = command.sent_ns.or(command.attempted_ns)
                            .ok_or("joint filled Amend has no durable attempt")?;
                        Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns]))
                    } else {
                        None
                    };
                    (
                        new_generation,
                        joint_fill::CommandKind::Amend {
                            previous_generation: command.order_generation,
                        },
                        Some(joint_fill::RequestedOrder {
                            price_ticks: price,
                            lots: u64::try_from(lots)
                                .map_err(|_| "joint Amend remainder is negative")?,
                        }),
                        observed,
                    )
                }
            }
        };
        let intent = joint_fill::PendingCommand {
            id: command.command_id,
            kind,
            key: crate::joint::control::OrderKey { id: command.order_id, generation },
            replacement,
        };
        if let Some(after_ack) = command.waiting_after_ack {
            if observed_outcome.is_some() || deferred[side].is_some()
                || command.attempted_ns.is_some() || command.sent_ns.is_some()
            {
                return Err("joint waiting command contradicts the Core cut".into());
            }
            deferred[side] = Some(joint_fill::DeferredCommand { command: intent, after_ack });
            continue;
        }
        pending[side] = Some(intent);
        if let Some((outcome, outcome_support_ns)) = observed_outcome {
            awaiting_receipt[side] = Some(joint_fill::AwaitingReceipt {
                outcome,
                outcome_support_ns,
            });
        }
    }

    // External displayed lots at each best level: the public level less
    // the own resting quantity displayed there, whole lots rounded up as
    // the touch depth law counts them (None without coverage).
    let touch_lots = match cut.economic_bbo {
        Some(quote) if cut.lot_atoms > 0 && cut.book.invalid.is_none() => {
            [(1_i8, quote.bid), (-1_i8, quote.ask)].map(|(sign, price)| {
                let coverage = cut.book.coverage.as_ref()?;
                let level = if sign > 0 {
                    (price >= coverage.bid_floor).then(|| cut.book.bids.get(&price).copied().unwrap_or(0))?
                } else {
                    (price <= coverage.ask_ceiling).then(|| cut.book.asks.get(&price).copied().unwrap_or(0))?
                };
                let own_lots: i64 = cut.orders.iter()
                    .filter(|order| order.resting && order.side == sign && order.price_ticks.checked_mul(cut.tick_atoms) == Some(price))
                    .map(|order| order.remaining_lots.max(0))
                    .sum();
                let external = i128::from(level) - i128::from(own_lots) * i128::from(cut.lot_atoms);
                let lot = i128::from(cut.lot_atoms);
                u64::try_from((external.max(0) + lot - 1) / lot).ok()
            })
        }
        _ => [None; 2],
    };
    let mut initial = joint_fill::State {
        market: 0,
        economic_bbo_atoms: cut.economic_bbo.map(|quote| [quote.bid, quote.ask]),
        touch_lots,
        own_level: [None; 2],
        official_mark_exact_atoms: Some(cut.official_mark.exact_atoms()?),
        time: cut.now_ns,
        orders,
        pending,
        deferred,
        awaiting_receipt,
        sent_ns: [None; 2],
        unreported: [None; 2],
        fills: [0; 2],
        inventory: cut.inventory_lots,
        booked_funding: None,
        trading_cash_change: joint_fill::TradingCashChange::default(),
    };
    track_own_levels(cut, &mut initial)?;
    Ok((initial, queue_orders))
}


/// The displayed level at each side's own price behind the best
/// (`State::own_level_price`): the covered public level there less the own
/// resting quantity displayed at it, whole lots rounded up as at the best
/// (untracked outside the covered book). A side already tracked at its own
/// price keeps its level.
fn track_own_levels(cut: &ControlInputs<'_>, initial: &mut joint_fill::State) -> Result<()> {
    if let Some(quote) = cut.economic_bbo
        && cut.lot_atoms > 0 && cut.tick_atoms > 0 && cut.book.invalid.is_none()
        && let Some(coverage) = cut.book.coverage.as_ref()
    {
        for (side, sign) in [(0_usize, 1_i8), (1, -1)] {
            let Some(price_ticks) = initial.own_level_price(side) else { continue };
            if initial.own_level[side].is_some_and(|level| level.price_ticks == price_ticks) {
                continue;
            }
            let price = price_ticks.checked_mul(cut.tick_atoms).ok_or("own level price overflow")?;
            let behind = if sign > 0 { price < quote.bid && price >= coverage.bid_floor } else { price > quote.ask && price <= coverage.ask_ceiling };
            if !behind {
                continue;
            }
            let level = if sign > 0 { cut.book.bids.get(&price) } else { cut.book.asks.get(&price) }.copied().unwrap_or(0);
            let own_lots: i64 = cut.orders.iter()
                .filter(|order| order.resting && order.side == sign && order.price_ticks == price_ticks)
                .map(|order| order.remaining_lots.max(0))
                .sum();
            let external = i128::from(level) - i128::from(own_lots) * i128::from(cut.lot_atoms);
            let lot = i128::from(cut.lot_atoms);
            let lots = u64::try_from((external.max(0) + lot - 1) / lot).map_err(|_| "own level overflow")?;
            initial.own_level[side] = Some(joint_fill::OwnLevel { price_ticks, lots });
        }
    }
    Ok(())
}

/// The plan's commands in the model's terms.
pub(crate) fn plan_intents(cut: &ControlInputs<'_>, plan: &crate::joint::control::Plan) -> Result<Vec<PlanIntent>> {
    let mut intents = Vec::with_capacity(plan.commands.len());
    {
        plan.validate()?;
        if plan.commands.is_empty() {
            return Err("joint Core candidate plan is empty".into());
        }
        let side_for_order = |order_id: u64| {
            cut.orders
                .iter()
                .find(|order| order.order_id == order_id)
                .map(|order| usize::from(order.side < 0))
                .ok_or("joint candidate command names no Core order")
        };
        for command in &plan.commands {
            let (side, pending_command) = match &command.action {
                crate::joint::control::Action::Post { key, side, price, lots } => (
                    usize::from(*side < 0),
                    joint_fill::PendingCommand {
                        id: command.id,
                        kind: joint_fill::CommandKind::Post,
                        key: *key,
                        replacement: Some(joint_fill::RequestedOrder {
                            price_ticks: *price,
                            lots: *lots as u64,
                        }),
                    },
                ),
                crate::joint::control::Action::Cancel { key } => (
                    side_for_order(key.id)?,
                    joint_fill::PendingCommand {
                        id: command.id,
                        kind: joint_fill::CommandKind::Cancel,
                        key: *key,
                        replacement: None,
                    },
                ),
                crate::joint::control::Action::Amend {
                    key,
                    new_generation,
                    price,
                    total_lots,
                } => {
                    let order = cut.orders
                        .iter()
                        .find(|order| order.order_id == key.id)
                        .ok_or("joint candidate amendment names no Core order")?;
                    let side = side_for_order(key.id)?;
                    let remaining = total_lots.saturating_sub(order.filled_lots.max(0));
                    (
                        side,
                        joint_fill::PendingCommand {
                            id: command.id,
                            kind: joint_fill::CommandKind::Amend {
                                previous_generation: key.generation,
                            },
                            key: crate::joint::control::OrderKey { id: key.id, generation: *new_generation },
                            replacement: Some(joint_fill::RequestedOrder {
                                price_ticks: *price,
                                lots: u64::try_from(remaining)
                                    .map_err(|_| "joint candidate amendment remainder is negative")?,
                            }),
                        },
                    )
                }
                crate::joint::control::Action::Reduce { side, lots, limit } => (
                    usize::from(*side < 0),
                    joint_fill::PendingCommand {
                        id: command.id,
                        kind: joint_fill::CommandKind::Reduce,
                        key: crate::joint::control::OrderKey { id: command.id, generation: 0 },
                        replacement: Some(joint_fill::RequestedOrder {
                            price_ticks: limit.unwrap_or(0),
                            lots: u64::try_from(*lots).map_err(|_| "joint reduction size is negative")?,
                        }),
                    },
                ),
            };
            if command.after_ack.is_empty() {
                intents.push(PlanIntent::Send { side, command: pending_command });
            } else {
                if command.after_ack.len() > joint_fill::MAX_COMMAND_DEPENDENCIES {
                    return Err("joint candidate exceeds the waiting command support on its side".into());
                }
                let mut after_ack = [0; joint_fill::MAX_COMMAND_DEPENDENCIES];
                after_ack[..command.after_ack.len()].copy_from_slice(&command.after_ack);
                after_ack.sort_unstable();
                intents.push(PlanIntent::Wait { side, command: joint_fill::DeferredCommand { command: pending_command, after_ack } });
            }
        }
    }

    Ok(intents)
}

/// The phase laws of Post, Cancel and Amend (Unknown laws carried as such).
pub(crate) struct CommandPhases<'a> {
    pub laws: [&'a std::result::Result<PhaseLaw, String>; 3],
}

impl CommandPhases<'_> {
    fn of(&self, kind: joint_fill::CommandKind) -> Result<&PhaseLaw> {
        let index = match kind {
            // A reduction answers on the new-order clock (`market_events`).
            joint_fill::CommandKind::Post | joint_fill::CommandKind::Reduce => 0,
            joint_fill::CommandKind::Cancel => 1,
            joint_fill::CommandKind::Amend { .. } => 2,
        };
        self.laws[index].as_ref().map_err(|reason| {
            if reason.starts_with("Unknown") { reason.clone() } else { format!("Unknown: {reason}") }
        })
    }
}

/// S_a: the normalized post-submission state law and j_a.
#[derive(Clone, Debug)]
pub(crate) struct Staged {
    pub states: Vec<(ModelState, f64)>,
    /// The reward booked by the decision itself: the requests sent now.
    pub immediate: ValueVector,
    /// Total-variation bound of the phase posteriors' truncation.
    pub error: f64,
}

/// The age of each in-flight command at the cut, seconds (None: sent at
/// stage, or not a command in flight).
fn in_flight_ages(cut: &ControlInputs<'_>, state: &joint_fill::State) -> Result<[Option<f64>; 2]> {
    let mut ages = [None; 2];
    for side in 0..2 {
        let Some(command) = state.pending[side] else { continue };
        if state.awaiting_receipt[side].is_some() {
            continue;
        }
        let core = cut.pending.iter().find(|pending| pending.command_id == command.id)
            .ok_or("staged command in flight has no Core command")?;
        let sent = core.sent_ns.or(core.attempted_ns)
            .ok_or("Unknown: an in-flight command has no durable send time")?;
        let age = cut.now_ns.checked_sub(sent).ok_or("in-flight command send follows the cut")?;
        ages[side] = Some(age as f64 / 1e9);
    }
    Ok(ages)
}

/// The public condition leaf of the cut: its Hawkes memory and features
/// read as channel intensities, projected on the release's condition leaves.
pub(crate) fn cut_condition(
    cut: &ControlInputs<'_>, leaves: &super::condition::ConditionLeaves, law: &crate::joint::hawkes::Parameters,
) -> Result<usize> {
    let rates = super::condition::intensities(law, &cut.memory_h, &cut.features)?;
    leaves.project(&rates)
}

pub(crate) fn stage(
    cut: &ControlInputs<'_>,
    condition: usize,
    plan: Option<&crate::joint::control::Plan>,
    phases: &CommandPhases<'_>,
    work: &mut dyn super::inventory::SolverWork,
) -> Result<Staged> {
    StageCut::new(cut, condition, phases, work)?.stage(cut, plan, phases, work)
}

/// The CoreCut decomposition (final design §1) shared by all plans at the
/// same committed cut. A plan changes command intent, never the cut's
/// condition, FIFO and unanswered-phase posteriors.
pub(crate) struct StageCut {
    /// Obligations: the Core's orders, commands in flight, deferred intents,
    /// inventory (lots) and BBO (atoms) as one model state; its `market` is
    /// the MarketCondition, the condition leaf of the cut
    /// (`cut_condition`). Every queue sits at its deepest belief atom until
    /// `stage` replaces it by `queue_belief`.
    obligations: joint_fill::State,
    /// QueueBelief: per side (0 bid, 1 ask), the normalized FIFO belief of
    /// the lots ahead of the working order, (lots ahead, mass); a side
    /// without a working order holds the single atom (0, 1).
    queue_belief: [Vec<(u64, f64)>; 2],
    /// Per side, the posterior of the hidden answer phase of the command in
    /// flight given no answer by its age, (phase, mass).
    phase_laws: [Vec<(u8, f64)>; 2],
    /// Total-variation truncation bound of the phase posteriors.
    error: f64,
}

impl StageCut {
    pub(crate) fn new(
        cut: &ControlInputs<'_>, condition: usize, phases: &CommandPhases<'_>,
        work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Self> {
        let (mut obligations, queue_orders) = core_cut_state(cut)?;
        obligations.market = condition;
        // Phase posteriors of the commands in flight at the cut.
        let ages = in_flight_ages(cut, &obligations)?;
        let mut phase_laws: [Vec<(u8, f64)>; 2] = [vec![(0, 1.0)], vec![(0, 1.0)]];
        let mut error = 0.0;
        for side in 0..2 {
            let (Some(age), Some(command)) = (ages[side], obligations.pending[side]) else { continue };
            let law = phases.of(command.kind)?;
            let posterior = law.unanswered_posterior(age, work)?;
            error += posterior.error;
            phase_laws[side] = posterior.phases.iter().enumerate()
                .filter(|(_, mass)| **mass > 0.0)
                .map(|(phase, mass)| Ok((u8::try_from(phase).map_err(|_| "command phase overflow")?, *mass)))
                .collect::<Result<_>>()?;
        }
        // FIFO beliefs, normalized point masses.
        let belief = |side: usize| -> Result<Vec<(u64, f64)>> {
            let Some((order, _)) = queue_orders[side] else { return Ok(vec![(0, 1.0)]) };
            let belief = order.queue_ahead.as_ref()
                .ok_or("Unknown: a working order has no FIFO belief at the cut")?;
            let atoms = belief.atoms();
            let total: f64 = atoms.iter().map(|(_, mass)| mass).sum();
            if !(total.is_finite() && (total - 1.0).abs() <= 64.0 * f64::EPSILON * atoms.len().max(1) as f64) {
                return Err("Core FIFO belief is not normalized".into());
            }
            atoms.iter().map(|&(ahead, mass)| {
                Ok((u64::try_from(ahead).map_err(|_| "negative Core FIFO belief")?, mass))
            }).collect()
        };
        let queue_belief = [belief(0)?, belief(1)?];
        Ok(Self { obligations, queue_belief, phase_laws, error })
    }

    pub(crate) fn stage(
        &self, cut: &ControlInputs<'_>, plan: Option<&crate::joint::control::Plan>,
        phases: &CommandPhases<'_>, work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Staged> {
        let mut base = self.obligations;
        // The plan: waiting intents, then model Send events, each request once.
        let mut immediate = ValueVector::zero();
        let mut sends = Vec::new();
        if let Some(plan) = plan {
            for intent in plan_intents(cut, plan)? {
                match intent {
                    PlanIntent::Wait { side, command } => {
                        if base.deferred[side].is_some() {
                            return Err("joint candidate exceeds the waiting command support on its side".into());
                        }
                        base.deferred[side] = Some(command);
                    }
                    PlanIntent::Send { side, command } => sends.push((side, command)),
                }
            }
        }
        let send_ns = [cut.now_ns; 2];
        for &(side, command) in &sends {
            if base.apply_change(send_ns, joint_fill::Change::Send { side, command })?.is_some() {
                return Err("a model Send produced a fill".into());
            }
            immediate.resources[super::reward::REQUESTS] =
                immediate.resources[super::reward::REQUESTS].add(Interval::point(1.0))?;
        }
        // A plan's order behind the best starts behind the displayed level at
        // its price in the cut's book.
        track_own_levels(cut, &mut base)?;
        // A command sent now starts its answer law at age 0: its age-0 atom is
        // answered on sending.
        let mut sent_now: [Option<joint_fill::PendingCommand>; 2] = [None; 2];
        for &(side, command) in &sends {
            sent_now[side] = Some(command);
        }
        let queues = &self.queue_belief;
        let phase_laws = &self.phase_laws;
        let count = [queues[0].len(), queues[1].len(), phase_laws[0].len(), phase_laws[1].len()]
            .into_iter().try_fold(1usize, usize::checked_mul).ok_or("staged state count overflow")?;
        work.charge(count)?;
        super::inventory::reserve_solver_items::<(ModelState, f64)>(work, count)?;
        let mut states = Vec::with_capacity(count);
        for &(bid_ahead, bid_mass) in &queues[0] {
            for &(ask_ahead, ask_mass) in &queues[1] {
                for &(bid_phase, bid_phase_mass) in &phase_laws[0] {
                    for &(ask_phase, ask_phase_mass) in &phase_laws[1] {
                        let mut core = base;
                        if let Some(order) = &mut core.orders[0] {
                            order.ahead = bid_ahead;
                        }
                        if let Some(order) = &mut core.orders[1] {
                            order.ahead = ask_ahead;
                        }
                        let mass = bid_mass * ask_mass * bid_phase_mass * ask_phase_mass;
                        if mass > 0.0 {
                            states.push((ModelState { core, phase: [bid_phase, ask_phase] }, mass));
                        }
                    }
                }
            }
        }
        let mut states = immediate_answers(states, sent_now, phases, cut.tick_atoms, send_ns, work)?;
        let total: f64 = states.iter().map(|(_, mass)| mass).sum();
        if !(total > 0.0) {
            return Err("staged state law has no mass".into());
        }
        for (_, mass) in &mut states {
            *mass /= total;
        }
        Ok(Staged { states, immediate, error: self.error })
    }
}

/// The age-0 answer atoms of the commands sent now (§2 stage): a command
/// sent at the decision starts its answer law at age 0, so its immediate
/// atoms are answered on sending: rejection, removal, or the installation
/// of its generation in the visible queue (`market_events::installation`).
pub(crate) fn immediate_answers(
    mut states: Vec<(ModelState, f64)>, sent_now: [Option<joint_fill::PendingCommand>; 2],
    phases: &CommandPhases<'_>, tick_atoms: i64, send_ns: [u64; 2],
    work: &mut dyn super::inventory::SolverWork,
) -> Result<Vec<(ModelState, f64)>> {
    for side in 0..2 {
        let Some(command) = sent_now[side] else { continue };
        let law = phases.of(command.kind)?;
        let answered: f64 = law.immediate.iter().sum();
        if answered == 0.0 {
            continue;
        }
        let branches = usize::from(answered < 1.0) + law.immediate.iter().filter(|&&mass| mass > 0.0).count();
        let count = states.len().checked_mul(branches).ok_or("immediate answer state count overflow")?;
        work.charge(count)?;
        super::inventory::reserve_solver_items::<(ModelState, f64)>(work, count)?;
        let mut next = Vec::with_capacity(count);
        for (state, mass) in states {
            if answered < 1.0 {
                next.push((state, mass * (1.0 - answered)));
            }
            for (outcome, &probability) in law.immediate.iter().enumerate() {
                if probability == 0.0 {
                    continue;
                }
                let effect = match (outcome, command.kind) {
                    (2, _) => joint_fill::Effect::Reject,
                    // Ordinary decisions never stage a reduction: the
                    // disposal's reductions are rows of the terminal segment.
                    (_, joint_fill::CommandKind::Reduce) => {
                        return Err("Unknown: an immediate reduction answer is priced only in the terminal segment".into());
                    }
                    (_, joint_fill::CommandKind::Cancel) | (1, _) => joint_fill::Effect::Cancel,
                    (0, joint_fill::CommandKind::Post | joint_fill::CommandKind::Amend { .. }) => {
                        // The generation joins the visible queue at its price.
                        let mut answered_state = state;
                        let pending = answered_state.core.pending[side].ok_or("staged command is not in flight")?;
                        for change in super::kernel::market_events::installation(&answered_state.core, side, pending, tick_atoms)? {
                            if let joint_fill::Change::EconomicBbo(bbo) = change {
                                answered_state.core.economic_bbo_atoms = bbo;
                            } else {
                                answered_state.core.apply_change(send_ns, change)?;
                            }
                        }
                        next.push((answered_state, mass * probability));
                        continue;
                    }
                    _ => unreachable!(),
                };
                let mut answered_state = state;
                answered_state.core.apply_change(send_ns, joint_fill::Change::Resolve { side, command: command.id, effect })?;
                next.push((answered_state, mass * probability));
            }
        }
        states = next;
    }
    Ok(states)
}
