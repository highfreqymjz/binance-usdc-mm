//! Only measured public prints supply allocation. No private order cohorts.
use crate::Result;
use serde::{Deserialize, Serialize};

/// Observed service during completed best-price stays.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLaw {
    pub cells: Vec<PublicServiceCell>,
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

impl PublicServiceLaw {
    pub fn validate(&self) -> Result<()> {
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
        Ok(self.cells.len() != later.cells.len()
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
