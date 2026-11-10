//! Joint inference and control. Prices/quantities are integer ticks/lots inside this
//! model; conversion to exchange atoms is explicit at the boundary. Model output
//! is not execution authorization. All resource truncations are reported or fail.
pub mod adaptive;
pub mod artifact;
pub mod bridge;
pub mod connected;
pub mod control;
pub mod ctmc;
pub mod decision;
pub mod direct;
pub mod evidence;
pub mod hawkes;
pub mod inference;
pub mod job;
pub mod latency;
pub mod market;
pub mod mpc;
pub mod numeric;
pub mod observable;
pub mod outcome;
pub mod smdp;
pub mod training;

pub use mm_core::joint::Budget;

pub use mm_core::joint::controller;

pub use mm_core::joint::qvi;

pub use mm_core::joint::belief_qvi;

pub use mm_core::joint::qvi_runtime;

pub use mm_core::joint::wealth;

pub use mm_core::joint::queue_lift;

pub use mm_core::joint::execution_lift;

pub use mm_core::joint::compile;

pub use mm_core::joint::certificate;
