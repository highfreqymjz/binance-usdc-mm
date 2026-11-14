//! Shared market-making kernel. No exchange protocol or networking dependency.
pub use trading_types::{Result, Units, rules::PriceBand};
pub mod checkpoint;
pub mod contracts;
pub mod engine;
pub mod experiment;
pub mod health;
pub mod joint;
pub mod journal;
pub mod ledger;
pub mod observation;
pub mod orders;
pub mod request_budget;
pub mod risk;
pub mod safety;

pub mod facts;

pub mod input;

pub mod fencing;
pub mod handoff;
pub mod recovery;

pub mod status;

pub mod service;
