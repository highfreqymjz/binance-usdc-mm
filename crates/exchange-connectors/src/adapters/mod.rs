//! Venue adapters. Kraken and Binance implement [`crate::adapter::ExecutionAdapter`]
//! for their respective venues; the synthetic adapter is a deterministic third
//! adapter used for conformance and fault-injection tests.

pub mod binance;
pub mod kraken;
pub mod synthetic;
