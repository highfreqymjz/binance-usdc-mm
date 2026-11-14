//! Offline recorded-data diagnostics, model-build tools, and numerical oracles.
//!
//! Recorded Binance public frames go through the production Session and Engine;
//! Counterfactual passive-order diagnostics are kept separate from the
//! production account and are never treated as own fills or realized PnL.
//! Real-market calibration, real order execution and economic acceptance
//! require separate evidence. This offline tool never authenticates or sends
//! orders to a real venue. Time is integer nanoseconds; rates are per second
//! and converted once where the offline model requires it.

pub mod accounting;
pub mod book;
pub mod oracle;
pub mod passive_replay;
pub mod release_calibration;
pub mod stats;
pub mod training_export;
