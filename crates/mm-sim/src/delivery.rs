//! What the venue sends and how the network delivers it.
//!
//! Public messages: batched L2 book snapshots (top levels, total quantity
//! per price as a venue publishes it, own quantity included), individual
//! trades with the *aggressor* side (as the production adapters record it:
//! +1 when the buyer took liquidity), and mark/reference updates. Private
//! messages: order acks and rejects, fills with their fee, cancel results
//! and funding cash. Requests (own commands) travel to the venue and take
//! effect only on arrival.
//!
//! Each path has a latency law (fixed part plus exponential jitter). Paths
//! are FIFO unless a reorder fault is active. Fault windows change delivery:
//! extra latency, an outage (public messages lost, private messages and
//! requests held until the outage ends), public message loss, reordering.
//! All randomness comes from the path's own seeded stream.

use crate::{SimTime, book::Side};
use mm_core::joint::numeric::Random;
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    PostOnlyWouldCross,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// Top levels best first as (price ticks, total lots).
    Book {
        venue_time: SimTime,
        bids: Vec<(i64, i64)>,
        asks: Vec<(i64, i64)>,
    },
    Trade {
        venue_time: SimTime,
        aggressor: Side,
        price: i64,
        quantity: i64,
    },
    Mark {
        venue_time: SimTime,
        mark: i64,
        reference: i64,
    },
    Accepted {
        venue_time: SimTime,
        client_id: u64,
    },
    Rejected {
        venue_time: SimTime,
        client_id: u64,
        reason: RejectReason,
    },
    Fill {
        venue_time: SimTime,
        client_id: u64,
        trade_id: u64,
        side: Side,
        price: i64,
        quantity: i64,
        /// Signed fee in money atoms (negative is a rebate) and its exact
        /// rounding residual in 1e-18 money units.
        fee_atoms: i128,
        fee_residual: i128,
    },
    Canceled {
        venue_time: SimTime,
        client_id: u64,
        remaining: i64,
    },
    /// The cancel found no live order (already filled or cancelled).
    CancelRejected {
        venue_time: SimTime,
        client_id: u64,
    },
    Funding {
        venue_time: SimTime,
        id: String,
        delta_atoms: i128,
        residual: i128,
    },
}

impl Message {
    pub fn is_public(&self) -> bool {
        matches!(
            self,
            Message::Book { .. } | Message::Trade { .. } | Message::Mark { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Path {
    Public,
    Private,
    Request,
}

/// Delay = `fixed_ns` + Exponential(mean `jitter_mean_ns`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latency {
    pub fixed_ns: u64,
    pub jitter_mean_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Fault {
    /// Every path is slower by this much.
    ExtraLatency { ns: u64 },
    /// Disconnected: public messages are lost; private messages and
    /// requests are held and delivered (in order) after the window.
    Outage,
    /// Each public message is lost with this probability.
    PublicLoss { probability: f64 },
    /// FIFO is not enforced and jitter grows by this mean.
    Reorder { extra_jitter_mean_ns: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FaultWindow {
    pub start: SimTime,
    pub end: SimTime,
    pub fault: Fault,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub public: Latency,
    pub private: Latency,
    pub request: Latency,
    pub faults: Vec<FaultWindow>,
}

impl NetworkConfig {
    pub fn validate(&self) -> Result<()> {
        for w in &self.faults {
            if w.end <= w.start {
                return Err("empty fault window".into());
            }
            if let Fault::PublicLoss { probability } = w.fault
                && !(0.0..=1.0).contains(&probability)
            {
                return Err("loss probability outside [0, 1]".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkStats {
    pub sent: u64,
    pub lost: u64,
    pub held_by_outage: u64,
    /// Messages delivered earlier than a message sent before them on the
    /// same path.
    pub overtakes: u64,
    pub total_delay_ns: u128,
}

#[derive(Debug, Clone)]
pub struct Network {
    config: NetworkConfig,
    rng: Random,
    last: [SimTime; 3],
    pub stats: NetworkStats,
}

fn index(path: Path) -> usize {
    match path {
        Path::Public => 0,
        Path::Private => 1,
        Path::Request => 2,
    }
}

impl Network {
    pub fn new(config: NetworkConfig, seed: u64) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            rng: Random::new(seed),
            last: [SimTime(0); 3],
            stats: NetworkStats::default(),
        })
    }

    fn active(&self, t: SimTime) -> impl Iterator<Item = &FaultWindow> {
        self.config
            .faults
            .iter()
            .filter(move |w| w.start <= t && t < w.end)
    }

    fn jitter(&mut self, mean_ns: u64) -> Result<u64> {
        if mean_ns == 0 {
            return Ok(0);
        }
        let seconds = self.rng.exponential(1.0)? * mean_ns as f64 / 1e9;
        crate::seconds_to_ns(seconds)
    }

    /// When a message sent at `sent` on `path` becomes available to its
    /// receiver; `None` when it is lost.
    pub fn deliver_at(&mut self, path: Path, sent: SimTime) -> Result<Option<SimTime>> {
        self.stats.sent += 1;
        let latency = match path {
            Path::Public => self.config.public,
            Path::Private => self.config.private,
            Path::Request => self.config.request,
        };
        let mut extra = 0u64;
        let mut outage_end: Option<SimTime> = None;
        let mut loss = 0.0f64;
        let mut reorder_jitter = None;
        let windows: Vec<FaultWindow> = self.active(sent).copied().collect();
        for w in windows {
            match w.fault {
                Fault::ExtraLatency { ns } => extra += ns,
                Fault::Outage => outage_end = Some(outage_end.map_or(w.end, |e| e.max(w.end))),
                Fault::PublicLoss { probability } => loss = loss.max(probability),
                Fault::Reorder {
                    extra_jitter_mean_ns,
                } => reorder_jitter = Some(extra_jitter_mean_ns),
            }
        }
        if path == Path::Public {
            if outage_end.is_some() {
                self.stats.lost += 1;
                return Ok(None);
            }
            if loss > 0.0 && self.rng.uniform() < loss {
                self.stats.lost += 1;
                return Ok(None);
            }
        }
        let mut delay = latency.fixed_ns + extra + self.jitter(latency.jitter_mean_ns)?;
        if let Some(mean) = reorder_jitter {
            delay += self.jitter(mean)?;
        }
        let mut at = SimTime(sent.0 + delay);
        if let Some(end) = outage_end {
            self.stats.held_by_outage += 1;
            at = at.max(SimTime(end.0 + latency.fixed_ns));
        }
        let i = index(path);
        if reorder_jitter.is_none() {
            at = at.max(self.last[i]);
        } else if at < self.last[i] {
            self.stats.overtakes += 1;
        }
        self.last[i] = self.last[i].max(at);
        self.stats.total_delay_ns += u128::from(at.0 - sent.0);
        Ok(Some(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(faults: Vec<FaultWindow>) -> NetworkConfig {
        NetworkConfig {
            public: Latency {
                fixed_ns: 1_000_000,
                jitter_mean_ns: 500_000,
            },
            private: Latency {
                fixed_ns: 2_000_000,
                jitter_mean_ns: 0,
            },
            request: Latency {
                fixed_ns: 3_000_000,
                jitter_mean_ns: 1_000_000,
            },
            faults,
        }
    }

    #[test]
    fn latency_is_added_and_paths_stay_fifo() {
        let mut n = Network::new(config(vec![]), 1).unwrap();
        let mut last = SimTime(0);
        for k in 0..1000u64 {
            let sent = SimTime(k * 10_000);
            let at = n.deliver_at(Path::Public, sent).unwrap().unwrap();
            assert!(at.0 >= sent.0 + 1_000_000);
            assert!(at >= last);
            last = at;
        }
        let mean = n.stats.total_delay_ns as f64 / 1000.0;
        // FIFO clamping only lengthens delays.
        assert!(mean >= 1_400_000.0, "{mean}");
        assert_eq!(
            n.deliver_at(Path::Private, SimTime(0)).unwrap().unwrap(),
            SimTime(2_000_000).max(SimTime(0))
        );
    }

    #[test]
    fn outage_loses_public_and_holds_private_and_requests() {
        let w = FaultWindow {
            start: SimTime(1_000),
            end: SimTime(50_000_000),
            fault: Fault::Outage,
        };
        let mut n = Network::new(config(vec![w]), 1).unwrap();
        assert_eq!(n.deliver_at(Path::Public, SimTime(2_000)).unwrap(), None);
        let p = n
            .deliver_at(Path::Private, SimTime(2_000))
            .unwrap()
            .unwrap();
        assert!(p.0 >= 52_000_000);
        let r = n
            .deliver_at(Path::Request, SimTime(2_000))
            .unwrap()
            .unwrap();
        assert!(r.0 >= 53_000_000);
        // After the window: normal again.
        assert!(
            n.deliver_at(Path::Public, SimTime(60_000_000))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn extra_latency_and_loss_and_reorder_change_delivery() {
        let spike = FaultWindow {
            start: SimTime(0),
            end: SimTime(1_000_000_000),
            fault: Fault::ExtraLatency { ns: 40_000_000 },
        };
        let mut n = Network::new(config(vec![spike]), 1).unwrap();
        let at = n.deliver_at(Path::Private, SimTime(0)).unwrap().unwrap();
        assert_eq!(at, SimTime(42_000_000));

        let loss = FaultWindow {
            start: SimTime(0),
            end: SimTime(u64::MAX / 2),
            fault: Fault::PublicLoss { probability: 0.3 },
        };
        let mut n = Network::new(config(vec![loss]), 2).unwrap();
        let lost = (0..10_000)
            .filter(|k| {
                n.deliver_at(Path::Public, SimTime(k * 1000))
                    .unwrap()
                    .is_none()
            })
            .count();
        assert!((lost as f64 / 10_000.0 - 0.3).abs() < 0.03, "{lost}");

        let reorder = FaultWindow {
            start: SimTime(0),
            end: SimTime(u64::MAX / 2),
            fault: Fault::Reorder {
                extra_jitter_mean_ns: 5_000_000,
            },
        };
        let mut n = Network::new(config(vec![reorder]), 3).unwrap();
        for k in 0..1000u64 {
            n.deliver_at(Path::Private, SimTime(k * 100_000)).unwrap();
        }
        assert!(n.stats.overtakes > 100, "{:?}", n.stats);
    }
}
