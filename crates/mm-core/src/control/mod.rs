//! The production control path of the final design (§5, §6, §8, §9, §11,
//! §14): a public market state shared by every candidate, a low-dimensional
//! conditional execution belief, one local step kernel, one reward vector,
//! finite local bounds for one continuation, and the one-step selection
//! the Trader runs on its hot path.
//!
//! Model output is never send authorization: the Core revalidates hard
//! protection, the authorization and venue legality before any send.
pub mod condition;
pub(crate) mod decide;
pub(crate) mod forecast;
pub mod execution;
pub mod fill;
pub mod interval;
pub mod inventory;
pub mod kernel;
pub mod mark_risk;
pub(crate) mod pipeline;
pub(crate) mod publication;
pub(crate) mod reference;
pub(crate) mod release;
pub mod market;
pub mod model;
pub mod reward;
pub mod select;
pub mod snapshot;
pub mod terminal;
pub mod value;
