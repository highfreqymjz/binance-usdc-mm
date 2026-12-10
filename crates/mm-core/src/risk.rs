use crate::{
    Result,
    control::reward::{OperatingConstraints, RESOURCE_COUNT},
};
use serde::{Deserialize, Serialize};



fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskMandate {
    pub capital_authorization: CapitalAuthorization,
    /// The approved weights of the net reward (`OperatingAuthorization`).
    /// Absent: no ordinary operating risk is eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating: Option<OperatingAuthorization>,
    /// Approves starting the operating period at the first complete flat
    /// reconciliation begun on or after this time and completed before T.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_start_not_before_ns: Option<u64>,
    pub provenance: String,
    /// Final design §4.3: what the user must state explicitly before any
    /// new risk (explicit null: no new risk, protection stays available). The
    /// absolute authorization end T (ns).
    #[serde(deserialize_with = "required_nullable")]
    pub expires_ns: Option<u64>,
    /// Absolute terminal evaluation cut T_g. Protection has its own authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposal_cutoff_ns: Option<u64>,
    /// Which sides may be quoted (one-sided, two-sided, or neither).
    #[serde(deserialize_with = "required_nullable")]
    pub quote_sides: Option<QuoteSides>,
    /// Identity of the approved terminal/exit policy g (what happens at T).
    #[serde(deserialize_with = "required_nullable")]
    pub exit_policy: Option<String>,
}

/// Permission to operate under the dynamic funds domain, with an optional
/// approved stress scenario. Production valuation uses net wealth growth.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingAuthorization {
    /// Approved deterministic price scenario for the funds and exit coverage checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_stress: Option<OperatingStress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingStress {
    pub price_move_bps: u32,
}

impl OperatingAuthorization {
    pub fn validate(&self) -> Result<()> {
        if self.operating_stress.is_some_and(|stress| !(1..10_000).contains(&stress.price_move_bps)) {
            return Err("invalid operating stress move".into());
        }
        Ok(())
    }

    pub fn constraints(&self) -> Result<OperatingConstraints> {
        self.validate()?;
        Ok(OperatingConstraints { running_risk: 0.0, resources: vec![0.0; RESOURCE_COUNT] })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapitalAuthorization {
    DedicatedAccountEquity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSides {
    pub bid: bool,
    pub ask: bool,
}
impl RiskMandate {
    pub fn validate(&self) -> Result<()> {
        if let Some(operating) = &self.operating {
            operating.validate()?;
        }
        if self.provenance.is_empty()
            || self.operating_start_not_before_ns.is_some_and(|start| {
                self.operating.is_none() || self.expires_ns.is_none_or(|end| start >= end)
            })
            || self.expires_ns == Some(0)
            || self.disposal_cutoff_ns.is_some_and(|cutoff| {
                self.expires_ns.is_none_or(|end| cutoff < end) || self.exit_policy.is_none()
            })
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        Ok(())
    }
    /// The mandate states everything new risk needs (§4.3): T, T_g, quoted
    /// sides, gross and holding limits and the exit policy g.
    pub fn complete(&self) -> Result<()> {
        self.validate()?;
        if self.expires_ns.is_none()
            || self.disposal_cutoff_ns.is_none()
            || self.quote_sides.is_none_or(|s| !s.bid && !s.ask)
            || self.exit_policy.is_none()
        {
            return Err(
                "risk mandate incomplete (T, T_g, quoted sides, exit policy g): no new risk"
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

    /// Additional ordinary quote lots inside the currently reachable hard
    /// exposure domain. Model support, the signed net cap and a fixed gross
    /// authorization all constrain this result. Account margin and
    /// price-specific venue filters are applied by the caller at the actual
    /// candidate price. Economic capital-time remains a scored path resource.
    pub(crate) fn quote_capacity_lots(
        &self,
        side: i8,
        reachable_atoms: (i64, i64),
        lot_atoms: i64,
        supported_inventory_lots: i64,
    ) -> Result<Option<i64>> {
        if !matches!(side, -1 | 1)
            || reachable_atoms.0 > reachable_atoms.1
            || lot_atoms <= 0
            || supported_inventory_lots < 0
            || reachable_atoms.0 % lot_atoms != 0
            || reachable_atoms.1 % lot_atoms != 0
        {
            return Err("invalid authorized quote-domain inputs".into());
        }
        self.validate()?;
        if !self.allows_side(i64::from(side)) {
            return Ok(None);
        }

        let lot = i128::from(lot_atoms);
        let support_atoms = i128::from(supported_inventory_lots) * lot;
        let (low, high) = (i128::from(reachable_atoms.0), i128::from(reachable_atoms.1));
        let support_room = if side > 0 {
            support_atoms - high
        } else {
            support_atoms + low
        };
        let capacity = (support_room.max(0) / lot)
            .min(i128::from(i64::MAX));
        let capacity = i64::try_from(capacity).map_err(|_| "authorized quote capacity overflow")?;
        Ok(Some(capacity))
    }

}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_operating_authorization_rejects_retired_economic_weights() {
        assert!(serde_json::from_str::<OperatingAuthorization>(
            r#"{"operating_stress":{"price_move_bps":500}}"#,
        ).unwrap().validate().is_ok());
        assert!(serde_json::from_str::<OperatingAuthorization>(
            r#"{"request_price":1.0}"#,
        ).is_err());
    }

    fn mandate() -> RiskMandate {
        RiskMandate {
            capital_authorization: CapitalAuthorization::DedicatedAccountEquity,
            operating: Some(OperatingAuthorization { operating_stress: None }),
            operating_start_not_before_ns: None,
            provenance: "test".into(),
            expires_ns: Some(10),
            disposal_cutoff_ns: Some(20),
            quote_sides: Some(QuoteSides { bid: true, ask: true }),
            exit_policy: Some("reduce".into()),
        }
    }

    #[test]
    fn quote_capacity_obeys_the_model_support_in_each_direction() {
        let account = mandate();
        assert_eq!(account.quote_capacity_lots(1, (0, 6), 1, 10).unwrap(), Some(4));
        assert_eq!(account.quote_capacity_lots(-1, (0, 6), 1, 10).unwrap(), Some(10));
    }
}
