//! The integration pieces of the frozen shared interface (final design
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
//! events or waiting intents, with the
//! Core's normalized FIFO beliefs (a product reference with a coupling
//! error bound for dependence absent from the marginals) and, for every command already in flight, the posterior of its
//! hidden answer phase given no answer by its age (§3:
//! p ← p exp(aD₀)/(p exp(aD₀)1)). A working order without a FIFO belief is
//! Unknown: no uniform or depth-bound default.

use super::interval::Interval;
use super::kernel::generator::ModelState;
use super::kernel::joint_fill;
use super::kernel::phases::PhaseLaw;
use super::select::ControlInputs;
use crate::Result;

/// One command of a candidate plan, as the model sees it at stage.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlanIntent {
    /// Sent at the decision: a model Send event.
    Send { side: usize, command: joint_fill::PendingCommand },
}

pub(crate) type QueueOrder<'a> = Option<&'a super::execution::OrderBelief>;

/// The Core's commitments at the cut as one model state, with the working
/// orders whose FIFO belief `StageCut` reads. The state carries no queue
/// coordinate (`Order::ahead` 0): `StageCut::stage` writes the Trader's
/// weighted FIFO belief into every staged state.
pub(crate) fn core_cut_state<'a>(cut: &'a ControlInputs<'_>) -> Result<(joint_fill::State, [QueueOrder<'a>; 2])> {
    let mut orders = [None; 2];
    let mut queue_orders = [None; 2];
    for order in cut.orders.iter().filter(|order| order.remaining_lots > 0) {
        // A protective reduction is the reduction slot's, from its command
        // (`ControlInputs::reductions`), never a side's working order.
        if order.reduce_only {
            continue;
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
        orders[side] = Some(joint_fill::Order {
            key: crate::joint::control::OrderKey { id: order.order_id, generation: order.generation },
            price_ticks: order.price_ticks,
            // Not a belief and never read as one: the cut's queue is the
            // Trader's weighted FIFO belief, which `StageCut::stage` writes
            // into every staged state from `StageCut::belief`; the other
            // readers of this state do not read the lots ahead
            // (`Observable::of` hides them, the fill targets read key,
            // price and remainder only).
            ahead: 0,
            remaining: order.remaining_lots as u64,
        });
        order.price_ticks.checked_mul(cut.tick_atoms)
            .ok_or("joint working order price exceeds native precision")?;
        queue_orders[side] = Some(order);
    }

    let mut pending = [None; 2];
    let mut awaiting_receipt = [None; 2];
    let mut deferred = [None; 2];
    for command in &cut.pending {
        if !matches!(command.side, -1 | 1) {
            return Err("joint Core command has an invalid physical side".into());
        }
        let side = usize::from(command.side < 0);
        if !command.waiting && pending[side].is_some() {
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
        if command.waiting {
            if observed_outcome.is_some() || deferred[side].is_some()
                || command.attempted_ns.is_some() || command.sent_ns.is_some()
            {
                return Err("joint waiting command contradicts the Core cut".into());
            }
            deferred[side] = Some(joint_fill::DeferredCommand { command: intent });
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
    // the touch depth law counts them (None without coverage). Only the
    // quantity confirmed on the book is subtracted: the effect of a command
    // in flight (a placement, cancel or amendment unanswered) is
    // represented by its phase law (final design §4.3).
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
        rounded_mark: false,
        isolated_basis: cut.isolated_basis,
        time: cut.now_ns,
        orders,
        pending,
        deferred,
        awaiting_receipt,
        sent_ns: [None; 2],
        unreported: [None; 2],
        // The Core's observable bound on the lots ahead of each working
        // order, the policy memory at the cut (`Observable::observe`). The
        // Core's bound is the running minimum of the displayed level with
        // the order itself in it; on the memory's external basis the
        // order's own displayed remainder comes off (its remainder only
        // falls, so this still bounds every external level seen since).
        // A reached order stays at 0.
        seen_remaining: orders.map(|order| order.map(|order| (order.key, order.remaining))),
        ahead_bound: std::array::from_fn(|side| {
            let order = orders[side]?;
            let belief = queue_orders[side]?;
            belief.same_level_ahead_lots.map(|lots| {
                let external = lots.saturating_sub(belief.remaining_lots.max(0)).max(0);
                (order.key, u64::try_from(external).unwrap_or(0))
            })
        }),
        fills: [0; 2],
        inventory: cut.inventory_lots,
        reduce: None,
    };
    // The Core's protective reduction in flight, in its slot: its command,
    // and the lots it executed that the ledger has not booked (the model
    // moves the inventory at the execution; the Trader still sees the
    // booked position, `Observable::of`). An answered reduction whose
    // report the Core does not hold is Unknown.
    match cut.reductions.as_slice() {
        [] => {}
        [reduction] => {
            let side = match reduction.side {
                1 => 0,
                -1 => 1,
                _ => return Err("the cut's reduction has an invalid side".into()),
            };
            let executed = match (reduction.unbooked_filled_lots, reduction.resolved) {
                (Some(lots), _) => Some(u64::try_from(lots).map_err(|_| "negative unbooked reduction lots")?),
                (None, false) => None,
                (None, true) => {
                    return Err("Unknown: the cut's answered reduction has no execution report".into());
                }
            };
            let requested = reduction.lots.checked_sub(reduction.booked_filled_lots)
                .and_then(|lots| u64::try_from(lots).ok())
                .ok_or("the cut's reduction booked more than it requested")?;
            if let Some(executed) = executed {
                if executed > requested {
                    return Err("Unknown: unbooked reduction exceeds remaining request".into());
                }
                let lots = i64::try_from(executed).map_err(|_| "reduction lots overflow")?;
                initial.inventory = if side == 0 { initial.inventory.checked_add(lots) } else { initial.inventory.checked_sub(lots) }
                    .ok_or("reduction inventory overflow")?;
            }
            initial.reduce = Some(joint_fill::InFlightReduce {
                side,
                command: joint_fill::PendingCommand {
                    id: reduction.command_id,
                    kind: joint_fill::CommandKind::Reduce,
                    key: crate::joint::control::OrderKey { id: reduction.command_id, generation: 0 },
                    replacement: Some(joint_fill::RequestedOrder {
                        price_ticks: reduction.limit_ticks.unwrap_or(0), lots: requested,
                    }),
                },
                phase: 0,
                executed,
            });
        }
        _ => return Err("Unknown: the cut holds more than one protective reduction".into()),
    }
    if initial.inventory != cut.inventory_lots && initial.inventory != 0 {
        return Err("Unknown: an unbooked reduction requires an updated collateral cut".into());
    }
    // A flat isolated account need not have a position-risk row. There
    // is no carried position principal or margin. Seed the coordinate
    // before hidden fills and future executions so the first opening
    // posts its own margin and fee. Never infer a nonflat basis.
    if initial.inventory == 0
        && (cut.contract.liquidation_fee_18.is_some() || initial.isolated_basis.is_some())
    {
        initial.isolated_basis = Some([0; 2]);
    }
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
            intents.push(PlanIntent::Send { side, command: pending_command });
        }
    }

    Ok(intents)
}

/// The phase laws of Post, Cancel and Amend (Unknown laws carried as such).
pub(crate) struct CommandPhases<'a> {
    pub laws: [&'a std::result::Result<PhaseLaw, String>; 3],
    /// The Maker fee law (official schedule with the measured residual,
    /// as `RowEconomics::ordinary`) pricing the own fills matched before
    /// the cut and not yet reported (`StageCut`). None: Unknown wherever
    /// the belief holds such a fill.
    pub fill_fee: Option<super::reward::MakerFee>,
}

impl CommandPhases<'_> {
    pub(crate) fn waits_for_answer(&self, kind: joint_fill::CommandKind) -> bool {
        self.of(kind).is_ok_and(|law| law.immediate.iter().all(|mass| *mass == 0.0))
    }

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

/// Physical successor, common reconciled cut wealth and conditional cash.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Branch {
    pub state: ModelState,
    pub wealth: Option<Interval>,
    pub cash: Interval,
    pub mass: f64,
}

/// S_a: the normalized post-submission state law with cash recorded per branch.
#[derive(Clone, Debug)]
pub(crate) struct Staged {
    /// With exact marginals, dependence can only redistribute mass
    /// among the enumerated product atoms, including immediate answers.
    pub support_only: bool,
    pub states: Vec<Branch>,
    /// Probability error of `states` as a total-variation distance (½ L1;
    /// probability units). A value read over the law moves by at most this
    /// times the span of the values read (utility units), the economic error the
    /// decision carries into ε_num (`decide`: `error · span(V)`). Value reads carry their own
    /// outward-rounded utility intervals.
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
/// condition or the Trader's belief over the latent coordinates.
///
/// The belief is the conditional law the Trader keeps from its observed
/// history (`execution::QueueBelief` per working order, the command phase
/// posterior per command in flight), never a hidden true state. It is held
/// once as a weighted joint support over the latent coordinates of the
/// model state (`Order::ahead`, `ModelState::phase`); every plan maps the
/// same support onto its own post-submission state.
///
/// Conditional structure of the support (§3, maintainer decision of
/// 2026-12-09 on QueueBelief/PhaseBelief):
/// - A side carries a queue coordinate only while the Core holds a working
///   order on it, and a phase coordinate only while a command of the cut is
///   unanswered on it; a coordinate the side's responsibilities do not have
///   is not expanded.
/// - Only the command ages and queue marginals are observed. The product
///   is a quadrature reference. Shared delays and queue/phase dependence
///   are covered by the coupling bound in `dependence_tv`.
/// - Own fills matched but not yet reported are one coordinate of the
///   side's queue law (`QueueBelief::joint_atoms`): (A, U) with U the service
///   past the front since the last private report, U > 0 only at A = 0
///   (FIFO). The side's hidden fill is f = min(Q, U), Q the remaining lots
///   the Trader sees; each atom with f > 0 is staged as that service
///   applied before the plan's sends (`Change::Serve` at A = 0: inventory,
///   booked cash at the Maker fee, the unreported record and the netting
///   of an Amend in flight). The entire (A, U) law is one factor.
pub(crate) struct StageCut {
    wealth: Option<Interval>,
    /// Obligations: the Core's orders, commands in flight, deferred intents,
    /// inventory (lots) and BBO (atoms) as one model state; its `market` is
    /// the MarketCondition, the condition leaf of the cut
    /// (`cut_condition`). The latent coordinates are filled from `belief`.
    obligations: joint_fill::State,
    /// The joint belief over the latent coordinates, held as its two side
    /// factors (the product reference, see above): per side atom,
    /// the lots ahead of the side's working order (None: no working order),
    /// the own lots matched and unreported (0 without them), the hidden
    /// answer phase of its command in flight (0 without one), and its
    /// probability. The product is never materialized: `stage` enumerates
    /// it lazily into its merged law (FINAL_SYSTEM_DESIGN §2), so the cut
    /// holds n_b + n_a atoms, not n_b·n_a. Each side's atoms are distinct
    /// with positive mass summing to one up to rounding.
    sides: [SideLaw; 2],
    /// Probability error of the belief, as a total-variation distance (½ of
    /// the L1 distance between the support and the conditional law it
    /// stands for; probability units, no money): phase truncation,
    /// rounding and dependence unidentified by the observed marginals.
    probability_tv: f64,
    retained_mismatch: f64,
    phase_support_complete: bool,
    /// The posterior of the answer phase of the Core's reduction in flight
    /// and unanswered at the cut, (phase, mass); the single atom (0, 1)
    /// otherwise. Included in the same coupling bound as ordinary commands.
    reduce_phase: Vec<(u8, f64)>,
}

/// One side's conditional law at the cut: (lots ahead, unreported own
/// fill, phase, mass).
type SideAtom = (Option<u64>, u64, u8, [f64; 2]);

struct SideLaw {
    queue: Option<Vec<(u64, u64, f64)>>,
    phases: Option<Vec<(u8, f64)>>,
}

impl SideLaw {
    fn atoms(&self) -> impl Iterator<Item = SideAtom> + '_ {
        let queue = self.queue.as_deref().unwrap_or(&[(0, 0, 1.0)]);
        let phases = self.phases.as_deref().unwrap_or(&[(0, 1.0)]);
        queue.iter().flat_map(move |&(ahead, fill, qm)| {
            let ahead = self.queue.is_some().then_some(ahead);
            phases.iter().map(move |&(phase, pm)| (ahead, fill, phase, [qm, pm]))
        })
    }

    fn no_hidden_fill(&self) -> bool {
        self.queue.as_ref().is_none_or(|q| q.iter().all(|atom| atom.1 == 0))
    }
}

fn joint_atoms(sides: &[SideLaw; 2]) -> impl Iterator<Item = ([Option<u64>; 2], [u64; 2], [u8; 2], [f64; 4])> + '_ {
    sides[0].atoms().flat_map(move |(b, bf, bp, bm)| {
        sides[1].atoms().map(move |(a, af, ap, am)| ([b, a], [bf, af], [bp, ap], [bm[0], bm[1], am[0], am[1]]))
    })
}

fn side_law(
    mut queue: Option<Vec<(u64, u64, f64)>>, mut phases: Option<Vec<(u8, f64)>>,
    work: &mut dyn super::inventory::SolverWork,
) -> Result<SideLaw> {
    // Charge factor scans here. Stage charges each visited product atom.
    if let Some(q) = &mut queue {
        work.charge(q.len())?;
        if q.iter().any(|atom| !atom.2.is_finite() || atom.2 < 0.0) {
            return Err("invalid belief factor".into());
        }
        q.retain(|atom| atom.2 != 0.0);
    }
    if let Some(p) = &mut phases {
        work.charge(p.len())?;
        if p.iter().any(|atom| !atom.1.is_finite() || atom.1 < 0.0) {
            return Err("invalid belief factor".into());
        }
        p.retain(|atom| atom.1 != 0.0);
    }
    let law = SideLaw { queue, phases };
    if law.atoms().next().is_none() {
        return Err("staged belief has no mass".into());
    }
    Ok(law)
}

fn mismatch<T>(law: &[T], mass: impl Fn(&T) -> f64,
    work: &mut dyn super::inventory::SolverWork,
) -> Result<f64> {
    if law.len() <= 1 { return Ok(0.); }
    work.charge(law.len())?;
    let mut total = Interval::point(0.);
    let mut same = Interval::point(0.);
    for atom in law {
        let p = Interval::point(mass(atom));
        total = total.add(p)?;
        same = same.add(p.square()?)?;
    }
    Ok(Interval::point(1.).sub(same.div_positive(total.square()?)?)?.upper.clamp(0., 1.))
}

/// Couple any joint law with these marginals to the product reference.
/// Keep one coordinate and redraw all others independently. Each redraw
/// differs with probability 1 - sum(p²). A union bound holds even for
/// perfectly shared delays. Keeping the most diffuse factor costs least.
/// This bound requires staging all supported combinations before scoring.
fn dependence_tv(sides: &[SideLaw; 2], reduction: &[(u8, f64)],
    work: &mut dyn super::inventory::SolverWork,
) -> Result<(f64, f64)> {
    let mut errors = [0.; 5];
    for (i, side) in sides.iter().enumerate() {
        if let Some(q) = &side.queue { errors[2*i] = mismatch(q, |a| a.2, work)?; }
        if let Some(p) = &side.phases { errors[2*i+1] = mismatch(p, |a| a.1, work)?; }
    }
    errors[4] = mismatch(reduction, |a| a.1, work)?;
    errors.sort_unstable_by(f64::total_cmp);
    let mut bound = Interval::point(0.);
    for &e in &errors[..4] {
        if e > 0. { bound = bound.add(Interval::point(e))?; }
    }
    Ok((bound.upper.min(1.), errors[4]))
}

impl StageCut {
    /// A flat cut has zero immediate cash from submitting ordinary orders.
    /// Immediate answers can install or remove orders and move the BBO,
    /// but they cannot fill. At most four branches are made per side.
    pub(crate) fn zero_reward_support(&self) -> Option<(Interval, f64)> {
        (self.obligations.inventory == 0 && self.sides.iter().all(SideLaw::no_hidden_fill))
            .then_some((self.wealth?, self.probability_tv))
    }

    pub(crate) fn new(
        cut: &ControlInputs<'_>, condition: usize, phases: &CommandPhases<'_>,
        work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Self> {
        let (mut obligations, queue_orders) = core_cut_state(cut)?;
        obligations.market = condition;
        // Phase posteriors of the commands in flight at the cut: the L1
        // bound of each normalized posterior's truncation and rounding.
        let ages = in_flight_ages(cut, &obligations)?;
        let mut phase_laws: [Option<Vec<(u8, f64)>>; 2] = [None, None];
        let mut probability_l1 = Interval::point(0.0);
        let mut reduce_phase = vec![(0u8, 1.0)];
        if let Some(reduce) = obligations.reduce.filter(|reduce| reduce.executed.is_none()) {
            let reduction = cut.reductions.iter().find(|reduction| reduction.command_id == reduce.command.id)
                .ok_or("the cut's reduction slot has no Core command")?;
            let sent = reduction.sent_ns.or(reduction.attempted_ns)
                .ok_or("Unknown: a reduction in flight has no durable send time")?;
            let age = cut.now_ns.checked_sub(sent).ok_or("reduction send follows the cut")? as f64 / 1e9;
            let posterior = phases.of(joint_fill::CommandKind::Reduce)?.unanswered_posterior(age, work)?;
            probability_l1 = probability_l1.add(Interval::point(posterior.error))?;
            reduce_phase = posterior.phases.iter().enumerate()
                .filter(|(_, mass)| **mass > 0.0)
                .map(|(phase, mass)| Ok((u8::try_from(phase).map_err(|_| "reduction phase overflow")?, *mass)))
                .collect::<Result<_>>()?;
        }
        for side in 0..2 {
            let (Some(age), Some(command)) = (ages[side], obligations.pending[side]) else { continue };
            let law = phases.of(command.kind)?;
            let posterior = law.unanswered_posterior(age, work)?;
            probability_l1 = probability_l1.add(Interval::point(posterior.error))?;
            phase_laws[side] = Some(posterior.phases.iter().enumerate()
                .filter(|(_, mass)| **mass > 0.0)
                .map(|(phase, mass)| Ok((u8::try_from(phase).map_err(|_| "command phase overflow")?, *mass)))
                .collect::<Result<_>>()?);
        }
        // FIFO beliefs of the working orders, normalized point masses. The
        // Core's belief is normalized; the floating-point deviation of its
        // atoms' sum from one is the L1 mass the normalization at the end
        // of `stage` moves, counted in the probability error.
        let mut queue_l1 = [0.0_f64; 2];
        let mut queue = |side: usize| -> Result<Option<Vec<(u64, u64, f64)>>> {
            let Some(order) = queue_orders[side] else { return Ok(None) };
            let belief = order.queue_ahead.as_ref()
                .ok_or("Unknown: a working order has no FIFO belief at the cut")?;
            // The joint (A, U) law; the hidden fill is min(Q, U).
            let mut count = 0usize;
            let mut total = Interval::point(0.0);
            for (_, _, mass) in belief.joint_atoms() {
                work.charge(1)?;
                if !mass.is_finite() || mass < 0.0 { return Err("invalid FIFO probability".into()); }
                count += 1;
                total = total.add(Interval::point(mass))?;
            }
            super::inventory::reserve_solver_items::<(u64, u64, f64)>(work, count)?;
            let delta = total.sub(Interval::point(1.0))?;
            queue_l1[side] = delta.upper.max(-delta.lower);
            if total.lower <= 0.0 || queue_l1[side] > 64.0 * f64::EPSILON * count.max(1) as f64 {
                return Err("Core FIFO belief is not normalized".into());
            }
            let remaining = u64::try_from(order.remaining_lots).map_err(|_| "negative remaining lots")?;
            let mut merged = Vec::new();
            merged.try_reserve_exact(count).map_err(|_| {
                super::inventory::allocation_refused(work, "queue support allocation failed")
            })?;
            for (ahead, unreported, mass) in belief.joint_atoms() {
                let ahead = u64::try_from(ahead).map_err(|_| "negative Core FIFO belief")?;
                let fill = u64::try_from(unreported).map_err(|_| "negative unreported fill")?.min(remaining);
                merged.push((ahead, fill, mass));
            }
            merged.sort_unstable_by_key(|&(ahead, fill, _)| (ahead, fill));
            // Capping unreported fills at the remaining lots can merge
            // distinct atoms. Carry the rounding of each merge into L1.
            let mut kept = 0usize;
            for i in 0..merged.len() {
                let (ahead, fill, mass) = merged[i];
                if kept > 0 && (merged[kept - 1].0, merged[kept - 1].1) == (ahead, fill) {
                    let slot = &mut merged[kept - 1].2;
                    let sum = Interval::point(*slot).add(Interval::point(mass))?;
                    *slot += mass;
                    let residual = sum.sub(Interval::point(*slot))?;
                    queue_l1[side] = Interval::point(queue_l1[side])
                        .add(Interval::point(residual.upper.max(-residual.lower)))?.upper;
                } else {
                    merged[kept] = (ahead, fill, mass);
                    kept += 1;
                }
            }
            merged.truncate(kept);
            Ok(Some(merged))
        };
        let [bid_phases, ask_phases] = phase_laws;
        let (bid_queue, ask_queue) = (queue(0)?, queue(1)?);
        let sides = [side_law(bid_queue, bid_phases, work)?, side_law(ask_queue, ask_phases, work)?];
        let phase_support_complete = probability_l1.upper == 0.0;
        for l1 in queue_l1 { probability_l1 = probability_l1.add(Interval::point(l1))?; }
        let (dependence, retained_mismatch) = dependence_tv(&sides, &reduce_phase, work)?;
        let probability_tv = Interval::point(dependence).add(probability_l1.scale(0.5)?)?.upper.min(1.);
        Ok(Self { wealth: cut.economic_wealth, obligations, sides, probability_tv, retained_mismatch, reduce_phase,
            phase_support_complete })
    }

    pub(crate) fn stage(
        &self, cut: &ControlInputs<'_>, plan: Option<&crate::joint::control::Plan>,
        phases: &CommandPhases<'_>, work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Staged> {
        // The B-tree dies inside stage_inner, even on an early refusal.
        super::inventory::with_workspace(work, |stage: &Staged| super::inventory::vec_heap(&stage.states),
            |work| self.stage_inner(cut, plan, phases, work))
    }

    fn stage_inner(
        &self, cut: &ControlInputs<'_>, plan: Option<&crate::joint::control::Plan>,
        phases: &CommandPhases<'_>, work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Staged> {
        // The plan: waiting intents, then model Send events, each request once.
        let mut sends = Vec::new();
        if let Some(plan) = plan {
            for intent in plan_intents(cut, plan)? {
                let PlanIntent::Send { side, command } = intent;
                sends.push((side, command));
            }
        }
        let send_ns = [cut.now_ns; 2];
        // The plan's sends on a cut state whose hidden fills are applied:
        // a Send never fills; a plan's order behind the best starts behind
        // the displayed level at its price in the cut's book.
        let submit = |core: &mut joint_fill::State| -> Result<()> {
            for &(side, command) in &sends {
                if core.apply_change(send_ns, joint_fill::Change::Send { side, command })?.is_some() {
                    return Err("a model Send produced a fill".into());
                }
            }
            track_own_levels(cut, core)
        };
        let mut base = self.obligations;
        submit(&mut base)?;
        // A command sent now starts its answer law at age 0: its age-0 atom is
        // answered on sending.
        let mut sent_now: [Option<joint_fill::PendingCommand>; 2] = [None; 2];
        // Add the newly sent requests to the same coupling as outstanding
        // requests. A simultaneous response and a delayed one may share a
        // connection. Keep the most diffuse coordinate across all factors.
        let mut direct = self.sides.iter().all(SideLaw::no_hidden_fill);
        let mut retained = self.retained_mismatch;
        let mut error = self.probability_tv;
        for &(side, command) in &sends {
            sent_now[side] = Some(command);
            let [accept, cancel, reject] = phases.of(command.kind)?.immediate;
            direct &= [accept, cancel, reject] == [0.; 3];
            let delayed = (1. - (accept + cancel + reject)).max(0.);
            let masses = [accept, cancel, reject, delayed];
            if masses.iter().filter(|&&p| p > 0.).count() > 1 {
                let next = mismatch(&masses, |&p| p, work)?;
                if retained > 0. {
                    error = Interval::point(error).add(Interval::point(retained.min(next)))?.upper.min(1.);
                }
                retained = retained.max(next);
            }
        }
        // The hidden fills' pricing: the Maker law of the ordinary rows.
        let pricing = phases.fill_fee.map(|maker_fee| joint_fill::EventPricing { contract: cut.contract, maker_fee, taker_fee: None });
        // The shared belief on this plan's state, enumerated lazily: each
        // product atom is built, answered (`immediate_answers_into`) and
        // merged at once. Identical physical successors with the same booked
        // cash (e.g. every queue atom of an order an immediate answer
        // removed) are one branch of the law; the cash is keyed by its exact
        // bounds. Only the merged law is held; its growth is admitted entry
        // by entry at its real type (`reserve_tree_entry`).
        type Key = (ModelState, [u64; 2]);
        let mut merged: std::collections::BTreeMap<Key, (Interval, Interval)> = std::collections::BTreeMap::new();
        // Without fills or immediate effects, queue and phase coordinates
        // survive unchanged. Write directly to the output, keeping only
        // interval masses alongside it instead of a second tree of states.
        let mut states = Vec::<Branch>::new();
        let mut weights = Vec::<Interval>::new();
        if direct {
            let count = self.sides.iter().try_fold(self.reduce_phase.len(), |n, side| {
                n.checked_mul(side.queue.as_ref().map_or(1, Vec::len))?
                    .checked_mul(side.phases.as_ref().map_or(1, Vec::len))
            }).ok_or("staged support overflow")?;
            if count > work.remaining() { work.charge(count)?; }
            super::inventory::reserve_solver_items::<Branch>(work, count)?;
            super::inventory::reserve_solver_items::<Interval>(work, count)?;
            states.try_reserve_exact(count).map_err(|_| super::inventory::allocation_refused(work, "staged branch allocation failed"))?;
            weights.try_reserve_exact(count).map_err(|_| super::inventory::allocation_refused(work, "staged mass allocation failed"))?;
        }
        let per_atom = sends.len().saturating_add(1);
        for &(reduce_phase, reduce_mass) in &self.reduce_phase {
        for (ahead, fill, phase, factors) in joint_atoms(&self.sides) {
            let mass = factors.into_iter().try_fold(Interval::point(reduce_mass), Interval::scale)?;
            if mass.lower <= 0.0 {
                return Err("Unknown: invalid staged probability".into());
            }
            work.charge(per_atom)?;
            let mut cash = Interval::point(0.0);
            let mut core = if fill == [0, 0] {
                base
            } else {
                // Service matched before the cut, applied before the plan.
                let mut hidden = self.obligations;
                let interleaved = hidden.isolated_basis.is_some() && !fill.contains(&0);
                let mut limits = [0; 2];
                let mut fees = [Interval::point(0.0); 2];
                for side in 0..2 {
                    if fill[side] == 0 {
                        continue;
                    }
                    let pricing = pricing.as_ref()
                        .ok_or("Unknown: an unreported own fill has no Maker fee law at the cut")?;
                    let price_ticks = hidden.orders[side].as_mut()
                        .map(|order| { order.ahead = 0; order.price_ticks })
                        .ok_or("an unreported fill on a side without a working order")?;
                    let prior = hidden.inventory;
                    let price = hidden.economic_bbo_atoms
                        .map(|[bid, ask]| super::reward::EconomicPrice::from_bbo_atoms(bid, ask)).transpose()?;
                    let Some(executed) = hidden.apply_change(send_ns, joint_fill::Change::Serve { side, price_ticks, lots: fill[side] })? else {
                        return Err("an unreported fill did not execute".into());
                    };
                    // Continuation rows start at the post-fill inventory
                    // marked at X. Include z·X here just as on a later
                    // generator edge, or the execution principal survives
                    // even after closing the position at the same price.
                    let (profit, _) = pricing.maker_execution(price, executed)?;
                    if hidden.isolated_basis.is_some() {
                        let limit = executed.price_ticks.checked_mul(cut.contract.units().tick).ok_or("fill price overflow")?;
                        let fee = pricing.maker_fee.split_lot(executed.price_ticks)
                            .ok_or("Unknown: isolated fill fee unavailable")?.mul(Interval::from_integer(executed.lots.into()))?;
                        if interleaved {
                            limits[side] = limit;
                            fees[side] = fee;
                        } else {
                            hidden.collateral_fill(cut.contract, prior, limit, fee)?;
                        }
                    }
                    cash = cash.add(profit)?;
                }
                if interleaved {
                    hidden.isolated_basis = Some(hidden_basis(self.obligations, cut.contract, fill, limits, work)?);
                    // Each debit or rebate can survive in the final basis
                    // in any fraction from zero to one after reductions.
                    for fee in fees {
                        hidden.collateral_cash(cut.contract, Interval::point(0.0).sub(fee)?)?;
                    }
                }
                submit(&mut hidden)?;
                hidden
            };
            for side in 0..2 {
                match (&mut core.orders[side], ahead[side]) {
                    (Some(order), Some(lots)) => order.ahead = lots,
                    // A hidden fill of the whole remaining order removed it.
                    (None, Some(_)) if fill[side] > 0 => {}
                    (None, None) => {}
                    // The plan never installs or removes an order at stage:
                    // a Send changes orders only at its effect.
                    _ => return Err("staged order differs from the cut's queue belief".into()),
                }
            }
            if let Some(reduce) = &mut core.reduce {
                reduce.phase = reduce_phase;
            }
            let state = ModelState { print_exit: false, core, phase, funding_cursor: 0 };
            if direct {
                states.push(Branch { state, wealth: cut.economic_wealth, cash, mass: 0. });
                weights.push(mass);
                continue;
            }
            immediate_answers_into(0, state, cash, mass, sent_now, phases, cut, send_ns, work, &mut |state, cash, mass, work| {
                if mass.lower <= 0.0 { return Err("Unknown: invalid immediate answer mass".into()); }
                let key = (state, [cash.lower.to_bits(), cash.upper.to_bits()]);
                if let Some(entry) = merged.get_mut(&key) {
                    entry.1 = entry.1.add(mass)?;
                } else {
                    super::inventory::reserve_tree_entry(work, &merged)?;
                    merged.insert(key, (cash, mass));
                }
                Ok(())
            })?;
        }
        }
        if !direct {
            super::inventory::reserve_solver_items::<Branch>(work, merged.len())?;
            super::inventory::reserve_solver_items::<Interval>(work, merged.len())?;
            states.try_reserve_exact(merged.len()).map_err(|_| super::inventory::allocation_refused(work, "staged branch allocation failed"))?;
            weights.try_reserve_exact(merged.len()).map_err(|_| super::inventory::allocation_refused(work, "staged mass allocation failed"))?;
            for ((state, _), (cash, weight)) in merged {
                states.push(Branch { state, wealth: cut.economic_wealth, cash, mass: 0. });
                weights.push(weight);
            }
        }
        let total = weights.iter().try_fold(Interval::point(0.), |sum, mass| sum.add(*mass))?;
        if total.lower <= 0. { return Err("staged state law has no mass".into()); }
        // The reader normalizes the stored points again. Bound the
        // distance to both normalizations, even if the f64 sum looks exact.
        let mut l1 = Interval::point(0.0);
        let mut stored = Interval::point(0.0);
        let singleton = states.len() == 1;
        for (branch, weight) in states.iter_mut().zip(weights) {
            let share = if singleton { Interval::point(1.0) } else { weight.div_positive(total)?.probability()? };
            let mass = share.midpoint().clamp(share.lower, share.upper);
            if mass <= 0.0 { return Err("Unknown: normalized probability underflows".into()); }
            let delta = share.sub(Interval::point(mass))?;
            l1 = l1.add(Interval::point(delta.upper.max(-delta.lower)))?;
            stored = stored.add(Interval::point(mass))?;
            branch.mass = mass;
        }
        let delta = stored.sub(Interval::point(1.0))?;
        l1 = l1.add(Interval::point(delta.upper.max(-delta.lower)))?;
        error = Interval::point(error).add(l1.scale(0.5)?)?.upper.min(1.0);
        Ok(Staged { states, error, support_only: self.phase_support_complete })
    }
}

/// The queue law identifies cumulative fills on each side, not their
/// interleaving. At each (buys, sells) the position is fixed. Each
/// collateral update is monotone in the previous basis, so the hull of
/// the two predecessor images encloses every ordering, including a
/// crossing through flat. Splitting a run into lots rounds the initial
/// margin and retained fraction outwards. Fees are enclosed separately.
fn hidden_basis(
    mut state: joint_fill::State, contract: &crate::contracts::Contract,
    fill: [u64; 2], limits: [i64; 2], work: &mut dyn super::inventory::SolverWork,
) -> Result<[i128; 2]> {
    let start = state.inventory;
    let basis = state.isolated_basis.ok_or("missing isolated basis")?;
    let inner = usize::from(fill[1] < fill[0]);
    let width = usize::try_from(fill[inner]).ok().and_then(|n| n.checked_add(1))
        .ok_or("hidden fill support overflow")?;
    super::inventory::with_workspace(work, |_| 0, |work| {
        super::inventory::reserve_solver_items::<[i128; 2]>(work, width)?;
        let mut row = Vec::new();
        row.try_reserve_exact(width).map_err(|_| {
            super::inventory::allocation_refused(work, "hidden collateral allocation failed")
        })?;
        row.resize(width, basis);
        for i in 0..=fill[1 - inner] {
            work.charge(width)?;
            for j in 0..width {
                if i == 0 && j == 0 { continue; }
                let delta = i128::from(i) - j as i128;
                state.inventory = i64::try_from(i128::from(start) + if inner == 1 { delta } else { -delta })
                    .map_err(|_| "hidden inventory overflow")?;
                let mut advance = |side: usize, prior| -> Result<[i128; 2]> {
                    state.isolated_basis = Some(prior);
                    let old = state.inventory.checked_add(if side == 0 { -1 } else { 1 })
                        .ok_or("hidden inventory overflow")?;
                    state.collateral_fill(contract, old, limits[side], Interval::point(0.0))?;
                    state.isolated_basis.ok_or_else(|| "missing updated isolated basis".into())
                };
                row[j] = if i == 0 {
                    advance(inner, row[j - 1])?
                } else if j == 0 {
                    advance(1 - inner, row[j])?
                } else {
                    let a = advance(inner, row[j - 1])?;
                    let b = advance(1 - inner, row[j])?;
                    [a[0].min(b[0]), a[1].max(b[1])]
                };
            }
        }
        Ok(row[width - 1])
    })
}

/// The age-0 answer atoms of the commands sent now (§2 stage), for one
/// staged atom: a command sent at the decision starts its answer law at
/// age 0, so its immediate atoms are answered on sending: rejection,
/// removal, or the installation of its generation in the visible queue
/// (`market_events::installation`). Sides from `side` on are answered in
/// order and every resulting (state, cash, mass) goes to `sink`, so the
/// staged law never holds the expanded product as a list.
#[allow(clippy::too_many_arguments)]
fn immediate_answers_into(
    side: usize, state: ModelState, cash: Interval, mass: Interval, sent_now: [Option<joint_fill::PendingCommand>; 2],
    phases: &CommandPhases<'_>, cut: &ControlInputs<'_>, send_ns: [u64; 2],
    work: &mut dyn super::inventory::SolverWork,
    sink: &mut dyn FnMut(ModelState, Interval, Interval, &mut dyn super::inventory::SolverWork) -> Result<()>,
) -> Result<()> {
    let Some(side) = (side..2).find(|&side| sent_now[side].is_some()) else {
        return sink(state, cash, mass, work);
    };
    let contract = cut.contract;
    let command = sent_now[side].ok_or("staged command vanished")?;
    let law = phases.of(command.kind)?;
    let answered: f64 = law.immediate.iter().sum();
    if answered == 0.0 {
        return immediate_answers_into(side + 1, state, cash, mass, sent_now, phases, cut, send_ns, work, sink);
    }
    let branches = usize::from(answered < 1.0) + law.immediate.iter().filter(|&&mass| mass > 0.0).count();
    work.charge(branches)?;
    if answered < 1.0 {
        immediate_answers_into(side + 1, state, cash, mass.scale(1.0 - answered)?, sent_now, phases, cut, send_ns, work, sink)?;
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
                // The generation joins the visible queue at its price:
                // behind the best, the level the cut's covered book
                // shows there (`track_own_levels`), never a model law.
                let pending = state.core.pending[side].ok_or("staged command is not in flight")?;
                // While an amend is pending, own_level follows the OLD
                // generation. Only the immediate install branch can read the
                // replacement depth at this cut. Keep the old generation
                // present for the venue's installation eligibility check.
                let mut installing = state.core;
                if matches!(pending.kind, joint_fill::CommandKind::Amend { .. })
                    && let Some(old) = installing.orders[side]
                    && pending.replacement.is_some_and(|new| new.price_ticks != old.price_ticks)
                {
                    installing.orders[side] = None;
                    installing.own_level[side] = None;
                    track_own_levels(cut, &mut installing)?;
                    installing.orders[side] = Some(old);
                }
                let law = super::kernel::market_events::installation(&installing, side, pending, contract.units().tick, None, work)?;
                let [(changes, certain)] = <[_; 1]>::try_from(law)
                    .map_err(|_| "a staged installation is not one certain change list")?;
                let mut answered_state = state;
                let mut answered_cash = cash;
                for change in changes {
                    if let joint_fill::Change::EconomicBbo(bbo) = change {
                        if answered_state.core.inventory != 0 {
                            use super::reward::{EconomicPrice, economic_quote_change};
                            let price = |book: Option<[i64; 2]>| {
                                book.map(|[bid, ask]| EconomicPrice::from_bbo_atoms(bid, ask)).transpose()
                            };
                            let position = answered_state.core.inventory.checked_mul(contract.units().lot)
                                .ok_or("immediate answer inventory overflow")?;
                            let (change, _) = economic_quote_change(
                                contract, position, price(answered_state.core.economic_bbo_atoms)?, price(bbo)?,
                            )?;
                            answered_cash = answered_cash.add(change)?;
                        }
                        answered_state.core.economic_bbo_atoms = bbo;
                    } else {
                        answered_state.core.apply_change(send_ns, change)?;
                    }
                }
                // A private answer is an observation just as in apply_mark.
                // Forget removed keys and initialize the new generation's
                // visible remainder and ahead bound before row projection.
                track_own_levels(cut, &mut answered_state.core)?;
                super::kernel::generator::Observable::observe(&state.core, &mut answered_state.core, cut.tick_atoms);
                immediate_answers_into(side + 1, answered_state, answered_cash, mass.scale(probability)?.scale(certain)?,
                    sent_now, phases, cut, send_ns, work, sink)?;
                continue;
            }
            _ => unreachable!(),
        };
        let mut answered_state = state;
        answered_state.core.apply_change(send_ns, joint_fill::Change::Resolve { side, command: command.id, effect })?;
        super::kernel::generator::Observable::observe(&state.core, &mut answered_state.core, cut.tick_atoms);
        immediate_answers_into(side + 1, answered_state, cash, mass.scale(probability)?, sent_now, phases, cut, send_ns, work, sink)?;
    }
    Ok(())
}
