//! Conditional Maker fill moments at the shared public first-arrival boundary.
use super::interval::Interval;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillMoments {
    pub probability: Interval,
    pub lots: Interval,
    /// E[F²] in squared unsigned Maker lots, conditional on the same branch.
    pub lots_squared: Interval,
    /// E[F × ΔM] in unsigned Maker lots × Mark ticks; side is applied in Reward.
    pub lot_mark_ticks: Option<Interval>,
}

impl FillMoments {
    pub fn zero() -> Self {
        Self {
            probability: Interval::point(0.0),
            lots: Interval::point(0.0),
            lots_squared: Interval::point(0.0),
            lot_mark_ticks: Some(Interval::point(0.0)),
        }
    }
}
