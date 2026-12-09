//! Public market statistics shared by the Trader and the Learner. Prices and
//! quantities are integer ticks/lots inside this model; conversion to
//! exchange atoms is explicit at the boundary. Model output is not
//! execution authorization.
pub mod calibration;
pub mod command_filter;
pub mod control;
pub mod controller;
pub mod fifo;
pub mod fitting;
pub mod hawkes;
pub mod numeric;
pub mod online;
pub mod prediction;
pub mod response;
pub mod statistics;
