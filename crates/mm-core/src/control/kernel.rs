//! The shared joint economic kernel: the sparse generator and rewards
//! (`generator`), the conditional joint-fill transitions (`joint_fill`),
//! command phase laws (`phases`), the production event law
//! (`market_events`), the residual refinement of the leaves (`refine`) and
//! the T/C moments on the counting extension (`moments`).
pub(crate) mod joint_fill;
pub(crate) mod generator;
pub(crate) mod phases;
pub(crate) mod market_events;
pub(crate) mod refine;
pub(crate) mod moments;
