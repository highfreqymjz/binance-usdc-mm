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
    /// units of 10^-MARK_EXACT_SCALE atoms, quantized up to whole atoms
    /// (`quantized_basis`); None without a BBO.
    pub fn basis(&self) -> Result<Option<i128>> {
        let Some([bid, ask]) = self.closing_bbo_atoms else { return Ok(None) };
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mid = (i128::from(bid) + i128::from(ask)).checked_mul(scale).ok_or("Official Mark basis overflow")?;
        self.exact_atoms[1].checked_mul(2).and_then(|mark| mark.checked_sub(mid))
            .ok_or_else(|| "Official Mark basis overflow".into())
            .and_then(quantized_basis).map(Some)
    }

    /// The pair's duration, seconds.
    pub fn seconds(&self) -> f64 {
        self.receive_ns[1].saturating_sub(self.receive_ns[0]) as f64 / 1e9
    }
}

/// A doubled basis b = 2M − (bid + ask) (10^-MARK_EXACT_SCALE atoms)
/// rounded up to whole price atoms: ⌈b/s⌉·s, s = 10^MARK_EXACT_SCALE. At any
/// BBO the Mark it gives, (bid + ask + b/s)/2 atoms, is the Mark's ceiling
/// to half atoms, and the true Mark lies in the half atom below it. Every
/// whole-atom boundary is a half-atom point, so the margin's Mark — the
/// exact Mark rounded up to whole atoms (`kernel::generator`) — is the
/// same bit for bit, and so is the generator's basis feature, read at half
/// atoms. Funding, which reads the exact Mark, carries the half atom in
/// its reward enclosure (`release::funding_jump`). No transition that
/// moves fills reads the Mark (`joint_fill`: an Official Mark change
/// leaves the orders as they are); a policy acting on margin would have to
/// re-examine this. The distinct bases are then the whole-atom values the
/// basis takes, whatever the number of pairs or the forgetting rate.
pub fn quantized_basis(basis: i128) -> Result<i128> {
    let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
    let up = basis.div_euclid(scale) + i128::from(basis.rem_euclid(scale) != 0);
    up.checked_mul(scale).ok_or_else(|| "Official Mark basis overflow".into())
}

/// The Mark update law's sufficient statistics (`kernel::market_events::
/// MarkUpdateLaw`), each pair weighted exp(−η·age) at the published
/// forgetting rate η: the weight of the pairs, their weighted duration, the
/// weight of each closing basis 2M − (bid + ask) (10^-MARK_EXACT_SCALE
/// atoms) quantized up to whole atoms (`quantized_basis`), and the weight of
/// pairs that closed without an economic BBO. A basis whose weight falls
/// below the rounding of the pairs' weight leaves. Its size is the number
/// of whole-atom bases seen within the retained weight: the basis range in
/// atoms, not the number of pairs.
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
}

impl MarkUpdateStatistics {
    pub fn validate(&self, through: u64) -> Result<()> {
        let finite = |value: f64| value.is_finite() && value >= 0.0;
        let based: f64 = self.bases.iter().map(|(_, weight)| weight).sum();
        if !(finite(self.weight) && self.weight > 0.0 && finite(self.seconds) && finite(self.without_basis)
            && finite(self.forgetting_per_second))
            || self.bases.iter().any(|(_, weight)| !(weight.is_finite() && *weight > 0.0))
            || self.bases.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || self.bases.iter().any(|(basis, _)| basis.rem_euclid(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE))) != 0)
            || based + self.without_basis > self.weight * (1.0 + 64.0 * f64::EPSILON * (self.bases.len() as f64 + 2.0))
            || self.through_sequence == 0 || self.through_sequence > through
        {
            return Err("invalid Official Mark update statistics".into());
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
