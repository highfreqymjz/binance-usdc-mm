//! Offline recorded-data diagnostics, model-build tools, and numerical oracles.
//!
//! Recorded observations are processed through the production Session and
//! Engine. The remaining arithmetic modules are deterministic numerical
//! oracles; they do not generate markets, model own fills, authenticate, or
//! send orders. Real execution and economic acceptance require separate
//! evidence.

pub mod accounting;
pub mod book;
pub mod oracle;
pub mod release_calibration;
pub mod stats;
pub mod training_export;
