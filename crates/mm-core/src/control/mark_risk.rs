//! Official Mark evidence for margin, Funding, and Mark diagnostics.
//!
//! The operating exposure is integrated against BBO midpoint changes in
//! `reward`. Mark variation supplies no proxy for that exposure.
use super::interval::Interval;
use super::model::{Watermark, is_sha256};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Value the full support of one venue millisecond when fill order is
/// known within the private stream and the relative order of BBO jumps and
/// fills is unidentified. The quote variation is per squared quantity atom.
pub fn economic_batch_risk(
    variation: Interval,
    position: &mut i64,
    fills: impl IntoIterator<Item = i64>,
) -> Result<Interval> {
    variation.validate()?;
    if variation.lower < 0.0 {
        return Err("negative economic quote variation".into());
    }
    let mut inventory = *position;
    let mut minimum = inventory.unsigned_abs();
    let mut maximum = minimum;
    for fill in fills {
        inventory = inventory.checked_add(fill).ok_or("batch position overflow")?;
        minimum = minimum.min(inventory.unsigned_abs());
        maximum = maximum.max(inventory.unsigned_abs());
    }
    // All jumps have nonnegative weights. Placing every jump at the same
    // reachable fill prefix attains either extreme without changing order
    // within the quote stream or within the fill stream.
    let exposure = Interval::from_integer(i128::from(minimum))
        .hull(Interval::from_integer(i128::from(maximum)));
    let risk = variation.mul(exposure.square()?)?.max(Interval::point(0.0));
    *position = inventory;
    Ok(risk)
}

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

/// A consecutive, source-qualified Official Mark receipt pair. Retained
/// pairs are empirical evidence for the joint increment and interarrival
/// law. Their extent does not certify future coverage or omitted tails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkReceiptPair {
    pub sequences: [u64; 2],
    pub receive_ns: [u64; 2],
    /// Native Mark prices in units of 10^-MARK_EXACT_SCALE price atoms.
    pub exact_atoms: [i128; 2],
    /// Intercept, primary and reference features, log(1 + bid/ask trade rates).
    pub opening_coordinates: [f64; 5],
    /// The economic BBO (price atoms) current at the closing receipt: the
    /// Mark's basis to the BBO mid there, 2M − (bid + ask), anchors the
    /// forward Mark law of the joint generator. None where no economic
    /// BBO was current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_bbo_atoms: Option<[i64; 2]>,
}

impl MarkReceiptPair {
    pub const CAPACITY: usize = 256;

    pub fn validate_history(pairs: &[Self], through: u64, latest_ns: u64) -> Result<()> {
        if pairs.len() > Self::CAPACITY
            || pairs.iter().any(|pair| {
                let [before, after] = pair.sequences;
                before == 0 || before >= after || after > through
                    || pair.receive_ns[0] > pair.receive_ns[1]
                    || pair.receive_ns[1] > latest_ns
                    || pair.exact_atoms.iter().any(|&price| price <= 0)
                    || pair.opening_coordinates.iter().any(|coordinate| !coordinate.is_finite())
                    || pair.closing_bbo_atoms.is_some_and(|[bid, ask]| bid <= 0 || ask <= bid)
            })
            || pairs.windows(2).any(|window| {
                let (before, after) = (&window[0], &window[1]);
                before.sequences[1] > after.sequences[0]
                    || before.receive_ns[1] > after.receive_ns[0]
                    || (before.sequences[1] == after.sequences[0]
                        && (before.receive_ns[1] != after.receive_ns[0]
                            || before.exact_atoms[1] != after.exact_atoms[0]))
            })
        {
            return Err("invalid Official Mark receipt pair history".into());
        }
        Ok(())
    }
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
    /// Bounded observed sample at this exact publication cut.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipt_pairs: Vec<MarkReceiptPair>,
    /// Exact canonical depth changes observed on the public stream. These
    /// constrain support and event ordering; they do not identify a future
    /// transition probability or allocate a depth decrease to FIFO service.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depth_transitions: Vec<crate::joint::response::DepthTransition>,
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
        MarkReceiptPair::validate_history(&self.receipt_pairs, self.through.sequence, self.valid_from_ns)?;
        crate::joint::response::DepthTransition::validate_history(
            &self.depth_transitions, self.through.sequence, self.valid_from_ns, self.tick_atoms,
        )?;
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


}
