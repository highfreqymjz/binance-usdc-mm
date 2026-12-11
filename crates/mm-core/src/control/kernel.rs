//! The shared joint economic kernel: the canonical sparse generator and
//! rewards (`generator`), the conditional joint-fill transitions
//! (`joint_fill`), command phase laws (`phases`), the production event law
//! (`market_events`) and the T/C moments on the counting extension
//! (`moments`).
pub(crate) mod joint_fill;
pub(crate) mod generator;
pub(crate) mod phases;
pub(crate) mod market_events;
pub(crate) mod moments;
