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
    /// Ordinary operating permission, including any authorized stress scenario.
    /// Absence disables new ordinary operating risk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating: Option<OperatingAuthorization>,
    pub provenance: String,
    /// Which sides may be quoted (one-sided, two-sided, or neither).
    #[serde(deserialize_with = "required_nullable")]
    pub quote_sides: Option<QuoteSides>,
    /// Identity of the approved terminal/exit policy g (what happens at T).
    #[serde(deserialize_with = "required_nullable")]
    pub exit_policy: Option<String>,
}

/// Operating is continuous: it lasts until an explicit stop, a protective
/// trigger or an unrecoverable fault. No operating or disposal deadline is
/// part of the mandate; the valuation's horizons H, T and T_g are internal
/// to each value release (final design "持续经营与滚动有限视界").
///
/// Permission to operate under the dynamic funds domain. Its presence is
/// the permission; solvency, margin, exit and pending duties come from the
/// reconciled account, the exchange's rules and the model, never from a
/// configured price scenario. Production valuation uses net wealth growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingAuthorization {}

impl OperatingAuthorization {
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }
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
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        Ok(())
    }
    /// Required authorization for new risk (§4.3): the operating
    /// permission, quoted sides and the approved exit policy. Core derives
    /// the funded exposure domain.
    pub fn complete(&self) -> Result<()> {
        self.validate()?;
        if self.operating.is_none()
            || self.quote_sides.is_none_or(|s| !s.bid && !s.ask)
            || self.exit_policy.is_none()
        {
            return Err(
                "risk mandate incomplete (operating permission, quoted sides, exit policy g): no new risk"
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
    /// exposure domain of the reconciled funded lattice. The caller checks
    /// margin and venue filters again at the actual candidate price.
    pub(crate) fn quote_capacity_lots(
        &self,
        side: i8,
        reachable_atoms: (i64, i64),
        lot_atoms: i64,
        funded_inventory_lots: &std::ops::RangeInclusive<i64>,
    ) -> Result<Option<i64>> {
        if !matches!(side, -1 | 1)
            || reachable_atoms.0 > reachable_atoms.1
            || lot_atoms <= 0
            || funded_inventory_lots.is_empty()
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
        let (low, high) = (i128::from(reachable_atoms.0), i128::from(reachable_atoms.1));
        let support_room = if side > 0 {
            i128::from(*funded_inventory_lots.end()) * lot - high
        } else {
            low - i128::from(*funded_inventory_lots.start()) * lot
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
        assert!(serde_json::from_str::<OperatingAuthorization>(r#"{}"#).unwrap().validate().is_ok());
        assert!(serde_json::from_str::<OperatingAuthorization>(
            r#"{"operating_stress":{"price_move_bps":500}}"#,
        ).is_err());
        assert!(serde_json::from_str::<OperatingAuthorization>(
            r#"{"request_price":1.0}"#,
        ).is_err());
    }

    fn mandate() -> RiskMandate {
        RiskMandate {
            operating: Some(OperatingAuthorization {}),
            provenance: "test".into(),
            quote_sides: Some(QuoteSides { bid: true, ask: true }),
            exit_policy: Some("reduce".into()),
        }
    }

    #[test]
    fn quote_capacity_obeys_the_model_support_in_each_direction() {
        let account = mandate();
        assert_eq!(account.quote_capacity_lots(1, (0, 6), 1, &(-10..=10)).unwrap(), Some(4));
        assert_eq!(account.quote_capacity_lots(-1, (0, 6), 1, &(-10..=10)).unwrap(), Some(10));
    }
}
