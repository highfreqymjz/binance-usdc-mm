use binance_protocol::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskMandate {
    pub capital_product_atoms: i128,
    pub protected_product_atoms: i128,
    pub maximum_loss_product_atoms: i128,
    pub max_absolute_quantity_atoms: i64,
    pub experiment_loss_product_atoms: i128,
    pub provenance: String,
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
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        Ok(())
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
