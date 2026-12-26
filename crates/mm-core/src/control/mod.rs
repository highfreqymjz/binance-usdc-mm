pub mod fair;
pub mod lifecycle;
pub mod evaluation;
pub mod quote;
pub mod risk;
mod passage;
pub use passage::study::{Forward,Origin};

pub mod condition;
pub mod execution;
pub mod interval;
pub mod inventory;
pub mod mark_risk;
pub(crate) mod publication;
pub mod market;
pub mod model;
pub mod reward;
pub mod select;
pub mod snapshot;
pub mod terminal;

/// Base anchors shared with depth diagnostics. Positive ticks improve.
pub fn passive_offsets(spread: i64) -> [i64; 6] {
    let spread = spread.max(1);
    [0, -1, 1, spread / 2, spread - 1, -spread]
}
