//! The production control path of the final design (§5, §6, §8, §9, §11,
//! §14): a public market state shared by every candidate, a low-dimensional
//! conditional execution belief, one local step kernel, one reward vector,
//! the relative value of a fixed continuation published as an immutable
//! snapshot, and the one-step selection the Trader runs on its hot path.
//!
//! Model output is never send authorization: the Core revalidates hard
//! protection, the authorization and venue legality before any send.
pub mod execution;
pub mod interval;
pub mod kernel;
pub mod market;
pub mod model;
pub mod reward;
pub mod select;
pub mod snapshot;
pub mod solve;
pub mod space;
