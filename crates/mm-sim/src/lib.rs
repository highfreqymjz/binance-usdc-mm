//! Offline recorded-data diagnostics, model-build tools, and numerical oracles.
//!
//! Recorded observations are processed through the production Session and
//! Engine. The remaining arithmetic modules verify actual-account bookkeeping and
//! finite formula invariants; they do not generate markets, model own fills,
//! authenticate, or send orders. Real execution and economic acceptance require separate
//! evidence.

pub mod accounting;
pub mod book;
pub mod release_calibration;
pub mod training_export;
