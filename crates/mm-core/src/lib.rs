//! Shared market-making kernel. No exchange protocol or networking dependency.
pub mod decimal;
pub mod finite;
pub mod learning;
pub mod rules;
pub type Result<T> = std::result::Result<T, String>;
pub use crate::decimal::{
    RESIDUAL_DECIMALS, rounded_atoms, scaled as atoms, scaled_wide as wide_atoms,
    scaled_wide_nearest as nearest_atoms,
};
pub use crate::rules::{LimitRules, PriceBand, Units};
pub mod checkpoint;
pub mod contracts;
pub mod control;
pub mod engine;
pub mod health;
pub mod joint;
pub mod journal;
mod history_file;
pub mod ledger;
pub mod operating_ledger;
pub mod orders;
pub mod request_budget;
pub mod risk;
pub mod safety;

pub mod facts;

pub mod input;

pub mod fencing;
pub mod recovery;


pub mod status;

pub mod service;

/// Require the field to exist even when its value may be null.
pub(crate) fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    serde::Deserialize::deserialize(deserializer)
}
