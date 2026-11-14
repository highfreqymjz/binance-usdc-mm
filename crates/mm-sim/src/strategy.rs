//! Strategies under test and the information they are allowed to see.
//!
//! A strategy decides only from [`Observed`]: the messages the network has
//!
//! Strategies consume only delivered observations. The production wrapper
//! requires a calibrated release and a faithful mapping into the core's
//! committed facts, ledger, and command lifecycle; it must surface any missing
//! release or unsupported command as an error rather than silently abstaining.

use crate::{SimTime, book::Side, delivery::Message};
use mm_core::Result;
use mm_core::joint::control::{Action, Delivered};
use mm_core::joint::market::OrderKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderState {
    /// Sent, no answer yet.
    Pending,
    Live,
    /// Cancel sent, no answer yet.
    CancelPending,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnOrder {
    pub side: Side,
    pub price: i64,
    pub lots: i64,
    pub filled: i64,
    pub state: OrderState,
}

impl OwnOrder {
    /// Lots that may still fill, as far as the strategy knows.
    pub fn open_lots(&self) -> i64 {
        if self.state == OrderState::Done {
            0
        } else {
            self.lots - self.filled
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookView {
    pub venue_time: SimTime,
    pub bids: Vec<(i64, i64)>,
    pub asks: Vec<(i64, i64)>,
}

impl BookView {
    pub fn touch(&self) -> Option<(i64, i64)> {
        Some((self.bids.first()?.0, self.asks.first()?.0))
    }
}

/// Everything a strategy knows at a review.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Observed {
    pub now: SimTime,
    pub book: Option<BookView>,
    pub mark: Option<i64>,
    pub reference: Option<i64>,
    pub trades: VecDeque<(SimTime, Side, i64, i64)>,
    pub orders: BTreeMap<u64, OwnOrder>,
    /// Position, fees and funding from delivered messages only.
    pub position: i64,
    /// Delivered account cash, in contract money atoms; never inferred from fees.
    #[serde(default)]
    pub cash_atoms: i128,
    pub fees_atoms: i128,
    pub funding_atoms: i128,
    pub delivered_fill_lots: i64,
    pub messages: u64,
}

impl Observed {
    /// Apply a delivered message and its exact cash effect under the path's
    /// contract. The runner uses this for every message reaching the strategy.
    pub fn apply_with_contract(
        &mut self,
        message: &Message,
        contract: &crate::accounting::ContractSpec,
    ) -> Result<()> {
        let cash_delta = match message {
            Message::Fill {
                side,
                price,
                quantity,
                fee_atoms,
                ..
            } => i128::from(-side.sign())
                .checked_mul(contract.notional(*price, *quantity)?)
                .and_then(|cash| cash.checked_sub(*fee_atoms))
                .ok_or("simulated delivered cash overflow")?,
            Message::Funding { delta_atoms, .. } => *delta_atoms,
            _ => 0,
        };
        self.apply(message)?;
        self.cash_atoms = self
            .cash_atoms
            .checked_add(cash_delta)
            .ok_or("simulated delivered cash overflow")?;
        Ok(())
    }

    pub fn apply(&mut self, message: &Message) -> Result<()> {
        self.messages = self
            .messages
            .checked_add(1)
            .ok_or("simulated message count overflow")?;
        match message {
            Message::Book {
                venue_time,
                bids,
                asks,
            } => {
                if self
                    .book
                    .as_ref()
                    .is_none_or(|b| b.venue_time <= *venue_time)
                {
                    self.book = Some(BookView {
                        venue_time: *venue_time,
                        bids: bids.clone(),
                        asks: asks.clone(),
                    });
                }
            }
            Message::Trade {
                venue_time,
                aggressor,
                price,
                quantity,
            } => {
                self.trades
                    .push_back((*venue_time, *aggressor, *price, *quantity));
                while self.trades.len() > 64 {
                    self.trades.pop_front();
                }
            }
            Message::Mark {
                mark, reference, ..
            } => {
                self.mark = Some(*mark);
                self.reference = Some(*reference);
            }
            Message::Accepted { client_id, .. } => {
                if let Some(o) = self.orders.get_mut(client_id)
                    && o.state == OrderState::Pending
                {
                    o.state = OrderState::Live;
                }
            }
            Message::Rejected { client_id, .. } => {
                if let Some(o) = self.orders.get_mut(client_id) {
                    o.state = OrderState::Done;
                }
            }
            Message::Fill {
                client_id,
                side,
                quantity,
                fee_atoms,
                ..
            } => {
                let sign = i64::from(side.sign());
                self.position = self
                    .position
                    .checked_add(sign.checked_mul(*quantity).ok_or("simulated position overflow")?)
                    .ok_or("simulated position overflow")?;
                self.delivered_fill_lots = self
                    .delivered_fill_lots
                    .checked_add(*quantity)
                    .ok_or("simulated fill count overflow")?;
                self.fees_atoms = self
                    .fees_atoms
                    .checked_add(*fee_atoms)
                    .ok_or("simulated fee total overflow")?;
                if let Some(o) = self.orders.get_mut(client_id) {
                    o.filled = o
                        .filled
                        .checked_add(*quantity)
                        .ok_or("simulated order fill overflow")?;
                    // A fill may overtake the ack.
                    if o.state == OrderState::Pending {
                        o.state = OrderState::Live;
                    }
                    if o.filled >= o.lots {
                        o.state = OrderState::Done;
                    }
                }
            }
            Message::Canceled { client_id, .. } | Message::CancelRejected { client_id, .. } => {
                if let Some(o) = self.orders.get_mut(client_id) {
                    o.state = OrderState::Done;
                }
            }
            Message::Funding { delta_atoms, .. } => {
                self.funding_atoms = self
                    .funding_atoms
                    .checked_add(*delta_atoms)
                    .ok_or("simulated funding overflow")?;
            }
        }
        Ok(())
    }

    /// Lots that could still fill on one side (pending, live, cancel pending).
    pub fn open_lots(&self, side: Side) -> i64 {
        self.orders
            .values()
            .filter(|o| o.side == side)
            .map(OwnOrder::open_lots)
            .sum()
    }
}

/// What a strategy asks for; the runner assigns client ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Intent {
    /// Post-only limit.
    Post {
        side: Side,
        price: i64,
        lots: i64,
    },
    Cancel {
        client_id: u64,
    },
}

pub trait Strategy {
    fn name(&self) -> &'static str;
    fn review(&mut self, observed: &Observed) -> Result<Vec<Intent>>;
}

/// Never trades: wealth change is minus the operating cost.
#[derive(Debug, Clone, Default)]
pub struct NoTrade;

impl Strategy for NoTrade {
    fn name(&self) -> &'static str {
        "no trade"
    }
    fn review(&mut self, _: &Observed) -> Result<Vec<Intent>> {
        Ok(Vec::new())
    }
}

/// Production decision entry: runs the frozen release through
/// `Engine::decide_continuous`. This wrapper propagates all decision errors;
/// it never converts a failed decision into a no-trade result.
pub struct Production {
    pub engine: mm_core::engine::Engine,
}

impl std::fmt::Debug for Production {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Production").finish_non_exhaustive()
    }
}

impl Production {
    pub fn new(engine: mm_core::engine::Engine) -> Self {
        Self { engine }
    }
}

impl Strategy for Production {
    fn name(&self) -> &'static str {
        "production"
    }
    fn review(&mut self, observed: &Observed) -> Result<Vec<Intent>> {
        let money_decimals = self.engine.state().config.contract.money_decimals;
        let delivered = build_delivered(observed, money_decimals)?;
        let now_ns = observed.now.nanos();
        let proposal = self.engine.decide_continuous(delivered, now_ns)?;
        proposal
            .plan
            .commands
            .iter()
            .map(|c| action_to_intent(&c.action))
            .collect()
    }
}

/// Translates a delivered observation into the kernel's `Delivered` view.
fn build_delivered(observed: &Observed, money_decimals: u8) -> Result<Delivered> {
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();
    if let Some(book) = &observed.book {
        for (price, qty) in &book.bids {
            bids.insert(*price, *qty);
        }
        for (price, qty) in &book.asks {
            asks.insert(*price, *qty);
        }
    }

    let mut remaining = BTreeMap::new();
    let mut acknowledged = BTreeSet::new();
    let mut cumulative_fills = BTreeMap::new();
    let mut order_generations = BTreeMap::new();
    let mut terminal_orders = BTreeSet::new();

    for (id, order) in &observed.orders {
        remaining.insert(*id, order.lots - order.filled);
        cumulative_fills.insert(*id, order.filled);
        order_generations.insert(*id, 0);
        match order.state {
            OrderState::Live => {
                acknowledged.insert(*id);
            }
            OrderState::Done => {
                terminal_orders.insert(OrderKey {
                    id: *id,
                    generation: 0,
                });
            }
            _ => {}
        }
    }

    let reference = observed
        .reference
        .or(observed.mark)
        .ok_or("simulated decision lacks delivered mark/reference evidence")?
        as f64;
    let cash = observed.cash_atoms as f64 / 10_f64.powi(i32::from(money_decimals));
    if !cash.is_finite() {
        return Err("simulated delivered cash projection is not finite".into());
    }

    Ok(Delivered {
        time: observed.now.seconds(),
        bids,
        asks,
        reference,
        inventory: observed.position,
        cash,
        remaining,
        acknowledged,
        cumulative_fills,
        order_generations,
        terminal_orders,
        market_source_time: observed.now.seconds(),
    })
}

/// Translates a kernel action into a simulator intent. Amend and reduce are
/// not directly expressible as simulator intents; they produce none.
fn action_to_intent(action: &Action) -> Result<Intent> {
    match action {
        Action::Post {
            side, price, lots, ..
        } => Ok(Intent::Post {
            side: if *side > 0 { Side::Bid } else { Side::Ask },
            price: *price,
            lots: *lots,
        }),
        Action::Cancel { key } => Ok(Intent::Cancel { client_id: key.id }),
        Action::Amend { .. } => {
            Err("simulator does not yet implement production amend commands".into())
        }
        Action::Reduce { .. } => {
            Err("simulator does not yet implement production reduce commands".into())
        }
    }
}

/// Quote both sides at a fixed distance behind the observed touch (0 joins
/// it). `skew_ticks_per_lot` = 0 is the fixed-spread maker; a positive value
/// moves the quote on the side that would grow the position back by that
/// many ticks per lot held (inventory sensitive).
#[derive(Debug, Clone)]
pub struct Maker {
    pub label: &'static str,
    pub lots: i64,
    pub max_position: i64,
    pub behind_ticks: i64,
    pub skew_ticks_per_lot: f64,
}

impl Maker {
    pub fn fixed_spread(lots: i64, max_position: i64) -> Self {
        Self {
            label: "fixed spread",
            lots,
            max_position,
            behind_ticks: 0,
            skew_ticks_per_lot: 0.0,
        }
    }
    pub fn inventory_sensitive(lots: i64, max_position: i64, skew: f64) -> Self {
        Self {
            label: "inventory sensitive",
            lots,
            max_position,
            behind_ticks: 0,
            skew_ticks_per_lot: skew,
        }
    }

    fn desired(&self, o: &Observed, side: Side) -> Option<i64> {
        let (bid, ask) = o.book.as_ref()?.touch()?;
        let q = o.position;
        let grows = match side {
            Side::Bid => q > 0,
            Side::Ask => q < 0,
        };
        let skew = if grows {
            (self.skew_ticks_per_lot * q.abs() as f64).ceil() as i64
        } else {
            0
        };
        Some(match side {
            Side::Bid => bid - self.behind_ticks - skew,
            Side::Ask => ask + self.behind_ticks + skew,
        })
    }
}

impl Strategy for Maker {
    fn name(&self) -> &'static str {
        self.label
    }
    fn review(&mut self, o: &Observed) -> Result<Vec<Intent>> {
        let mut out = Vec::new();
        for side in [Side::Bid, Side::Ask] {
            let desired = self.desired(o, side);
            quote_side(o, side, desired, self.lots, self.max_position, &mut out);
        }
        Ok(out)
    }
}

/// Keep one open order of `side` at `desired` (None: none at all), cancel
/// every other live order of that side, and post `lots` at `desired` when
/// none is open there and the position stays within `max_position` even if
/// every open order of that side filled.
pub fn quote_side(
    o: &Observed,
    side: Side,
    desired: Option<i64>,
    lots: i64,
    max_position: i64,
    out: &mut Vec<Intent>,
) {
    let sign = i64::from(side.sign());
    let mut keep = false;
    for (id, order) in &o.orders {
        if order.side != side || !matches!(order.state, OrderState::Pending | OrderState::Live) {
            continue;
        }
        if Some(order.price) == desired && !keep {
            keep = true;
        } else if order.state == OrderState::Live {
            out.push(Intent::Cancel { client_id: *id });
        }
    }
    let Some(price) = desired else { return };
    // Worst case if every open order on this side filled.
    let room = max_position - sign * o.position - o.open_lots(side);
    if !keep && room >= lots && price > 0 {
        out.push(Intent::Post { side, price, lots });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(bid: i64, ask: i64) -> Observed {
        let mut o = Observed::default();
        o.apply(&Message::Book {
            venue_time: SimTime(1),
            bids: vec![(bid, 5)],
            asks: vec![(ask, 5)],
        });
        o
    }

    #[test]
    fn delivered_messages_drive_the_view() {
        let mut o = observed(99, 101);
        o.orders.insert(
            1,
            OwnOrder {
                side: Side::Bid,
                price: 99,
                lots: 2,
                filled: 0,
                state: OrderState::Pending,
            },
        );
        // A fill overtaking the ack.
        o.apply(&Message::Fill {
            venue_time: SimTime(2),
            client_id: 1,
            trade_id: 1,
            side: Side::Bid,
            price: 99,
            quantity: 1,
            fee_atoms: 0,
            fee_residual: 0,
        });
        assert_eq!(o.position, 1);
        assert_eq!(o.orders[&1].state, OrderState::Live);
        o.apply(&Message::Accepted {
            venue_time: SimTime(1),
            client_id: 1,
        });
        assert_eq!(o.orders[&1].state, OrderState::Live);
        o.apply(&Message::Canceled {
            venue_time: SimTime(3),
            client_id: 1,
            remaining: 1,
        });
        assert_eq!(o.orders[&1].open_lots(), 0);
        // Older snapshots do not replace newer ones.
        o.apply(&Message::Book {
            venue_time: SimTime(0),
            bids: vec![(90, 1)],
            asks: vec![(91, 1)],
        });
        assert_eq!(o.book.as_ref().unwrap().touch(), Some((99, 101)));
    }

    #[test]
    fn makers_join_the_touch_requote_and_respect_the_position_cap() {
        let mut m = Maker::fixed_spread(1, 2);
        let mut o = observed(99, 101);
        let first = m.review(&o).unwrap();
        assert_eq!(
            first,
            vec![
                Intent::Post {
                    side: Side::Bid,
                    price: 99,
                    lots: 1
                },
                Intent::Post {
                    side: Side::Ask,
                    price: 101,
                    lots: 1
                }
            ]
        );
        o.orders.insert(
            1,
            OwnOrder {
                side: Side::Bid,
                price: 99,
                lots: 1,
                filled: 0,
                state: OrderState::Live,
            },
        );
        o.orders.insert(
            2,
            OwnOrder {
                side: Side::Ask,
                price: 101,
                lots: 1,
                filled: 0,
                state: OrderState::Live,
            },
        );
        assert!(m.review(&o).unwrap().is_empty());
        // Touch moved: cancel and requote.
        o.apply(&Message::Book {
            venue_time: SimTime(5),
            bids: vec![(100, 5)],
            asks: vec![(102, 5)],
        });
        let r = m.review(&o).unwrap();
        assert!(r.contains(&Intent::Cancel { client_id: 1 }));
        assert!(r.contains(&Intent::Post {
            side: Side::Bid,
            price: 100,
            lots: 1
        }));
        // Long at the cap: no new bid.
        let mut capped = observed(99, 101);
        capped.position = 2;
        let r = m.review(&capped).unwrap();
        assert_eq!(
            r,
            vec![Intent::Post {
                side: Side::Ask,
                price: 101,
                lots: 1
            }]
        );
    }

    #[test]
    fn inventory_sensitive_maker_backs_off_the_side_that_grows_risk() {
        let mut m = Maker::inventory_sensitive(1, 5, 1.0);
        let mut o = observed(99, 101);
        o.position = 2;
        let r = m.review(&o).unwrap();
        assert!(r.contains(&Intent::Post {
            side: Side::Bid,
            price: 97,
            lots: 1
        }));
        assert!(r.contains(&Intent::Post {
            side: Side::Ask,
            price: 101,
            lots: 1
        }));
    }
}
