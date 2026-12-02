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
    /// Expected Official Mark change per second: the sample drift of the
    /// covered increments with its distribution-free (Chebyshev) interval at
    /// the statistical confidence. Absent: no drift evidence, and a review's
    /// expected change is bounded by its second moment alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_ticks_per_second: Option<Interval>,
    /// Expected Official Mark change (ticks) after a public aggressive trade,
    /// [aggressor sell, aggressor buy][markout horizon of
    /// `learning::MARKOUT_HORIZONS_S`], with its sampling interval. A resting
    /// order of side s fills on trades of aggressor −s: this is the
    /// fill-conditioned price move of that fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_markout_ticks: Option<[[Interval; 4]; 2]>,
    /// The sample drift itself, the center of `drift_ticks_per_second`
    /// (#407 K4 point reward). None without drift evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_point_ticks_per_second: Option<f64>,
    /// The sample means of `fill_markout_ticks`, same layout (#407 K4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_markout_point_ticks: Option<[[f64; 4]; 2]>,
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
        self.variation.validate()
    }
}

impl MarkVariation {
    pub const ZERO: Self = Self {
        clock: MarkClock::Continuous { ticks_squared_per_second: Interval { lower: 0.0, upper: 0.0 } },
        uncovered_mass: Interval { lower: 0.0, upper: 0.0 },
        uncovered_review_ticks_squared: None,
        drift_ticks_per_second: None,
        fill_markout_ticks: None,
        drift_point_ticks_per_second: None,
        fill_markout_point_ticks: None,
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
        if let Some(drift) = self.drift_ticks_per_second {
            drift.validate()?;
        }
        if let Some(markouts) = self.fill_markout_ticks {
            for markout in markouts.iter().flatten() {
                markout.validate()?;
            }
        }
        if self.drift_point_ticks_per_second.is_some_and(|point| !self.drift_ticks_per_second
            .is_some_and(|drift| drift.lower <= point && point <= drift.upper))
        {
            return Err("Official Mark point drift outside its interval".into());
        }
        if let Some(points) = self.fill_markout_point_ticks {
            let Some(markouts) = self.fill_markout_ticks else {
                return Err("Official Mark point markouts lack their intervals".into());
            };
            if points.iter().flatten().zip(markouts.iter().flatten())
                .any(|(point, markout)| !(markout.lower <= *point && *point <= markout.upper))
            {
                return Err("Official Mark point markout outside its interval".into());
            }
        }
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

    /// The expected Mark change from a fill of a resting order of `side`
    /// to its marking `elapsed` seconds later: the trade markout at the
    /// shortest horizon covering `elapsed` (the longest one beyond it).
    pub(crate) fn fill_markout(self, side: i8, elapsed: Interval) -> Option<Interval> {
        let markouts = self.fill_markout_ticks?;
        let horizons = crate::learning::MARKOUT_HORIZONS_S;
        let index = horizons.iter().position(|&seconds| seconds as f64 >= elapsed.upper)
            .unwrap_or(horizons.len() - 1);
        Some(markouts[usize::from(side < 0)][index])
    }

    /// Point expected Official Mark change (ticks) over a review row of
    /// conditional mean length `elapsed` seconds (#407 K4). A row that ends
    /// at a public aggressive trade of `aggressor` takes the trade markout of
    /// the resting side it fills, at the shortest horizon covering `elapsed`,
    /// exactly as `fill_markout` and the resting valuation mark a fill; any
    /// other row takes the sample drift over `elapsed`. None (Unknown)
    /// without that evidence.
    pub(crate) fn point_change(self, aggressor: Option<i8>, elapsed: f64) -> Option<f64> {
        if !(elapsed.is_finite() && elapsed >= 0.0) {
            return None;
        }
        match aggressor {
            Some(aggressor) => {
                let points = self.fill_markout_point_ticks?;
                let horizons = crate::learning::MARKOUT_HORIZONS_S;
                let index = horizons.iter().position(|&seconds| seconds as f64 >= elapsed)
                    .unwrap_or(horizons.len() - 1);
                // A resting order of side −aggressor fills on this trade.
                Some(points[usize::from(-aggressor < 0)][index])
            }
            None => self.drift_point_ticks_per_second.map(|drift| drift * elapsed),
        }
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
