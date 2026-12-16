//! Shared conditional execution and single economic selector.
pub(crate) mod surface;
pub use surface::passive_offsets;
pub mod condition;
pub(crate) mod decide;
pub(crate) mod forecast;
pub mod execution;
pub mod interval;
pub mod inventory;
pub mod mark_risk;
pub(crate) mod publication;
pub use publication::SurfaceSummary;
pub mod market;
pub mod model;
pub mod reward;
pub mod select;
pub mod snapshot;
pub mod terminal;
