//! Exogenous market processes that drive the simulated venue.
//!
//! - [`qr_hawkes`] (G1, *model-consistent*): samples mm-core's production
//!   queue-reactive marked Hawkes law against the simulated book. Use it to
//!   check that the model's own machinery (filters, values, decisions) is
//!   numerically right *inside the model's assumptions*. A strategy that does
//!   well here has only shown it does well in the world the model assumes.
//! - [`adversarial`] (G3, *adversarial*): a different model family (regime-
//!   switching compound Poisson flow with informed sniping after fundamental
//!   jumps). Use it to look for losses when the model's assumptions fail.
//!
//! Both apply their events through [`Venue::apply`], so matching, queue
//! priority and own-order exposure are the same mechanics in either world.

pub mod adversarial;
pub mod qr_hawkes;

use crate::{
    SimTime,
    venue::{Applied, Venue},
};
use trading_types::Result;

pub trait MarketProcess {
    /// Short name for reports.
    fn name(&self) -> &'static str;
    /// Sample the next exogenous event strictly before `end` given the
    /// current venue state, apply it, and return it; `None` when no event
    /// happens before `end` (the process clock is then at `end`). The venue
    /// may change between calls (own commands); every call conditions on the
    /// state it is given, which is exact for these memoryless-between-events
    /// laws.
    fn step(&mut self, venue: &mut Venue, end: SimTime) -> Result<Option<Applied>>;
}
