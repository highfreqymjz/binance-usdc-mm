//! Official Mark variation used to value a stopped review.
use super::interval::Interval;
use super::model::{Watermark, is_sha256};
use super::reward::conditional_interval_mixture;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Covered-path variation bounds conditional on each supported review branch,
/// including its stopping event and any private command result used to score it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MarkClock {
    /// Local renewal-reward proxy evaluated at the committed market state.
    /// Bounds here enclose the numerical evaluation of the fitted rate.
    LocalRenewalEstimate { ticks_squared_per_second: Interval },
    /// The conditional accumulated second-moment density is bounded per second.
    Continuous { ticks_squared_per_second: Interval },
    /// Bound the count in every half-open window of this width, including
    /// multiple receipts at the same clock. Bound each atom conditional on
    /// the review branch and clock, including whether that receipt occurs.
    Discrete {
        window_ns: u64,
        maximum_updates_per_window: u64,
        conditional_ticks_squared_per_update: Interval,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkVariation {
    pub clock: MarkClock,
    /// Uncovered probability conditional on each supported review branch.
    pub uncovered_mass: Interval,
    /// Conditional second moment accumulated on the omitted path, bounding
    /// every review prefix through the horizon of the evidence.
    pub uncovered_review_ticks_squared: Option<Interval>,
}

/// Qualification of the Mark variation law over all relevant review
/// branches through the operating end, from a committed observation cut.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialMarkRiskEvidence {
    pub through: Watermark,
    pub conditional_law_sha256: String,
    pub future_domain_evidence_sha256: String,
    pub market_parameters_sha256: String,
    pub tick_atoms: i64,
    pub valid_from_ns: u64,
    pub operating_end_ns: u64,
    pub variation: MarkVariation,
    /// Conditional price response of the market law at this cut's learned
    /// event marks (#407 K1). It applies to valuation only when
    /// `price_response_unavailable` is None; a response its prospective
    /// score rejects is still carried, so the intervals that follow keep
    /// scoring it and the rejection can end.
    #[serde(deserialize_with = "Option::deserialize")]
    pub price_response: Option<crate::joint::response::PriceResponse>,
    /// Why no response applies at this cut (a channel without an observed
    /// attributed price change, an operator that could not be built, a
    /// forecast its own prospective score rejects).
    #[serde(deserialize_with = "Option::deserialize")]
    pub price_response_unavailable: Option<String>,
}

impl OfficialMarkRiskEvidence {
    pub(crate) fn validate(&self, market_sha256: &str, valid_from_ns: u64, operating_end_ns: u64) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.conditional_law_sha256) || !is_sha256(&self.future_domain_evidence_sha256)
            || self.market_parameters_sha256 != market_sha256 || self.operating_end_ns != operating_end_ns || self.tick_atoms <= 0
            || self.valid_from_ns > valid_from_ns || self.valid_from_ns >= self.operating_end_ns
        {
            return Err("Unknown: Official Mark law lacks evidence for this market or operating horizon".into());
        }
        if self.price_response.is_none() && self.price_response_unavailable.is_none() {
            return Err("Official Mark evidence must carry a price response or the reason it has none".into());
        }
        if let Some(response) = &self.price_response {
            response.validate()?;
            if response.market_parameters_sha256 != market_sha256
                || response.maximum_seconds < self.operating_end_ns.saturating_sub(self.valid_from_ns) as f64 / 1e9
            {
                // Every review of the continuation ends by its operating end.
                return Err("Unknown: conditional price response does not cover this market or operating horizon".into());
            }
        }
        self.variation.validate()
    }
}

impl MarkVariation {
    pub const ZERO: Self = Self {
        clock: MarkClock::Continuous { ticks_squared_per_second: Interval { lower: 0.0, upper: 0.0 } },
        uncovered_mass: Interval { lower: 0.0, upper: 0.0 },
        uncovered_review_ticks_squared: None,
    };

    pub fn validate(self) -> Result<()> {
        let clock_bound = match self.clock {
            MarkClock::LocalRenewalEstimate { ticks_squared_per_second } => {
                if self.uncovered_mass != (Interval { lower: 0.0, upper: 1.0 })
                    || self.uncovered_review_ticks_squared.is_some()
                {
                    return Err("local Official Mark estimate cannot assert stopped-path coverage".into());
                }
                ticks_squared_per_second
            }
            MarkClock::Continuous { ticks_squared_per_second } => ticks_squared_per_second,
            MarkClock::Discrete { window_ns, maximum_updates_per_window, conditional_ticks_squared_per_update } => {
                if window_ns == 0 || maximum_updates_per_window == 0 {
                    return Err("Unknown: Official Mark discrete clock lacks a positive receipt window and capacity".into());
                }
                conditional_ticks_squared_per_update
            }
        };
        clock_bound.validate()?;
        if self.uncovered_mass.probability()? != self.uncovered_mass {
            return Err("Official Mark uncovered probability is outside [0, 1]".into());
        }
        if let Some(omitted) = self.uncovered_review_ticks_squared {
            omitted.validate()?;
            if omitted.lower != 0.0 {
                return Err("Official Mark omitted prefix enclosure must include zero".into());
            }
        } else if self.uncovered_mass.upper > 0.0
            && !matches!(self.clock, MarkClock::LocalRenewalEstimate { .. })
        {
            return Err("Unknown: Official Mark lacks an omitted-path second moment bound".into());
        }
        if clock_bound.lower < 0.0 {
            return Err("negative Official Mark second moment bound".into());
        }
        Ok(())
    }

    /// Point accumulated Mark variance (ticks²) over `elapsed` seconds
    /// (#407 K4 path risk). Only the local renewal estimate is a fitted point
    /// rate (its interval encloses the numerical evaluation); the other
    /// clocks bound the variance and leave its point Unknown.
    pub(crate) fn point_variance(self, elapsed: f64) -> Option<f64> {
        match self.clock {
            MarkClock::LocalRenewalEstimate { ticks_squared_per_second }
                if elapsed.is_finite() && elapsed >= 0.0 =>
                Some(ticks_squared_per_second.midpoint().max(0.0) * elapsed),
            _ => None,
        }
    }

    pub(crate) fn for_review(self, elapsed_seconds: Interval) -> Result<Interval> {
        elapsed_seconds.validate()?;
        if elapsed_seconds.lower < 0.0 {
            return Err("negative Official Mark review duration".into());
        }
        let covered = match self.clock {
            MarkClock::LocalRenewalEstimate { ticks_squared_per_second } => {
                return Ok(ticks_squared_per_second.mul(elapsed_seconds)?.max(Interval::point(0.0)));
            }
            MarkClock::Continuous { ticks_squared_per_second } =>
                ticks_squared_per_second.mul(elapsed_seconds)?,
            MarkClock::Discrete { window_ns, maximum_updates_per_window, conditional_ticks_squared_per_update } => {
                let width = Interval::from_integer(i128::from(window_ns));
                let full_windows = elapsed_seconds.scale(1e9)?.div_positive(width)?.upper.floor();
                // Include the right endpoint of the review even when its
                // duration is an exact multiple of the half-open window.
                let count = Interval::point(full_windows).add(Interval::point(1.0))?
                    .mul(Interval::from_integer(i128::from(maximum_updates_per_window)))?;
                Interval::new(0.0, count.mul(conditional_ticks_squared_per_update)?.upper)?
            }
        };
        if self.uncovered_mass.upper == 0.0 {
            return Ok(covered.max(Interval::point(0.0)));
        }
        let covered_mass = Interval::point(1.0).sub(self.uncovered_mass)?.probability()?;
        let omitted = self.uncovered_review_ticks_squared.unwrap_or(Interval::point(0.0));
        Ok(conditional_interval_mixture(&[
            (covered_mass, covered),
            (self.uncovered_mass, omitted),
        ])?.max(Interval::point(0.0)))
    }
}
