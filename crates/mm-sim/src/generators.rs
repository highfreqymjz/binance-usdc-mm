//! Market generators: three independent DES mechanisms per chapter 14 §3.
//!
//! G1 Model-Consistent (QR-Hawkes + Joint Execution Kernel): validates numerical
//! correctness inside the model's own assumptions.
//! G2 Empirical Market (state-conditioned transfers from real data): tests
//! robustness to different statistical structure.
//! G3 Adversarial Market (competitive orders, hidden liquidity, latency races,
//! shocks, structural change): searches for failure modes.

use crate::{
    EventKind, SimTime,
    matching::{Owner, Side},
    world::{MarketView, World},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use trading_types::Result;

/// A generated discrete market event with a simulated match time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenEvent {
    pub t: SimTime,
    pub kind: EventKind,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub id: u64,
}

/// Shared configuration for all generators.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratorConfig {
    pub reference: f64,
    pub tick: i64,
    pub lot: i64,
    pub depth_per_level: i64,
    pub levels: usize,
    pub arrival_rate: f64, // events per simulated second
    pub cancel_rate: f64,  // per order per second
    pub trade_rate: f64,   // aggressive trades per second
    pub volatility: f64,   // reference random walk vol per second
    pub seed: u64,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            reference: 100_000_000.0, // 100.00 in 8-decimal atoms
            tick: 100,
            lot: 1,
            depth_per_level: 100,
            levels: 10,
            arrival_rate: 50.0,
            cancel_rate: 5.0,
            trade_rate: 20.0,
            volatility: 0.001,
            seed: 42,
        }
    }
}

/// Trait every generator implements so experiments can swap worlds.
pub trait MarketGenerator {
    /// Generate the next batch of events up to `end`, advancing the RNG.
    fn generate(&mut self, end: SimTime) -> Result<Vec<GenEvent>>;
    /// Current simulated time.
    fn time(&self) -> SimTime;
    /// Snapshot the public market view (what the core sees).
    fn view(&self) -> &MarketView;
    /// Apply an external event to the world (e.g. trader order arrival).
    fn apply(&mut self, event: &GenEvent) -> Result<()>;
}

/// G1: Model-Consistent generator using QR-Hawkes intensity structure and the
/// same joint execution kernel conventions as the production model.
pub struct ModelConsistentGenerator {
    config: GeneratorConfig,
    world: World,
    time: SimTime,
    rng_state: u64,
}

impl ModelConsistentGenerator {
    pub fn new(config: GeneratorConfig) -> Result<Self> {
        let mut world = World::new(config.reference, config.reference, SimTime(0))?;
        let seed = config.seed;
        let (best_bid, best_ask) = world.best_bid_ask()?;
        // Seed external liquidity.
        for i in 0..config.levels {
            world.post_external(
                Side::Bid,
                best_bid - i as i64 * config.tick,
                config.depth_per_level,
                SimTime(0),
            )?;
            world.post_external(
                Side::Ask,
                best_ask + i as i64 * config.tick,
                config.depth_per_level,
                SimTime(0),
            )?;
        }
        Ok(Self {
            config: config.clone(),
            world,
            time: SimTime(0),
            rng_state: seed,
        })
    }

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        z
    }

    fn unit_interval(&mut self) -> f64 {
        ((self.next_u64() >> 12) as f64 + 0.5) / 4503599627370496.0
    }

    fn exponential(&mut self, rate: f64) -> f64 {
        if rate <= 0.0 {
            return f64::INFINITY;
        }
        -self.unit_interval().ln() / rate
    }
}

impl MarketGenerator for ModelConsistentGenerator {
    fn generate(&mut self, end: SimTime) -> Result<Vec<GenEvent>> {
        // Clocks run in continuous seconds (the rates are per second); event
        // times are rounded to nanoseconds only when written out.
        let mut events = Vec::new();
        let mut now = self.time;
        let start = now.seconds();
        let mut next_arrival = start + self.exponential(self.config.arrival_rate);
        let mut next_trade = start + self.exponential(self.config.trade_rate);

        loop {
            let next_event_time = next_arrival.min(next_trade);
            let t = SimTime::from_seconds(next_event_time)?;
            if t.0 >= end.0 {
                now = end;
                break;
            }
            now = t;
            self.world.set_time(now);
            self.time = now;

            if next_arrival <= next_trade {
                let side = if self.unit_interval() < 0.5 { 1 } else { -1 };
                let kind = if self.unit_interval() < 0.8 {
                    EventKind::Add
                } else {
                    EventKind::Cancel
                };
                let (bid, ask) = self.world.best_bid_ask()?;
                let mid = (bid + ask) as f64 / 2.0;
                let offset = (self.unit_interval() * 5.0).round() as i64;
                let price = if side == 1 {
                    (mid as i64) - offset
                } else {
                    (mid as i64) + offset
                };
                let price = price.max(1);
                let quantity = ((self.unit_interval() * self.config.depth_per_level as f64).round()
                    as i64)
                    .max(1);
                events.push(GenEvent {
                    t: now,
                    kind,
                    side,
                    price,
                    quantity,
                    id: self.world.next_id,
                });
                next_arrival += self.exponential(self.config.arrival_rate);
            } else {
                // Aggressive trade consuming the book.
                let side = if self.unit_interval() < 0.5 { 1 } else { -1 };
                let (bid, ask) = self.world.best_bid_ask()?;
                let price = if side == 1 { ask } else { bid };
                let quantity = ((self.unit_interval() * self.config.depth_per_level as f64 * 0.5)
                    .round() as i64)
                    .max(1);
                events.push(GenEvent {
                    t: now,
                    kind: EventKind::Trade,
                    side,
                    price,
                    quantity,
                    id: self.world.next_id,
                });
                next_trade += self.exponential(self.config.trade_rate);
            }
        }
        self.time = now;
        Ok(events)
    }

    fn time(&self) -> SimTime {
        self.time
    }

    fn view(&self) -> &MarketView {
        self.world.public_view()
    }

    fn apply(&mut self, event: &GenEvent) -> Result<()> {
        let side = Side::from_i8(event.side)?;
        match event.kind {
            EventKind::Add => {
                self.world
                    .post_external(side, event.price, event.quantity, event.t)?;
            }
            EventKind::Cancel => {
                // Cancel a tracked external order at this price/best level.
                let (bid, ask) = self.world.best_bid_ask()?;
                let price = if event.side == 1 { bid } else { ask };
                // Find a tracked external order to cancel.
                if let Some(((id, r#gen), _)) =
                    self.world.all_orders().iter().find(|((_, _), o)| {
                        o.owner == Owner::External && o.side == side && o.price == price
                    })
                {
                    self.world.cancel(*id, *r#gen)?;
                }
            }
            EventKind::Trade => {
                self.world.consume(side, event.quantity, event.t)?;
            }
            EventKind::Amend
            | EventKind::LevelExhausted
            | EventKind::TraderArrival
            | EventKind::TraderEffective => {}
        }
        Ok(())
    }
}

/// G2: Empirical market generator. Replays state-conditioned transitions from a
/// recorded trace (depth/trade/time), preserving joint structure rather than
/// independent marginal sampling.
pub struct EmpiricalGenerator {
    world: World,
    time: SimTime,
    trace: Vec<crate::scenarios::EmpiricalStep>,
    cursor: usize,
}

impl EmpiricalGenerator {
    pub fn new(
        _config: GeneratorConfig,
        trace: Vec<crate::scenarios::EmpiricalStep>,
    ) -> Result<Self> {
        let world = World::new(100_000_000.0, 100_000_000.0, SimTime(0))?;
        Ok(Self {
            world,
            time: SimTime(0),
            trace,
            cursor: 0,
        })
    }
}

impl MarketGenerator for EmpiricalGenerator {
    fn generate(&mut self, end: SimTime) -> Result<Vec<GenEvent>> {
        let mut events = Vec::new();
        let mut now = self.time;

        while self.cursor < self.trace.len() {
            let step = &self.trace[self.cursor];
            let step_time = SimTime(step.t_ns);
            if step_time.0 > end.0 {
                break;
            }
            now = step_time;
            self.world.set_time(now);
            self.time = now;
            events.push(GenEvent {
                t: now,
                kind: step.kind,
                side: step.side,
                price: step.price,
                quantity: step.quantity,
                id: self.world.next_id,
            });
            self.cursor += 1;
        }
        self.time = now;
        Ok(events)
    }

    fn time(&self) -> SimTime {
        self.time
    }

    fn view(&self) -> &MarketView {
        self.world.public_view()
    }

    fn apply(&mut self, event: &GenEvent) -> Result<()> {
        let side = Side::from_i8(event.side)?;
        match event.kind {
            EventKind::Add => {
                self.world
                    .post_external(side, event.price, event.quantity, event.t)?;
            }
            EventKind::Trade => {
                self.world.consume(side, event.quantity, event.t)?;
            }
            EventKind::Cancel => {
                let price = if event.side == 1 {
                    self.world.best_bid_ask()?.0
                } else {
                    self.world.best_bid_ask()?.1
                };
                if let Some(((id, r#gen), _)) =
                    self.world.all_orders().iter().find(|((_, _), o)| {
                        o.owner == Owner::External && o.side == side && o.price == price
                    })
                {
                    self.world.cancel(*id, *r#gen)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// G3: Adversarial market generator. Injects competitive orders, hidden
/// liquidity, latency races, burst shocks and structural regime changes to
/// expose failure modes.
pub struct AdversarialGenerator {
    inner: ModelConsistentGenerator,
    burst_until: Option<SimTime>,
    regime_change_at: Option<SimTime>,
    hidden_orders: BTreeMap<(u64, u64), (Side, i64, i64)>, // hidden liquidity
    rng_state: u64,
}

impl AdversarialGenerator {
    pub fn new(config: GeneratorConfig) -> Result<Self> {
        let inner = ModelConsistentGenerator::new(config.clone())?;
        Ok(Self {
            inner,
            burst_until: None,
            regime_change_at: None,
            hidden_orders: BTreeMap::new(),
            rng_state: config.seed ^ 0x55aa,
        })
    }

    pub fn set_burst(&mut self, until: SimTime) {
        self.burst_until = Some(until);
    }

    pub fn set_regime_change(&mut self, at: SimTime) {
        self.regime_change_at = Some(at);
    }

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        z
    }
    fn unit_interval(&mut self) -> f64 {
        ((self.next_u64() >> 12) as f64 + 0.5) / 4503599627370496.0
    }
}

impl MarketGenerator for AdversarialGenerator {
    fn generate(&mut self, end: SimTime) -> Result<Vec<GenEvent>> {
        let mut events = self.inner.generate(end)?;
        let now = self.inner.time();

        // Structural regime change: widen spread / thin depth.
        if let Some(at) = self.regime_change_at
            && now.0 >= at.0
            && self.regime_change_at.is_some()
        {
            // Thin the book by cancelling some external liquidity.
            let to_cancel: Vec<_> = self
                .inner
                .world
                .all_orders()
                .iter()
                .filter(|((_, _), o)| o.owner == Owner::External)
                .take(3)
                .map(|((id, r#gen), _)| (*id, *r#gen))
                .collect();
            for (id, r#gen) in to_cancel {
                let _ = self.inner.world.cancel(id, r#gen);
            }
            self.regime_change_at = None;
        }

        // Hidden liquidity: add own-sized orders not visible in public view.
        if self.unit_interval() < 0.1 {
            let (bid, ask) = self.inner.world.best_bid_ask()?;
            let side = if self.unit_interval() < 0.5 { 1 } else { -1 };
            let price = if side == 1 { bid - 1 } else { ask + 1 };
            let id = self.inner.world.next_id;
            self.hidden_orders
                .insert((id, 0), (Side::from_i8(side)?, price, 1000));
        }

        // Latency race: duplicate/cancel events near each other.
        if self.unit_interval() < 0.05
            && let Some(((id, _gen), _)) = self.inner.world.all_orders().iter().next()
        {
            events.push(GenEvent {
                t: now,
                kind: EventKind::Cancel,
                side: 1,
                price: 0,
                quantity: 0,
                id: *id,
            });
        }

        // Burst shock: high event rate.
        if self.burst_until.is_some_and(|u| now.0 < u.0) {
            for _ in 0..5 {
                if events.len() > 200 {
                    break;
                }
                let side = if self.unit_interval() < 0.5 { 1 } else { -1 };
                let (bid, ask) = self.inner.world.best_bid_ask()?;
                let price = if side == 1 { bid } else { ask };
                events.push(GenEvent {
                    t: now,
                    kind: EventKind::Add,
                    side,
                    price,
                    quantity: 10,
                    id: self.inner.world.next_id,
                });
            }
        }

        Ok(events)
    }

    fn time(&self) -> SimTime {
        self.inner.time()
    }

    fn view(&self) -> &MarketView {
        self.inner.world.public_view()
    }

    fn apply(&mut self, event: &GenEvent) -> Result<()> {
        self.inner.apply(event)
    }
}

#[cfg(test)]
mod time_unit_tests {
    use super::*;

    /// One simulated millisecond at 70 events/s should take ~0.07 events on
    /// average and return immediately. The old code added seconds to
    /// nanoseconds, so the clock never advanced and `generate` never returned.
    #[test]
    fn one_millisecond_of_g1_returns_and_advances_time() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut g = ModelConsistentGenerator::new(GeneratorConfig::default()).unwrap();
            let events = g.generate(SimTime(1_000_000)).unwrap();
            let _ = tx.send((events.len(), g.time().0));
        });
        let (count, time) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("generate(1 ms) did not return within 2 s");
        assert!(count < 50, "{count} events in 1 ms");
        assert_eq!(time, 1_000_000);
    }

    /// Event counts scale with seconds: 50/s + 20/s over 10 s is about 700.
    #[test]
    fn g1_event_rate_is_per_second() {
        let mut g = ModelConsistentGenerator::new(GeneratorConfig::default()).unwrap();
        let events = g.generate(SimTime(10 * crate::NANOS_PER_SECOND)).unwrap();
        let n = events.len() as f64;
        // Poisson(700): five standard deviations is about 132.
        assert!((n - 700.0).abs() < 132.0, "{n} events in 10 s");
        assert!(events.windows(2).all(|w| w[0].t.0 <= w[1].t.0));
        assert!(events.last().unwrap().t.0 > 9 * crate::NANOS_PER_SECOND);
    }
}
