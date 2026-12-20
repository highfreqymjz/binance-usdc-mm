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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSides {
    pub bid: bool,
    pub ask: bool,
}
impl RiskMandate {
    pub fn validate(&self) -> Result<()> {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bracket {
    pub floor: i128,
    pub cap: i128,
    pub rate_numerator: i128,
    pub rate_denominator: i128,
    pub cumulative: i128,
}
/// A larger exposure must never require less margin, even at a tier
/// transition. Check once when admitting a contract or decoding a ladder.
pub fn validate_maintenance(brackets: &[Bracket]) -> Result<()> {
    maintenance(0, brackets)?;
    if brackets[0].cumulative != 0 {
        return Err("invalid first maintenance deduction".into());
    }
    for pair in brackets.windows(2) {
        let floor = pair[1].floor;
        if pair[1].requirement(floor)? < pair[0].requirement(floor - 1)? {
            return Err("decreasing maintenance at tier boundary".into());
        }
    }
    Ok(())
}

impl Bracket {
    fn requirement(&self, notional: i128) -> Result<i128> {
        crate::contracts::ratio_ceil(notional, self.rate_numerator, self.rate_denominator)?
            .checked_sub(self.cumulative)
            .filter(|x| *x >= 0)
            .ok_or_else(|| "invalid maintenance amount".into())
    }
}

/// Inputs already include account-specific notional scaling. Round required margin upward.
pub fn maintenance(notional: i128, brackets: &[Bracket]) -> Result<i128> {
    if notional < 0 || brackets.is_empty() {
        return Err("invalid margin inputs".into());
    }
    let mut selected = None;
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
        // Keep validating the entire schedule, even after finding a match.
        if notional >= b.floor && notional < b.cap { selected = Some(b); }
        last = b.cap;
    }
    if notional == 0 {
        return Ok(0);
    }
    let b = selected.ok_or("unsupported margin bracket")?;
    b.requirement(notional)
}
