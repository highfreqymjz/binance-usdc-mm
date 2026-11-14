//! Run log of the restricted experiment (`mm_core::experiment`): every
//! order's life and every round trip, for refitting the fill law, the queue
//! and the latencies afterwards. Read-only over the committed kernel state,
//! once per service turn; it never decides or sends.
//!
//! Every line carries the run log's own `mono_ns` and `wall_ms` (when the
//! service saw the change) and `kernel_ns` (the kernel clock then):
//!
//! - `experiment_command`: a command's status changed. `command`, `order`
//!   (its order id, 0 for a reduce), values `kernel_ns`, `created_ns` (when
//!   it was prepared), `side`, `price` (atoms; 0 for a market reduce),
//!   `lots`; detail `<post|cancel|amend|reduce> <old>-><new>`. Prepared →
//!   Attempted is the send, Attempted → Confirmed the acknowledgement or
//!   the outcome, so the segments are differences of these lines.
//! - `experiment_order`: an order's cumulative fill or terminal state
//!   changed: `order`, values `kernel_ns`, `side`, `price`, `total`,
//!   `filled` (atoms), `terminal`.
//! - `experiment_fill`: a new trade in the ledger: values `kernel_ns`,
//!   `trade`, `side`, `quantity`, `price` (atoms), `fee` (money atoms, −1
//!   when still unknown), `position` after it.
//! - `experiment_markout`: the official mark `horizon_s` (1, 5, 30) seconds
//!   after a fill: values `trade`, `horizon_s`, `mark` (atoms), `mark_ns`
//!   (its receive time), `markout` = side × (mark − price) × quantity
//!   (price atoms × quantity atoms; positive is in the fill's favour).
//! - `experiment_round_trip`: the position came back to zero: values
//!   `kernel_ns`, `pnl` (money atoms: cash now minus cash when it last left
//!   zero, fees included), `fees`, `trades`, `duration_ms`.
use crate::runlog::{Category, Event as Log, Reason, RunLog};
use mm_core::{
    engine::{CommandStatus, State},
    joint::control::Action,
};
use std::collections::{BTreeMap, BTreeSet};

const HORIZONS_S: [u64; 3] = [1, 5, 30];

#[derive(Default)]
pub struct ExperimentLog {
    commands: BTreeMap<u64, CommandStatus>,
    /// Commands below this id are settled and logged.
    settled_below: u64,
    orders: BTreeMap<u64, (i64, bool)>,
    trades: BTreeSet<u64>,
    trade_count: usize,
    /// (due kernel ns, trade id, horizon s, side, price, quantity).
    markouts: Vec<(u64, u64, u64, i64, i64, i64)>,
    /// Cash, fees and trade count when the position was last zero.
    flat: Option<(i128, i128, u64)>,
    /// Kernel time the position last left zero.
    opened_ns: u64,
    fees_total: i128,
    trades_total: u64,
    last_position: i64,
}
fn status_name(status: CommandStatus) -> &'static str {
    match status {
        CommandStatus::Waiting => "waiting",
        CommandStatus::Prepared => "prepared",
        CommandStatus::Attempted => "attempted",
        CommandStatus::Unknown => "unknown",
        CommandStatus::Confirmed => "confirmed",
        CommandStatus::DefinitivelyRejected => "definitively_rejected",
        CommandStatus::Reconciled => "reconciled",
        CommandStatus::Rejected => "rejected",
        CommandStatus::Abandoned => "abandoned",
    }
}
fn settled(status: CommandStatus) -> bool {
    matches!(
        status,
        CommandStatus::Confirmed
            | CommandStatus::DefinitivelyRejected
            | CommandStatus::Reconciled
            | CommandStatus::Rejected
            | CommandStatus::Abandoned
    )
}
impl ExperimentLog {
    /// Logs what changed in `state` since the last call; `now_ns` is the
    /// kernel clock of this turn.
    pub fn observe(&mut self, log: &RunLog, state: &State, now_ns: u64) {
        let tick = state.config.contract.units().tick;
        for (id, intent) in state.commands.range(self.settled_below..) {
            let before = self.commands.get(id).copied();
            if before == Some(intent.status) {
                continue;
            }
            let (kind, order, side, price, lots) = match &intent.command.action {
                Action::Post {
                    key,
                    side,
                    price,
                    lots,
                } => ("post", key.id, i64::from(*side), *price * tick, *lots),
                Action::Cancel { key } => {
                    let (side, price) = state
                        .orders
                        .get(&key.id)
                        .map_or((0, 0), |o| (o.order.side, o.price));
                    ("cancel", key.id, side, price, 0)
                }
                Action::Amend {
                    key,
                    price,
                    total_lots,
                    ..
                } => ("amend", key.id, 0, *price * tick, *total_lots),
                Action::Reduce { side, lots, limit } => (
                    "reduce",
                    0,
                    i64::from(*side),
                    limit.map_or(0, |p| p * tick),
                    *lots,
                ),
            };
            log.emit(
                Log::new(Category::Command, Reason::ExperimentCommand)
                    .command(*id)
                    .order(order)
                    .wal_seq(state.sequence)
                    .value("kernel_ns", now_ns)
                    .value("created_ns", intent.created_ns)
                    .value("side", side)
                    .value("price", price)
                    .value("lots", lots)
                    .detail(&format!(
                        "{kind} {}->{}",
                        before.map_or("new", status_name),
                        status_name(intent.status)
                    )),
            );
            self.commands.insert(*id, intent.status);
        }
        while let Some((&id, intent)) = state.commands.range(self.settled_below..).next() {
            if !settled(intent.status) || self.commands.get(&id) != Some(&intent.status) {
                break;
            }
            self.commands.remove(&id);
            self.settled_below = id + 1;
        }
        for (id, managed) in &state.orders {
            let now = (managed.order.filled, managed.order.terminal);
            if self.orders.get(id) == Some(&now) {
                continue;
            }
            if self.orders.get(id).is_some_and(|(_, terminal)| *terminal) {
                continue;
            }
            log.emit(
                Log::new(Category::Command, Reason::ExperimentOrder)
                    .order(*id)
                    .wal_seq(state.sequence)
                    .value("kernel_ns", now_ns)
                    .value("side", managed.order.side)
                    .value("price", managed.price)
                    .value("total", managed.order.total)
                    .value("filled", managed.order.filled)
                    .value("terminal", i64::from(managed.order.terminal)),
            );
            self.orders.insert(*id, now);
        }
        if state.ledger.trade_count() != self.trade_count {
            self.trade_count = state.ledger.trade_count();
            for trade in state.ledger.trades() {
                if !self.trades.insert(trade.id) {
                    continue;
                }
                self.trades_total += 1;
                self.fees_total += trade.fee.unwrap_or(0);
                log.emit(
                    Log::new(Category::Command, Reason::ExperimentFill)
                        .wal_seq(state.sequence)
                        .value("kernel_ns", now_ns)
                        .value("trade", trade.id)
                        .value("side", trade.side)
                        .value("quantity", trade.quantity)
                        .value("price", trade.price)
                        .value("fee", trade.fee.unwrap_or(-1))
                        .value("position", state.ledger.position),
                );
                for horizon in HORIZONS_S {
                    self.markouts.push((
                        now_ns.saturating_add(horizon * 1_000_000_000),
                        trade.id,
                        horizon,
                        trade.side,
                        trade.price,
                        trade.quantity,
                    ));
                }
            }
        }
        if let Some(mark) = &state.official_mark {
            self.markouts
                .retain(|(due, trade, horizon, side, price, quantity)| {
                    if now_ns < *due || mark.receive_ns < *due {
                        return true;
                    }
                    let markout = i128::from(*side)
                        * (i128::from(mark.price_atoms) - i128::from(*price))
                        * i128::from(*quantity);
                    log.emit(
                        Log::new(Category::Command, Reason::ExperimentMarkout)
                            .value("trade", *trade)
                            .value("horizon_s", *horizon)
                            .value("mark", mark.price_atoms)
                            .value("mark_ns", mark.receive_ns)
                            .value("markout", markout),
                    );
                    false
                });
        }
        let position = state.ledger.position;
        let cash = state.ledger.cash_product_atoms;
        if position == 0 {
            if let Some((flat_cash, flat_fees, flat_trades)) = self.flat
                && self.trades_total > flat_trades
            {
                log.emit(
                    Log::new(Category::Command, Reason::ExperimentRoundTrip)
                        .wal_seq(state.sequence)
                        .value("kernel_ns", now_ns)
                        .value("pnl", cash - flat_cash)
                        .value("fees", self.fees_total - flat_fees)
                        .value("trades", self.trades_total - flat_trades)
                        .value(
                            "duration_ms",
                            now_ns.saturating_sub(self.opened_ns) / 1_000_000,
                        ),
                );
            }
            self.flat = Some((cash, self.fees_total, self.trades_total));
        } else if self.last_position == 0 {
            self.opened_ns = now_ns;
        }
        self.last_position = position;
    }
}
