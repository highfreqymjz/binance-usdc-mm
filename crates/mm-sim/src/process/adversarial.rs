//! Adversarial stress generator: a world different from the production
//! QR-Hawkes law, used offline to examine losses when that law is misspecified.
//!
//! A two-regime (calm/stressed) continuous-time Markov chain modulates
//! compound Poisson flows. There is no self-excitation. A latent fundamental
//! value (published as the official reference and mark price) jumps; while
//! the touch is stale relative to it, informed traders snipe the stale side
//! by sweeping the whole best level, own orders included (the venue keeps
//! the last lot of a side, see `venue::Diagnostics::truncated_lots`; this cut
//! is a regular part of this declared stress world, 3-18% of the market-order lots, not a rare
//! backstop). Cancellations are
//! per resting external lot (rate proportional to queue length), so depth
//! has a stationary distribution. All rates are per second.

use super::MarketProcess;
use crate::{
    SimTime,
    book::Side,
    venue::{Applied, Exogenous, Venue},
};
use mm_core::Result;
use mm_core::joint::numeric::Random;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdversarialSpec {
    pub calm_to_stressed: f64,
    pub stressed_to_calm: f64,
    /// Per regime (calm, stressed): passive adds per side per second.
    pub add_rate: [f64; 2],
    /// Per regime: cancellation rate per resting external lot.
    pub cancel_per_lot: [f64; 2],
    /// Per regime: uninformed market orders per side per second.
    pub noise_rate: [f64; 2],
    /// Per regime: fundamental jumps per second, and jump size in ticks.
    pub jump_rate: [f64; 2],
    pub jump_ticks: i64,
    /// Probability that a jump is upward (0.5 = no trend).
    pub up_probability: f64,
    /// Snipes per second while the fundamental is at least
    /// `snipe_threshold_ticks` beyond the touch.
    pub snipe_rate: f64,
    pub snipe_threshold_ticks: i64,
}

impl Default for AdversarialSpec {
    fn default() -> Self {
        Self {
            calm_to_stressed: 0.05,
            stressed_to_calm: 0.2,
            add_rate: [12.0, 6.0],
            cancel_per_lot: [0.04, 0.08],
            noise_rate: [1.5, 3.0],
            jump_rate: [0.15, 0.6],
            jump_ticks: 3,
            up_probability: 0.5,
            snipe_rate: 40.0,
            snipe_threshold_ticks: 1,
        }
    }
}

impl AdversarialSpec {
    pub fn validate(&self) -> Result<()> {
        let rates = [
            self.calm_to_stressed,
            self.stressed_to_calm,
            self.add_rate[0],
            self.add_rate[1],
            self.cancel_per_lot[0],
            self.cancel_per_lot[1],
            self.noise_rate[0],
            self.noise_rate[1],
            self.jump_rate[0],
            self.jump_rate[1],
            self.snipe_rate,
        ];
        if rates.iter().any(|r| !r.is_finite() || *r < 0.0)
            || self.add_rate.contains(&0.0)
            || self.cancel_per_lot.contains(&0.0)
            || self.jump_ticks <= 0
            || self.snipe_threshold_ticks <= 0
            || !(0.0..=1.0).contains(&self.up_probability)
        {
            return Err("invalid adversarial spec".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Adversarial {
    spec: AdversarialSpec,
    rng: Random,
    stressed: bool,
    pub regime_switches: u64,
}

/// 1 + Geometric(p) lots.
fn lots(rng: &mut Random, success: f64) -> i64 {
    let n = (rng.uniform().ln() / (1.0 - success).ln()).floor();
    1 + n.min(50.0) as i64
}

impl Adversarial {
    pub fn new(spec: &AdversarialSpec, seed: u64) -> Result<Self> {
        spec.validate()?;
        Ok(Self {
            spec: spec.clone(),
            rng: Random::new(seed),
            stressed: false,
            regime_switches: 0,
        })
    }

    pub fn stressed(&self) -> bool {
        self.stressed
    }

    /// Sampled passive price: 0, 1 or 2 ticks behind the touch, or one tick
    /// inside it when the spread allows (never crossing).
    fn passive_price(&mut self, side: Side, bid: i64, ask: i64) -> i64 {
        let u = self.rng.uniform();
        if ask - bid > 1 && u < 0.3 {
            return match side {
                Side::Bid => bid + 1,
                Side::Ask => ask - 1,
            };
        }
        let behind = if u < 0.65 {
            0
        } else if u < 0.85 {
            1
        } else {
            2
        };
        match side {
            Side::Bid => bid - behind,
            Side::Ask => ask + behind,
        }
    }
}

impl MarketProcess for Adversarial {
    fn name(&self) -> &'static str {
        "adversarial stress regime-switching flow"
    }

    fn step(&mut self, venue: &mut Venue, end: SimTime) -> Result<Option<Applied>> {
        if end < venue.time {
            return Err("process asked to step backwards".into());
        }
        let r = usize::from(self.stressed);
        let s = &self.spec;
        let (bid, ask) = venue.book.touch()?;
        let fundamental_twice = 2 * venue.reference;
        let external: i64 = [Side::Bid, Side::Ask]
            .iter()
            .flat_map(|side| venue.book.levels(*side))
            .map(|l| l.2)
            .sum();
        let snipe_buy = fundamental_twice - 2 * ask >= 2 * s.snipe_threshold_ticks;
        let snipe_sell = 2 * bid - fundamental_twice >= 2 * s.snipe_threshold_ticks;
        let rates = [
            if self.stressed {
                s.stressed_to_calm
            } else {
                s.calm_to_stressed
            },
            s.add_rate[r],
            s.add_rate[r],
            s.cancel_per_lot[r] * external as f64,
            s.noise_rate[r],
            s.noise_rate[r],
            s.jump_rate[r],
            if snipe_buy { s.snipe_rate } else { 0.0 },
            if snipe_sell { s.snipe_rate } else { 0.0 },
        ];
        let total: f64 = rates.iter().sum();
        let t = venue.time.seconds() + self.rng.exponential(total)?;
        let time = SimTime::from_seconds(t)?.max(venue.time);
        if time >= end {
            // Memoryless: the next call redraws from the state at `end`.
            venue.advance(end)?;
            return Ok(None);
        }
        let event = match self.rng.categorical(&rates)? {
            0 => {
                self.stressed = !self.stressed;
                self.regime_switches += 1;
                Exogenous::Internal
            }
            1 => Exogenous::Limit {
                side: Side::Bid,
                price: self.passive_price(Side::Bid, bid, ask),
                quantity: lots(&mut self.rng, 0.35),
            },
            2 => Exogenous::Limit {
                side: Side::Ask,
                price: self.passive_price(Side::Ask, bid, ask),
                quantity: lots(&mut self.rng, 0.35),
            },
            3 => {
                // One external lot, uniform over all resting external lots.
                let mut u =
                    ((self.rng.uniform() * external as f64).floor() as i64).min(external - 1);
                let mut target = None;
                'find: for side in [Side::Bid, Side::Ask] {
                    for (price, _, ext) in venue.book.levels(side) {
                        if u < ext {
                            target = Some((side, price));
                            break 'find;
                        }
                        u -= ext;
                    }
                }
                let (side, price) = target.ok_or("no external lot to cancel")?;
                Exogenous::Remove {
                    side,
                    price,
                    quantity: 1,
                }
            }
            4 => Exogenous::Market {
                side: Side::Bid,
                quantity: lots(&mut self.rng, 0.4),
            },
            5 => Exogenous::Market {
                side: Side::Ask,
                quantity: lots(&mut self.rng, 0.4),
            },
            6 => {
                let up = self.rng.uniform() < s.up_probability;
                let delta = if up { s.jump_ticks } else { -s.jump_ticks };
                // Mark follows the fundamental; the reference is published
                // with it (applied together, mark first).
                venue.apply(time, Exogenous::Mark { delta }, &mut self.rng)?;
                Exogenous::Reference { delta }
            }
            7 => Exogenous::Market {
                side: Side::Bid,
                quantity: venue.book.depth(Side::Ask, ask),
            },
            8 => Exogenous::Market {
                side: Side::Ask,
                quantity: venue.book.depth(Side::Bid, bid),
            },
            _ => return Err("unknown adversarial component".into()),
        };
        venue.apply(time, event, &mut self.rng).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::venue::VenueConfig;

    fn venue() -> Venue {
        Venue::new(&VenueConfig {
            reference: 100_000,
            best_bid: 99_999,
            best_ask: 100_001,
            levels: 6,
            lots_per_level: 20,
            window: 12,
            cancel_law: crate::book::CancelLaw::Uniform,
        })
        .unwrap()
    }

    #[test]
    fn runs_a_full_horizon_with_bounded_depth_and_regime_switches() {
        let mut g = Adversarial::new(&AdversarialSpec::default(), 2).unwrap();
        let mut v = venue();
        let mut depth = Vec::new();
        for s in 1..=120u64 {
            let end = SimTime(s * crate::NANOS_PER_SECOND);
            while g.step(&mut v, end).unwrap().is_some() {}
            depth.push(v.side_depth(Side::Bid).unwrap() + v.side_depth(Side::Ask).unwrap());
        }
        assert_eq!(v.time.0, 120 * crate::NANOS_PER_SECOND);
        assert!(g.regime_switches >= 2, "{}", g.regime_switches);
        assert!(*depth.iter().max().unwrap() < 3_000);
        assert!(*depth.iter().min().unwrap() > 5);
        v.book.check().unwrap();
    }

    /// Jumps leave the touch stale and snipers sweep it: after an upward
    /// jump the best ask is taken out before the book catches up.
    #[test]
    fn snipers_sweep_the_stale_side_after_a_jump() {
        let spec = AdversarialSpec {
            jump_rate: [1.0, 1.0],
            ..AdversarialSpec::default()
        };
        let mut g = Adversarial::new(&spec, 8).unwrap();
        let mut v = venue();
        let mut sweeps = 0;
        let end = SimTime(60 * crate::NANOS_PER_SECOND);
        while let Some(a) = g.step(&mut v, end).unwrap() {
            if let Exogenous::Market { quantity, .. } = a.event
                && quantity >= 10
            {
                sweeps += 1;
            }
        }
        assert!(sweeps > 10, "{sweeps}");
    }
}
