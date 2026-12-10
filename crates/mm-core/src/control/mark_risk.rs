//! Official Mark evidence for margin, Funding and the forward Mark law of the
//! joint generator (receipt pairs, price response).
//!
//! The operating exposure is integrated against BBO midpoint changes in
//! `reward` (final design §2: R_X only). No Mark variation is priced or
//! carried: Mark moves enter wealth only through accounting, margin and
//! Funding.
use super::model::{Watermark, is_sha256};
use crate::Result;
use serde::{Deserialize, Serialize};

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

    /// The weight of each of `pairs` at forgetting rate `per_second`:
    /// exp(−η·age), the age counted from the latest closing receipt.
    pub fn weights(pairs: &[Self], per_second: f64) -> Vec<f64> {
        let latest = pairs.iter().map(|pair| pair.receive_ns[1]).max().unwrap_or(0);
        pairs.iter().map(|pair| (-per_second * latest.saturating_sub(pair.receive_ns[1]) as f64 / 1e9).exp()).collect()
    }

    pub fn validate_history(pairs: &[Self], through: u64, latest_ns: u64) -> Result<()> {
        if pairs.iter().any(|pair| {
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
    /// Bounded observed sample at this exact publication cut.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipt_pairs: Vec<MarkReceiptPair>,
    /// The forgetting rate η (1/s) the pairs are weighted at, exp(−η·age)
    /// from the latest closing receipt (`MarkReceiptPair::weights`): learned
    /// by the Learner from the forward log score of the Mark update law on
    /// each new pair (`learning::ForgettingRate`), never a fixed window.
    pub receipt_forgetting_per_second: f64,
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
        if !(self.receipt_forgetting_per_second.is_finite() && self.receipt_forgetting_per_second >= 0.0) {
            return Err("Official Mark receipt forgetting rate is not a rate".into());
        }
        MarkReceiptPair::validate_history(&self.receipt_pairs, self.through.sequence, self.valid_from_ns)?;
        crate::joint::response::DepthTransition::validate_history(
            &self.depth_transitions, self.through.sequence, self.valid_from_ns, self.tick_atoms,
        )
    }
}
