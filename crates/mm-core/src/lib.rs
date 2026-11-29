//! Shared market-making kernel. No exchange protocol or networking dependency.
pub mod decimal;
pub mod learning;
pub mod rules;
pub type Result<T> = std::result::Result<T, String>;
pub use crate::decimal::{
    RESIDUAL_DECIMALS, rounded_atoms, scaled as atoms, scaled, scaled_wide as wide_atoms,
    scaled_wide, scaled_wide_nearest as nearest_atoms, scaled_wide_nearest,
};
pub use crate::rules::{LimitRules, PriceBand, Units, Units as CoreUnits};
pub mod checkpoint;
pub mod contracts;
pub mod control;
pub mod engine;
pub mod health;
pub mod joint;
pub mod journal;
mod history_file;
pub mod ledger;
pub mod observation;
pub mod operating_ledger;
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

#[cfg(kani)]
mod kani_contracts;
