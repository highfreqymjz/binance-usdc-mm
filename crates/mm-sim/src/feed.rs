//! Venue feed emulator.
//!
//! Aggregates the simulated world into public L2, trades, mark/reference and
//! private events (ACK/fill). The trading core reads only what is delivered.

use crate::{
    SimTime,
    matching::{Fill, Side},
    network::{Delivery, DeliveryPath, NetworkSimulator},
    world::{MarketView, World},
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

/// Public L2 snapshot/delta frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L2Frame {
    pub time: SimTime,
    pub bids: Vec<(i64, i64)>,
    pub asks: Vec<(i64, i64)>,
    pub snapshot: bool,
}

/// Public trade tape frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeFrame {
    pub time: SimTime,
    pub side: Side,
    pub price: i64,
    pub quantity: i64,
}

/// Mark / reference price frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkFrame {
    pub time: SimTime,
    pub mark_price: f64,
    pub reference: f64,
}

/// Private delivery: ACK or fill for the trading core.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PrivateEvent {
    Ack {
        order_id: u64,
        generation: u64,
        accepted: bool,
        time: SimTime,
    },
    Fill {
        order_id: u64,
        generation: u64,
        side: Side,
        price: i64,
        quantity: i64,
        time: SimTime,
    },
    CancelAck {
        order_id: u64,
        generation: u64,
        remaining: i64,
        time: SimTime,
    },
}

/// The venue feed emulator: converts world state into delivered frames.
#[derive(Debug, Clone, Default)]
pub struct FeedEmulator {
    network: NetworkSimulator,
    last_l2: Option<MarketView>,
    last_mark: Option<(f64, f64)>,
    last_tape_len: usize,
    sequence: u64,
}

impl FeedEmulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_network(network: NetworkSimulator) -> Self {
        Self {
            network,
            ..Default::default()
        }
    }

    pub fn network_mut(&mut self) -> &mut NetworkSimulator {
        &mut self.network
    }

    /// Emit a full public L2 snapshot at `time`.
    pub fn emit_snapshot(&mut self, view: &MarketView, time: SimTime) -> Result<()> {
        let payload = L2Frame {
            time,
            bids: view.bids.iter().map(|(p, q)| (*p, *q)).collect(),
            asks: view.asks.iter().map(|(p, q)| (*p, *q)).collect(),
            snapshot: true,
        };
        self.network.inject(
            DeliveryPath::Public,
            time,
            serde_json::to_vec(&payload).map_err(|e| e.to_string())?,
        )?;
        self.last_l2 = Some(view.clone());
        self.sequence += 1;
        Ok(())
    }

    /// Emit an L2 delta for changed levels since the last snapshot/delta.
    pub fn emit_delta(&mut self, view: &MarketView, time: SimTime) -> Result<()> {
        let previous = self.last_l2.clone().unwrap_or_default();
        let mut bid_changes = Vec::new();
        let mut ask_changes = Vec::new();

        for (p, q) in &view.bids {
            let prev = previous.bids.get(p).copied().unwrap_or(0);
            if *q != prev {
                bid_changes.push((*p, *q));
            }
        }
        for (p, q) in &view.asks {
            let prev = previous.asks.get(p).copied().unwrap_or(0);
            if *q != prev {
                ask_changes.push((*p, *q));
            }
        }

        // Removed levels.
        for p in previous.bids.keys() {
            if !view.bids.contains_key(p) {
                bid_changes.push((*p, 0));
            }
        }
        for p in previous.asks.keys() {
            if !view.asks.contains_key(p) {
                ask_changes.push((*p, 0));
            }
        }

        if bid_changes.is_empty() && ask_changes.is_empty() {
            return Ok(());
        }

        let payload = L2Frame {
            time,
            bids: bid_changes,
            asks: ask_changes,
            snapshot: false,
        };
        self.network.inject(
            DeliveryPath::Public,
            time,
            serde_json::to_vec(&payload).map_err(|e| e.to_string())?,
        )?;
        self.last_l2 = Some(view.clone());
        self.sequence += 1;
        Ok(())
    }

    /// Emit mark/reference frame.
    pub fn emit_mark(&mut self, mark_price: f64, reference: f64, time: SimTime) -> Result<()> {
        if self.last_mark == Some((mark_price, reference)) {
            return Ok(()); // no change
        }
        let payload = MarkFrame {
            time,
            mark_price,
            reference,
        };
        self.network.inject(
            DeliveryPath::Public,
            time,
            serde_json::to_vec(&payload).map_err(|e| e.to_string())?,
        )?;
        self.last_mark = Some((mark_price, reference));
        self.sequence += 1;
        Ok(())
    }

    /// Emit new public trades since the last tape emission.
    pub fn emit_trades(&mut self, world: &World) -> Result<()> {
        let start = self.last_tape_len;
        if world.tape.len() <= start {
            return Ok(());
        }
        for trade in &world.tape[start..] {
            let payload = TradeFrame {
                time: trade.time,
                side: trade.side,
                price: trade.price,
                quantity: trade.quantity,
            };
            self.network.inject(
                DeliveryPath::Public,
                trade.time,
                serde_json::to_vec(&payload).map_err(|e| e.to_string())?,
            )?;
            self.sequence += 1;
        }
        self.last_tape_len = world.tape.len();
        Ok(())
    }

    /// Deliver a private ACK to the trading core via a separate path.
    pub fn emit_ack(
        &mut self,
        order_id: u64,
        generation: u64,
        accepted: bool,
        time: SimTime,
    ) -> Result<()> {
        let event = PrivateEvent::Ack {
            order_id,
            generation,
            accepted,
            time,
        };
        self.network.inject(
            DeliveryPath::Private,
            time,
            serde_json::to_vec(&event).map_err(|e| e.to_string())?,
        )?;
        Ok(())
    }

    /// Deliver a private fill to the trading core.
    pub fn emit_fill(&mut self, fill: &Fill, time: SimTime) -> Result<()> {
        let event = PrivateEvent::Fill {
            order_id: fill.order_id,
            generation: 0,
            side: fill.side,
            price: fill.price,
            quantity: fill.quantity,
            time,
        };
        self.network.inject(
            DeliveryPath::Private,
            time,
            serde_json::to_vec(&event).map_err(|e| e.to_string())?,
        )?;
        Ok(())
    }

    /// Drain all network deliveries available by `now`.
    pub fn drain(&mut self, now: SimTime) -> Result<Vec<Delivery>> {
        self.network.drain(now)
    }

    pub fn network_stats(&self) -> crate::network::NetworkStats {
        self.network.stats()
    }
}

/// Decode helpers for the trading core side of the simulation.
impl FeedEmulator {
    pub fn decode_l2(payload: &[u8]) -> Result<L2Frame> {
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }
    pub fn decode_trade(payload: &[u8]) -> Result<TradeFrame> {
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }
    pub fn decode_mark(payload: &[u8]) -> Result<MarkFrame> {
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }
    pub fn decode_private(payload: &[u8]) -> Result<PrivateEvent> {
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }
}
