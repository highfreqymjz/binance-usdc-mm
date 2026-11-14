//! Restricted real experiment (FINAL_SYSTEM_DESIGN 16.4 step 6): a fixed,
//! audited quoting rule that collects fills, queue and latency evidence on a
//! real account under a small explicit budget. It is the kernel's only
//! alternative to a model release (a core config carries one or the other)
//! and goes through the same admission as every other command: risk and
//! loss limits, request budget, fencing, durable intent before the send,
//! reconciliation, and no new risk while any command is unresolved.
//!
//! The rule, a pure function of the committed state (`State::experiment_plan`,
//! re-derived and compared when `Event::ExperimentDecision` is applied):
//!
//! - flat: one post-only order per side at that side's best price, of
//!   `order_lots` (raised to the venue's minimum notional at that price),
//!   never more than `maximum_position_lots`; an order no longer at its best
//!   price is cancelled and posted again at the next decision;
//! - holding inventory: orders on the inventory's side are cancelled, and one
//!   post-only order closes the whole inventory at the opposite side's best
//!   price (again cancelled and replaced when the best price moves);
//! - inventory older than `close_timeout_ms`: every resting order is
//!   cancelled, then a reduce-only order (the kernel's safe-exit reduce: an
//!   IOC limit at the touch, else market) closes it;
//! - nothing new while any command is waiting, prepared, attempted or
//!   unknown, while any order has a pending change, while the kernel is
//!   halted, or once `maximum_commands_per_minute` commands were prepared in
//!   the last 60 s;
//! - the session ends `maximum_session_ms` after the first decision: the
//!   kernel's `session_expired` exit cancels and flattens (reduce tier), and
//!   no new risk follows. The loss limit is the mandate's
//!   `maximum_loss_product_atoms` (`mark_loss_limit`, reduce tier: cancel,
//!   flatten, no new risk).
use crate::{
    Result,
    engine::{CommandStatus, State},
    joint::{
        control::{Action, Command, Plan},
        market::OrderKey,
    },
    orders::Pending,
};
use serde::{Deserialize, Serialize};

/// The experiment's parameters, part of the core config (and so of the
/// core WAL's identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Experiment {
    /// Lots of each order; raised to the venue's minimum notional at the
    /// order's price (`Limits::quantity_domain`), never above
    /// `maximum_position_lots`.
    pub order_lots: i64,
    /// Largest absolute inventory, in lots.
    pub maximum_position_lots: i64,
    /// Inventory held this long is closed with a reduce-only order.
    pub close_timeout_ms: u64,
    /// The session ends this long after the first decision.
    pub maximum_session_ms: u64,
    /// Commands prepared in any 60 s window.
    pub maximum_commands_per_minute: u32,
    /// Lifetime of a prepared intent that was not sent.
    pub intent_ttl_ms: u64,
}
impl Experiment {
    pub fn validate(&self) -> Result<()> {
        if self.order_lots <= 0
            || self.maximum_position_lots < self.order_lots
            || self.close_timeout_ms == 0
            || self.maximum_session_ms == 0
            || self.maximum_commands_per_minute == 0
            || self.intent_ttl_ms == 0
        {
            return Err(
                "experiment: order_lots > 0, maximum_position_lots >= order_lots, and \
                        positive close_timeout_ms, maximum_session_ms, \
                        maximum_commands_per_minute and intent_ttl_ms"
                    .into(),
            );
        }
        Ok(())
    }
}
/// What the rule needs beyond the orders and the ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentState {
    /// Kernel time of the first decision: the session's start.
    pub started_ns: Option<u64>,
    /// Kernel time the current inventory was opened (the fill that moved
    /// the position away from zero or across it).
    pub opened_ns: Option<u64>,
    /// Kernel times of the commands prepared in the last 60 s.
    pub recent_ns: Vec<u64>,
}
const MINUTE_NS: u64 = 60_000_000_000;

impl State {
    /// The session's end, once started.
    pub(crate) fn experiment_end_ns(&self) -> Option<u64> {
        let experiment = self.config.experiment.as_ref()?;
        self.experiment.started_ns.map(|start| {
            start.saturating_add(experiment.maximum_session_ms.saturating_mul(1_000_000))
        })
    }
    /// The experiment's next plan at `now_ns`: `None` when it waits.
    pub fn experiment_plan(&self, now_ns: u64) -> Result<Option<Plan>> {
        let Some(experiment) = &self.config.experiment else {
            return Ok(None);
        };
        if !self.halted.is_empty()
            || self.experiment_end_ns().is_some_and(|end| now_ns >= end)
            || self.healthy(now_ns).is_err()
            || self.commands.values().any(|c| {
                matches!(
                    c.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
            })
            || self
                .orders
                .values()
                .any(|o| !o.order.terminal && o.order.pending != Pending::None)
        {
            return Ok(None);
        }
        let (Some((&bid, _)), Some((&ask, _))) = (
            self.book.bids.last_key_value(),
            self.book.asks.first_key_value(),
        ) else {
            return Ok(None);
        };
        let units = self.config.contract.units();
        let (tick, lot) = (units.tick, units.lot);
        if bid % tick != 0 || ask % tick != 0 || bid >= ask {
            return Ok(None);
        }
        let best = |side: i8| if side > 0 { bid } else { ask };
        let mut next_command = self
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("experiment command identity exhausted")?;
        let mut next_order = self
            .orders
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("experiment order identity exhausted")?;
        let mut commands = Vec::new();
        let mut push = |after_ack: Vec<u64>, action: Action| -> Result<u64> {
            let id = next_command;
            next_command = next_command
                .checked_add(1)
                .ok_or("experiment command identity exhausted")?;
            commands.push(Command {
                id,
                after_ack,
                action,
            });
            Ok(id)
        };
        let live: Vec<(u64, &crate::engine::ManagedOrder)> = self
            .orders
            .iter()
            .filter(|(_, o)| !o.order.terminal)
            .map(|(id, o)| (*id, o))
            .collect();
        let cancel = |id: u64, o: &crate::engine::ManagedOrder| Action::Cancel {
            key: OrderKey {
                id,
                generation: o.generation,
            },
        };
        let position = self.ledger.position;
        if position != 0 {
            let held_too_long = self.experiment.opened_ns.is_some_and(|opened| {
                now_ns.saturating_sub(opened)
                    >= experiment.close_timeout_ms.saturating_mul(1_000_000)
            });
            if held_too_long {
                if live.is_empty() {
                    if let Ok((action, _)) = self.exit_reduce(now_ns) {
                        push(Vec::new(), action)?;
                    }
                } else {
                    for (id, o) in &live {
                        push(Vec::new(), cancel(*id, o))?;
                    }
                }
                return Ok(self.experiment_admit(experiment, commands, now_ns));
            }
            let close_side = -position.signum();
            let close_quantity = position.abs() / lot * lot;
            let mut closing = false;
            for (id, o) in &live {
                let remaining = o.order.total - o.order.filled;
                if o.order.side == close_side
                    && o.price == best(close_side as i8)
                    && remaining == close_quantity
                    && !closing
                {
                    closing = true;
                } else {
                    push(Vec::new(), cancel(*id, o))?;
                }
            }
            if !closing && live.is_empty() && close_quantity > 0 {
                let side = close_side as i8;
                push(
                    Vec::new(),
                    Action::Post {
                        key: OrderKey {
                            id: next_order,
                            generation: 1,
                        },
                        side,
                        price: best(side) / tick,
                        lots: close_quantity / lot,
                    },
                )?;
            }
            return Ok(self.experiment_admit(experiment, commands, now_ns));
        }
        for side in [1i8, -1] {
            let mine: Vec<_> = live
                .iter()
                .filter(|(_, o)| o.order.side == i64::from(side))
                .collect();
            let keep = mine.len() == 1 && mine[0].1.price == best(side);
            if !keep {
                for (id, o) in &mine {
                    push(Vec::new(), cancel(*id, o))?;
                }
            }
            if mine.is_empty() {
                let Some(lots) = self.experiment_lots(experiment, best(side))? else {
                    continue;
                };
                push(
                    Vec::new(),
                    Action::Post {
                        key: OrderKey {
                            id: next_order,
                            generation: 1,
                        },
                        side,
                        price: best(side) / tick,
                        lots,
                    },
                )?;
                next_order = next_order
                    .checked_add(1)
                    .ok_or("experiment order identity exhausted")?;
            }
        }
        Ok(self.experiment_admit(experiment, commands, now_ns))
    }
    /// The plan of `commands`, unless it is empty or would take the last
    /// 60 s past `maximum_commands_per_minute`.
    fn experiment_admit(
        &self,
        experiment: &Experiment,
        commands: Vec<Command>,
        now_ns: u64,
    ) -> Option<Plan> {
        let recent = self
            .experiment
            .recent_ns
            .iter()
            .filter(|t| now_ns.saturating_sub(**t) < MINUTE_NS)
            .count();
        (!commands.is_empty()
            && recent + commands.len() <= experiment.maximum_commands_per_minute as usize)
            .then_some(Plan { commands })
    }
    /// Lots of a new order at `price` (atoms): `order_lots` raised to the
    /// minimum notional there; `None` beyond `maximum_position_lots` or
    /// outside the venue's filters.
    fn experiment_lots(&self, experiment: &Experiment, price: i64) -> Result<Option<i64>> {
        let Ok(Some((minimum, maximum))) =
            self.config.contract.limits.quantity_domain(price, false)
        else {
            return Ok(None);
        };
        let lots = experiment.order_lots.max(minimum);
        Ok((lots <= maximum && lots <= experiment.maximum_position_lots).then_some(lots))
    }
    /// When a waiting rule may act again without new evidence: the end of
    /// the rate window, the inventory's close timeout or the session's end.
    pub fn experiment_wake_ns(&self, now_ns: u64) -> Option<u64> {
        let experiment = self.config.experiment.as_ref()?;
        let mut wake = Vec::new();
        if let Some(oldest) = self
            .experiment
            .recent_ns
            .iter()
            .filter(|t| now_ns.saturating_sub(**t) < MINUTE_NS)
            .min()
        {
            // The rate window may be what holds the rule back.
            wake.push(oldest.saturating_add(MINUTE_NS));
        }
        if let Some(opened) = self.experiment.opened_ns {
            wake.push(opened.saturating_add(experiment.close_timeout_ms.saturating_mul(1_000_000)));
        }
        if let Some(end) = self.experiment_end_ns() {
            wake.push(end);
        }
        wake.into_iter().filter(|t| *t > now_ns).min()
    }
    /// Books an applied experiment plan: the session start and the rate
    /// window.
    pub(crate) fn note_experiment_plan(&mut self, plan: &Plan, now_ns: u64) {
        self.experiment.started_ns.get_or_insert(now_ns);
        self.experiment
            .recent_ns
            .retain(|t| now_ns.saturating_sub(*t) < MINUTE_NS);
        self.experiment
            .recent_ns
            .extend(std::iter::repeat_n(now_ns, plan.commands.len()));
    }
    /// Tracks when the inventory opened, after a fill moved the position
    /// from `before` to the ledger's.
    pub(crate) fn note_experiment_fill(&mut self, before: i64) {
        if self.config.experiment.is_none() {
            return;
        }
        let after = self.ledger.position;
        if after == 0 {
            self.experiment.opened_ns = None;
        } else if before == 0 || before.signum() != after.signum() {
            self.experiment.opened_ns = Some(self.clock_ns);
        }
    }
}
