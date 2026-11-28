//! Joint inference and control. Prices/quantities are integer ticks/lots inside this
//! model; conversion to exchange atoms is explicit at the boundary. Model output
//! is not execution authorization. All resource truncations are reported or fail.
pub mod action_domain;
pub mod control;
pub mod generated;
pub mod hawkes;
pub mod key_bytes;
pub mod market;
pub mod numeric;
pub mod statistics;

pub mod build_stage;
pub mod controller;
pub mod shared;
pub mod online;

pub mod qvi;

pub mod belief_qvi;

pub mod qvi_runtime;

pub mod relative_value;

pub mod wealth;


pub mod compile;

pub mod observed_training;

pub mod fitting;

pub mod parametric;
