//! The shared joint economic kernel: the sparse generator and rewards
//! (`generator`), the conditional joint-fill transitions (`joint_fill`),
//! command phase laws (`phases`) and the production event law
//! (`market_events`).
pub(crate) mod joint_fill;
pub(crate) mod generator;
pub(crate) mod phases;
pub(crate) mod market_events;
