use crate::Result;
use serde::{Deserialize, Serialize};

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskMandate {
    pub capital_product_atoms: i128,
    pub protected_product_atoms: i128,
    pub maximum_loss_product_atoms: i128,
    pub max_absolute_quantity_atoms: i64,
    pub experiment_loss_product_atoms: i128,
    pub provenance: String,
    /// Final design §4.3: what the user must state explicitly before any
    /// new risk (explicit null: no new risk, protection stays available). The
    /// absolute authorization end T (ns).
    #[serde(deserialize_with = "required_nullable")]
    pub expires_ns: Option<u64>,
    /// Which sides may be quoted (one-sided, two-sided, or neither).
    #[serde(deserialize_with = "required_nullable")]
    pub quote_sides: Option<QuoteSides>,
    /// Gross reachable quantity: |position| plus every remaining live,
    /// pending or unknown order on both sides (`max_absolute_quantity_atoms`
    /// bounds the net reachable position).
    #[serde(deserialize_with = "required_nullable")]
    pub max_gross_quantity_atoms: Option<i64>,
    /// Longest a nonzero position may be held before new risk stops (only
    /// protective cancels/reduces then).
    #[serde(deserialize_with = "required_nullable")]
    pub max_holding_ns: Option<u64>,
    /// Directional exposure-time budget: Σ |position| (quantity atoms) × ns
    /// over the authorization; used up, no new risk (§3.1 r, §4.3).
    #[serde(deserialize_with = "required_nullable")]
    pub max_exposure_atom_ns: Option<u128>,
    /// Identity of the approved terminal/exit policy g (what happens at T).
    #[serde(deserialize_with = "required_nullable")]
    pub exit_policy: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSides {
    pub bid: bool,
    pub ask: bool,
}
impl RiskMandate {
    pub fn validate(&self) -> Result<()> {
        if self.provenance.is_empty()
            || self.capital_product_atoms <= 0
            || self.protected_product_atoms < 0
            || self.maximum_loss_product_atoms <= 0
            || self.max_absolute_quantity_atoms <= 0
            || self.experiment_loss_product_atoms < 0
            || self.protected_product_atoms > self.capital_product_atoms
            || self.maximum_loss_product_atoms
                > self.capital_product_atoms - self.protected_product_atoms
            || self.experiment_loss_product_atoms > self.maximum_loss_product_atoms
            || self.expires_ns == Some(0)
            || self
                .max_gross_quantity_atoms
                .is_some_and(|g| g < self.max_absolute_quantity_atoms)
            || self.max_holding_ns == Some(0)
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        Ok(())
    }
    /// The mandate states everything new risk needs (§4.3): T, quoted
    /// sides, gross and holding limits and the exit policy g.
    pub fn complete(&self) -> Result<()> {
        self.validate()?;
        if self.expires_ns.is_none()
            || self.quote_sides.is_none_or(|s| !s.bid && !s.ask)
            || self.max_gross_quantity_atoms.is_none()
            || self.max_holding_ns.is_none()
            || self.max_exposure_atom_ns.is_none()
            || self.exit_policy.is_none()
        {
            return Err(
                "risk mandate incomplete (T, quoted sides, gross and holding limits, exit policy g): no new risk"
                    .into(),
            );
        }
        Ok(())
    }
    /// Whether the mandate lets `side` (positive: bids) be quoted.
    pub fn allows_side(&self, side: i64) -> bool {
        self.quote_sides
            .is_some_and(|s| if side > 0 { s.bid } else { s.ask })
    }
    pub fn exposure(&self, lo: i64, hi: i64) -> Result<()> {
        self.validate()?;
        if lo > hi
            || i128::from(lo).abs() > i128::from(self.max_absolute_quantity_atoms)
            || i128::from(hi).abs() > i128::from(self.max_absolute_quantity_atoms)
        {
            return Err("reachable exposure exceeds mandate".into());
        }
        Ok(())
    }
}
#[cfg(test)]
mod mandate_schema_tests {
    use super::RiskMandate;

    fn explicit_unapproved() -> serde_json::Value {
        let config: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        config["core"]["mandate"].clone()
    }

    #[test]
    fn every_mandate_field_is_required_even_when_its_value_is_nullable() {
        let original = explicit_unapproved();
        for key in original.as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<RiskMandate>(missing).is_err(),
                "accepted missing {key}"
            );
        }
        let mut unknown = original;
        unknown["implicit_approval"] = true.into();
        assert!(serde_json::from_value::<RiskMandate>(unknown).is_err());
    }

    #[test]
    fn explicit_null_round_trip_cannot_authorize_risk() {
        let original = explicit_unapproved();
        let mandate: RiskMandate = serde_json::from_value(original.clone()).unwrap();
        mandate.validate().unwrap();
        assert!(mandate.complete().is_err());
        assert!(!mandate.allows_side(1) && !mandate.allows_side(-1));
        assert_eq!(serde_json::to_value(&mandate).unwrap(), original);
        for key in [
            "capital_product_atoms",
            "protected_product_atoms",
            "maximum_loss_product_atoms",
            "max_absolute_quantity_atoms",
            "experiment_loss_product_atoms",
            "provenance",
        ] {
            let mut invalid = original.clone();
            invalid[key] = serde_json::Value::Null;
            assert!(
                serde_json::from_value::<RiskMandate>(invalid).is_err(),
                "accepted null {key}"
            );
        }
    }
}

/// Weighted empirical ES; alpha is a risk preference, not a learned threshold.
pub fn expected_shortfall(losses: &[(f64, f64)], alpha: f64) -> Result<f64> {
    if losses.is_empty()
        || !alpha.is_finite()
        || !(0.0..1.0).contains(&alpha)
        || losses
            .iter()
            .any(|(l, w)| !l.is_finite() || !w.is_finite() || *w < 0.)
    {
        return Err("invalid tail distribution".into());
    }
    let sum: f64 = losses.iter().map(|x| x.1).sum();
    if !sum.is_finite() || sum <= 0. {
        return Err("zero/invalid mass".into());
    }
    let mut xs = losses.to_vec();
    xs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut left = 1. - alpha;
    let mut tail = 0.;
    for (l, w) in xs {
        let take = (w / sum).min(left);
        tail += take * l;
        left -= take;
        if left <= 0. {
            break;
        }
    }
    let es = tail / (1. - alpha);
    if !es.is_finite() {
        return Err("tail overflow".into());
    }
    Ok(es)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bracket {
    pub floor: i128,
    pub cap: i128,
    pub rate_numerator: i128,
    pub rate_denominator: i128,
    pub cumulative: i128,
}
/// Inputs already include account-specific notional scaling. Round required margin upward.
pub fn maintenance(notional: i128, brackets: &[Bracket]) -> Result<i128> {
    if notional < 0 || brackets.is_empty() {
        return Err("invalid margin inputs".into());
    }
    let mut last = 0;
    for b in brackets {
        if b.floor != last
            || b.cap <= b.floor
            || b.rate_numerator < 0
            || b.rate_denominator <= 0
            || b.cumulative < 0
        {
            return Err("invalid margin schedule".into());
        }
        last = b.cap;
    }
    if notional == 0 {
        return Ok(0);
    }
    let b = brackets
        .iter()
        .find(|b| notional >= b.floor && notional < b.cap)
        .ok_or("unsupported margin bracket")?;
    let product = notional
        .checked_mul(b.rate_numerator)
        .ok_or("margin overflow")?;
    let raw = product / b.rate_denominator + i128::from(product % b.rate_denominator != 0);
    raw.checked_sub(b.cumulative)
        .filter(|x| *x >= 0)
        .ok_or("invalid maintenance amount".into())
}
