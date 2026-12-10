//! Official Mark evidence for margin, Funding and the forward Mark law of the
//! joint generator (the discounted receipt statistics, price response).
//!
//! The operating exposure is integrated against BBO midpoint changes in
//! `reward` (final design §2: R_X only). No Mark variation is priced or
//! carried: Mark moves enter wealth only through accounting, margin and
//! Funding.
use super::model::{Watermark, is_sha256};
use crate::Result;
use serde::{Deserialize, Serialize};

/// The Official-Mark conditioning coordinates: the market law's features
/// (the intercept and `MARKET_COVARIATES`) and the two aggressor rates.
pub const MARK_COORDINATES: usize = crate::control::model::MARKET_COVARIATES + 3;

/// A consecutive, source-qualified Official Mark receipt pair: one
/// observation of the Mark update clock and of the closing basis. The
/// Learner takes it into the discounted statistics it publishes
/// (`MarkUpdateStatistics`); the pairs themselves are not published.

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkReceiptPair {
    pub sequences: [u64; 2],
    pub receive_ns: [u64; 2],
    /// Native Mark prices in units of 10^-MARK_EXACT_SCALE price atoms.
    pub exact_atoms: [i128; 2],
    /// The economic BBO (price atoms) current at the closing receipt: the
    /// Mark's basis to the BBO mid there, 2M − (bid + ask), anchors the
    /// forward Mark law of the joint generator. None where no economic
    /// BBO was current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_bbo_atoms: Option<[i64; 2]>,
}

impl MarkReceiptPair {
    /// The closing Mark's basis to the BBO mid there, 2M − (bid + ask), in
    /// units of 10^-MARK_EXACT_SCALE atoms; None without a BBO.
    pub fn basis(&self) -> Result<Option<i128>> {
        let Some([bid, ask]) = self.closing_bbo_atoms else { return Ok(None) };
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mid = (i128::from(bid) + i128::from(ask)).checked_mul(scale).ok_or("Official Mark basis overflow")?;
        self.exact_atoms[1].checked_mul(2).and_then(|mark| mark.checked_sub(mid))
            .map(Some).ok_or_else(|| "Official Mark basis overflow".into())
    }

    /// The pair's duration, seconds.
    pub fn seconds(&self) -> f64 {
        self.receive_ns[1].saturating_sub(self.receive_ns[0]) as f64 / 1e9
    }
}

/// The Mark update law's sufficient statistics (`kernel::market_events::
/// MarkUpdateLaw`), each pair weighted exp(−η·age) at the published
/// forgetting rate η: the weight of the pairs, their weighted duration, the
/// weight of each closing basis 2M − (bid + ask) (10^-MARK_EXACT_SCALE
/// atoms), and the weight of pairs that closed without an economic BBO. A
/// basis whose weight falls below the rounding of the pairs' weight leaves.
/// The published copy is truncated at `tolerance` (`truncated`): the
/// lightest bases leave while their weight stays within that share of the
/// based weight, and their weight is published as `omitted`, a known,
/// bounded truncation the joint generator carries as the Mark event's
/// omitted probability into the value's span error
/// (`kernel::generator::PredictedEvent::omitted`). The Learner keeps every
/// basis for its scoring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkUpdateStatistics {
    pub weight: f64,
    pub seconds: f64,
    pub bases: Vec<(i128, f64)>,
    pub without_basis: f64,
    /// η (1/s) the weights are discounted at, learned by the Learner from
    /// the forward log score of the law on each new pair
    /// (`learning::ForgettingRate`).
    pub forgetting_per_second: f64,
    /// The record of the latest pair taken.
    pub through_sequence: u64,
    /// Weight of the bases the publication left out (`truncated`).
    pub omitted: f64,
    /// δ the publication truncated at (`truncation_tolerance`): the
    /// omitted weight is at most δ of the based weight.
    pub tolerance: f64,
}

impl MarkUpdateStatistics {
    pub fn validate(&self, through: u64) -> Result<()> {
        let finite = |value: f64| value.is_finite() && value >= 0.0;
        let based: f64 = self.bases.iter().map(|(_, weight)| weight).sum::<f64>() + self.omitted;
        if !(finite(self.weight) && self.weight > 0.0 && finite(self.seconds) && finite(self.without_basis)
            && finite(self.forgetting_per_second) && finite(self.omitted) && (0.0..=1.0).contains(&self.tolerance)
            && self.omitted <= self.tolerance * based * (1.0 + 64.0 * f64::EPSILON * (self.bases.len() as f64 + 2.0)))
            || self.bases.iter().any(|(_, weight)| !(weight.is_finite() && *weight > 0.0))
            || self.bases.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || based + self.without_basis > self.weight * (1.0 + 64.0 * f64::EPSILON * (self.bases.len() as f64 + 2.0))
            || self.through_sequence == 0 || self.through_sequence > through
        {
            return Err("invalid Official Mark update statistics".into());
        }
        Ok(())
    }

    /// The publication at tolerance δ ∈ [0, 1]: the lightest bases (ties
    /// to the lower basis) leave while the omitted weight, earlier
    /// omissions included, stays within δ of the based weight; the
    /// heaviest basis always stays. Every kept basis then weighs more than
    /// any omitted one, so the kept count is at most the number of bases
    /// heavier than δ·(based weight)/(1 + omitted count) — with equal
    /// weights only ⌊δN⌋ can leave — and δ = 0 publishes them unchanged.
    pub fn truncated(mut self, tolerance: f64) -> Result<Self> {
        if !(0.0..=1.0).contains(&tolerance) || tolerance < self.tolerance {
            return Err("invalid Official Mark truncation tolerance".into());
        }
        self.tolerance = tolerance;
        if tolerance == 0.0 || self.bases.len() < 2 {
            return Ok(self);
        }
        let based = self.bases.iter().map(|(_, weight)| weight).sum::<f64>() + self.omitted;
        let allowed = tolerance * based;
        let mut order: Vec<usize> = (0..self.bases.len()).collect();
        order.sort_by(|&a, &b| self.bases[a].1.total_cmp(&self.bases[b].1).then(self.bases[a].0.cmp(&self.bases[b].0)));
        let mut leave = vec![false; self.bases.len()];
        for &index in &order[..order.len() - 1] {
            let weight = self.bases[index].1;
            if self.omitted + weight > allowed {
                break;
            }
            self.omitted += weight;
            leave[index] = true;
        }
        let mut position = 0;
        self.bases.retain(|_| {
            position += 1;
            !leave[position - 1]
        });
        Ok(self)
    }
}

/// δ of a Mark statistics publication (`MarkUpdateStatistics::truncated`):
/// the generator truncation is a numerical error of the same kind as the
/// value solve's Poisson tails and takes the same share of the release's
/// span budget (`publication::build`: ¼ of `budget`, one money unit per
/// lot and tick). Over `seconds` to the operating end, a Mark event at
/// `rate` with omitted probability δ moves the values by at most
/// rate·δ·seconds·span(V) and their span by twice that
/// (`value::truncation_span_error`), so δ = (budget/4)/(2·rate·seconds·span),
/// at most one (the heaviest basis always stays). Zero (no truncation) without a positive span, rate or time:
/// before the first release there is no span to weigh the bases against.
pub fn truncation_tolerance(budget: f64, rate: f64, seconds: f64, span: f64) -> f64 {
    let scale = 2.0 * rate * seconds * span;
    if !(budget.is_finite() && budget > 0.0 && scale.is_finite() && scale > 0.0) {
        return 0.0;
    }
    (budget / 4.0 / scale).min(1.0)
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
    /// The Mark update law's discounted statistics at this cut; None before
    /// the first receipt pair.
    #[serde(deserialize_with = "Option::deserialize")]
    pub mark_updates: Option<MarkUpdateStatistics>,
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
        if let Some(updates) = &self.mark_updates {
            updates.validate(self.through.sequence)?;
        }
        Ok(())
    }
}
