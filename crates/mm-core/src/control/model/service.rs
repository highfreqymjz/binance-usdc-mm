//! Only measured public prints supply allocation. No private order cohorts.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Independent FIFO observations and a shared event tape for joint valuation.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLaw {
    pub cells: Vec<PublicServiceCell>,
    pub paths: std::sync::Arc<ResidualLaw>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceCell {
    pub distance_ticks: i64,
    pub side: usize,
    pub ordinary_lots: u64,
    pub served: f64,
    pub ordinary: f64,
    /// The effective number of independent blocks, N²/Σρ²N_b² (the block is
    /// the unit of evidence; unequal or discounted blocks count less).
    pub effective_blocks: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    pub best: [i64; 2],
    pub shown: [i64; 2],
}

impl Book {
    pub(crate) fn valid(self) -> bool {
        self.best[0] > 0 && self.best[1] > self.best[0] && self.shown.iter().all(|&n| n > 0)
    }
    pub fn spread(self) -> i64 {
        self.best[1] - self.best[0]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    Book(Book),
    Print { side: usize, price: i64, lots: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ServiceEvent {
    pub ms: u64,
    pub received: u64,
    pub sequence: u64,
    pub change: Change,
    pub decay: f64,
    pub run: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Cut {
    pub spell: Spell,
    pub ms: u64,
    pub received: u64,
    pub sequence: u64,
    pub book: Book,
    pub age_ns: u64,
    pub decay: f64,
    pub from: usize,
    pub until: usize,
    pub frontier_ms: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidualLaw {
    pub horizon_ns: Option<u64>,
    pub events: Vec<ServiceEvent>,
    pub cuts: Vec<Cut>,
    pub mean_life_ns: Option<f64>,
}

#[derive(Clone, Copy)]
pub struct Window<'a> {
    pub start: Cut,
    pub events: &'a [ServiceEvent],
}

impl Window<'_> {
    pub(crate) fn terminal_book(&self) -> Book {
        self.future()
            .rev()
            .find_map(|e| match e.change {
                Change::Book(book) => Some(book),
                _ => None,
            })
            .unwrap_or(self.start.book)
    }
    pub fn future(&self) -> impl DoubleEndedIterator<Item = &ServiceEvent> {
        self.events
            .iter()
            .filter(|e| e.sequence > self.start.sequence)
    }
    pub fn match_ns(&self, e: &ServiceEvent) -> u64 {
        e.ms.saturating_sub(self.start.ms).saturating_mul(1_000_000)
    }
    pub fn visible_ns(&self, e: &ServiceEvent) -> u64 {
        e.received
            .saturating_sub(self.start.received)
            .max(self.match_ns(e))
    }
}

impl ResidualLaw {
    pub fn window(&self, start: Cut, end_ns: u64) -> Option<Window<'_>> {
        if self.horizon_ns.is_some_and(|h| h != end_ns) {
            return None;
        }
        let last = start.ms.checked_add(end_ns / 1_000_000)?;
        if last >= start.frontier_ms {
            return None;
        }
        let events = self.events.get(start.from..start.until)?;
        let n = events.partition_point(|e| e.ms <= last);
        Some(Window {
            start,
            events: &events[..n],
        })
    }
    pub(crate) fn valid(&self) -> bool {
        self.mean_life_ns.is_none_or(|m| m > 0. && m.is_finite())
            && self
                .events
                .windows(2)
                .all(|w| (w[0].run, w[0].ms) <= (w[1].run, w[1].ms))
            && self.events.iter().all(|e| {
                e.decay.is_finite()
                    && match e.change {
                        Change::Book(b) => b.valid(),
                        Change::Print { side, price, lots } => side < 2 && price > 0 && lots > 0,
                    }
            })
            && self.cuts.iter().all(|c| {
                c.book.valid()
                    && c.spell
                        .start
                        .is_none_or(|start| c.received.checked_sub(start) == Some(c.age_ns))
                    && c.spell
                        .last_print
                        .iter()
                        .flatten()
                        .all(|&t| t <= c.received && c.spell.start.is_some_and(|a| a <= t))
                    && c.decay.is_finite()
                    && c.ms < c.frontier_ms
                    && self.events.get(c.from..c.until).is_some_and(|span| {
                        span.is_empty()
                            || (span[0].run == span.last().unwrap().run
                                && span.last().unwrap().ms < c.frontier_ms)
                    })
            })
    }
}

impl PublicServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if !self.paths.valid() {
            return Err("invalid residual service tape".into());
        }
        if self.cells.windows(2).any(|pair| {
            (pair[0].side, pair[0].distance_ticks, pair[0].ordinary_lots)
                >= (pair[1].side, pair[1].distance_ticks, pair[1].ordinary_lots)
        }) || self.cells.iter().any(|cell| {
            cell.side > 1
                || cell.distance_ticks < 0
                || cell.ordinary_lots == 0
                || !(cell.ordinary.is_finite() && cell.ordinary > 0.0)
                || !(cell.served.is_finite() && cell.served >= 0.0 && cell.served <= cell.ordinary)
                || !(cell.effective_blocks.is_finite() && cell.effective_blocks > 0.0)
        }) {
            return Err("invalid public service law".into());
        }
        Ok(())
    }

    pub fn refuted_by(&self, later: &Self) -> Result<bool> {
        self.validate()?;
        later.validate()?;
        Ok(self.paths != later.paths
            || self.cells.len() != later.cells.len()
            || self.cells.iter().zip(&later.cells).any(|(a, b)| {
                a.side != b.side
                    || a.distance_ticks != b.distance_ticks
                    || a.ordinary_lots != b.ordinary_lots
                    || a.served / a.ordinary != b.served / b.ordinary
            }))
    }

    pub fn public_print(&self, side: usize, distance: i64, lots: u64) -> Option<f64> {
        let index = self
            .cells
            .binary_search_by_key(&(side, distance, lots), |cell| {
                (cell.side, cell.distance_ticks, cell.ordinary_lots)
            })
            .ok()?;
        let cell = &self.cells[index];
        Some(cell.served / cell.ordinary)
    }
}

// Receive-order state. Never reconstruct the prefix by scanning future prints.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Spell {
    pub start: Option<u64>,
    pub served: [u64; 2],
    pub replenished: [u64; 2],
    pub last_print: [Option<u64>; 2],
    pub last_size: [i64; 2],
}
impl Spell {
    pub(crate) fn reset(&mut self, now: u64) {
        *self = Self {
            start: Some(now),
            ..Default::default()
        };
    }
    pub(crate) fn print(&mut self, s: usize, n: i64, now: u64) {
        if n > 0 && self.start.is_some() {
            self.served[s] = self.served[s].saturating_add(n as u64);
            self.last_print[s] = Some(now);
        }
    }
    pub(crate) fn sizes(&mut self, shown: [i64; 2]) {
        for (s, n) in shown.into_iter().enumerate() {
            if self.last_size[s] > 0 && n > self.last_size[s] {
                self.replenished[s] =
                    self.replenished[s].saturating_add((n - self.last_size[s]) as u64);
            }
        }
        self.last_size = shown;
    }
}
