//! Only measured public prints supply allocation. No private order cohorts.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Observed service during completed best-price stays.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLaw {
    pub cells: Vec<PublicServiceCell>,
    pub paths: std::sync::Arc<[ServicePath]>,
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

/// One completed public price spell, followed to the next distinct move.
/// The last millisecond is ambiguous. Its prints provide a volume interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePath {
    pub start_ms: u64,
    pub best: [i64;2],
    pub shown: Option<[i64;2]>,
    /// Same-price display changes on the unique anchor only.
    pub sizes: Vec<(u64,[i64;2])>,
    pub continuation_ms: u64,
    pub side: usize,
    pub distance: i64,
    pub duration_ms: u64,
    pub prints: Vec<(u64, i64)>,
    pub jump_twice: i64,
    pub continuation_twice: i64,
    pub weight: f64,
}

impl PublicServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if self.paths.iter().any(|p| {
            p.best[0]<=0 || p.best[0]>=p.best[1] || p.shown.is_some_and(|d|d.contains(&0)||d.iter().any(|v|*v<0))
                || p.side > 1
                || p.distance < 0
                || (!p.sizes.is_empty() && (p.side,p.distance)!=(0,0))
                || p.sizes.iter().any(|(t,d)|*t>=p.duration_ms||d.iter().any(|x|*x<=0))
                || p.sizes.windows(2).any(|w|w[0].0>w[1].0)
                || p.duration_ms == 0
                || !p.weight.is_finite()
                || p.weight <= 0.
                || p.continuation_ms == 0
                || p.start_ms.checked_add(p.duration_ms).and_then(|t| t.checked_add(p.continuation_ms)).is_none()
                || (p.prints.is_empty() && (p.side, p.distance) != (0, 0))
                || p.prints
                    .iter()
                    .any(|&(t, v)| t == 0 || t > p.duration_ms || v <= 0)
                || p.prints.windows(2).any(|w| w[0].0 > w[1].0)
                || p.prints
                    .iter()
                    .try_fold(0i64, |a, x| a.checked_add(x.1))
                    .is_none()
        }) {
            return Err("invalid cumulative service path".into());
        }
        let mut end = None;
        for spell in self.paths.chunk_by(|a,b| a.start_ms == b.start_ms) {
            let head = &spell[0];
            if (head.side, head.distance) != (0, 0)
                || end.is_some_and(|t| head.start_ms < t)
                || spell.windows(2).any(|w| (w[0].side,w[0].distance) >= (w[1].side,w[1].distance))
                || spell.iter().any(|p| p.best!=head.best || p.shown!=head.shown || p.duration_ms != head.duration_ms
                    || p.continuation_ms != head.continuation_ms || p.weight != head.weight
                    || p.jump_twice != head.jump_twice || p.continuation_twice != head.continuation_twice)
            { return Err("inconsistent joint service spell".into()); }
            end = Some(head.start_ms + head.duration_ms);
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
