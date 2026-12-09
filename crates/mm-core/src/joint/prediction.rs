//! The joint marked event intensity and its price moments (final design §3
//! "最终事件联合强度", "价格", §2 risk).
//!
//! An event e at condition z with joint mark m has intensity
//! κ(e, m | z) = λ_e(z) p(m | z, e), λ_e = c_e λ⁰_e the calibrated base
//! intensity (`calibration`), p normalized over the mark's support. The
//! mark carries every change of the event together — served quantity and
//! price, the touch change, the price jump, the own fills and command
//! results — so one public event appears once in a joint row and both sides
//! read the same mark (no independence of sides is assumed).
//!
//! From the same marks:
//! * conditional drift d_i = Σ_e λ_e E[ΔX | i, e] (USDC per base unit per
//!   second, or ticks per second in tick units);
//! * BBO risk rate b_R = Σ_e λ_e E[(u q_−)² (ΔX_e)² | e, z] with the
//!   inventory *before* the jump of the same mark (no price tree).
use crate::Result;

/// One joint mark's price consequence: ΔX of the event and the signed
/// inventory exposure u·q just before its jump (base units).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceMark {
    pub price_change: f64,
    pub exposure_before: f64,
}

/// One event channel at a condition: its calibrated rate (1/s) and its
/// joint mark law, normalized over its support.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkedEvent<M> {
    pub rate: f64,
    pub marks: Vec<(f64, M)>,
}

/// λ = c λ⁰ for a finite nonnegative base rate and multiplier.
pub fn calibrated_rate(base: f64, multiplier: f64) -> Result<f64> {
    if !(base.is_finite() && base >= 0.0 && multiplier.is_finite() && multiplier >= 0.0) {
        return Err("calibrated rate needs a finite nonnegative base and multiplier".into());
    }
    Ok(base * multiplier)
}

impl<M> MarkedEvent<M> {
    /// Rate finite and nonnegative, probabilities positive and summing to 1
    /// within the rounding of their sum.
    pub fn validate(&self) -> Result<()> {
        let total: f64 = self.marks.iter().map(|(p, _)| p).sum();
        if !(self.rate.is_finite() && self.rate >= 0.0)
            || self.marks.iter().any(|(p, _)| !(p.is_finite() && *p > 0.0))
            || (self.rate > 0.0 && (total - 1.0).abs() > 4.0 * f64::EPSILON * self.marks.len().max(1) as f64)
        {
            return Err("marked event rate or mark law is not normalized".into());
        }
        Ok(())
    }

    /// κ(e, m | z) of every mark.
    pub fn joint_intensities(&self) -> impl Iterator<Item = (f64, &M)> {
        self.marks.iter().map(move |(p, mark)| (self.rate * p, mark))
    }
}

/// d_i = Σ_e λ_e E[ΔX | i, e].
pub fn conditional_drift(events: &[MarkedEvent<PriceMark>]) -> Result<f64> {
    let mut drift = 0.0;
    for event in events {
        event.validate()?;
        drift += event.joint_intensities().map(|(k, m)| k * m.price_change).sum::<f64>();
    }
    if !drift.is_finite() {
        return Err("conditional drift overflow".into());
    }
    Ok(drift)
}

/// b_R = Σ_e λ_e E[(u q_−)² (ΔX_e)²].
pub fn risk_rate(events: &[MarkedEvent<PriceMark>]) -> Result<f64> {
    let mut rate = 0.0;
    for event in events {
        event.validate()?;
        rate += event.joint_intensities()
            .map(|(k, m)| k * (m.exposure_before * m.price_change).powi(2))
            .sum::<f64>();
    }
    if !rate.is_finite() {
        return Err("risk rate overflow".into());
    }
    Ok(rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two channels: up jumps of +1 at 2/s, a trade that moves the price −1
    /// with probability ¼ and fills the own bid (exposure before the jump 0,
    /// after 1) at 4/s: d = 2 − 1 = 1, b_R counts only the pre-jump exposure.
    #[test]
    fn drift_and_risk_read_the_same_joint_marks() {
        let up = MarkedEvent { rate: 2.0, marks: vec![(1.0, PriceMark { price_change: 1.0, exposure_before: 3.0 })] };
        let trade = MarkedEvent { rate: 4.0, marks: vec![
            (0.25, PriceMark { price_change: -1.0, exposure_before: 0.0 }),
            (0.75, PriceMark { price_change: 0.0, exposure_before: 0.0 }),
        ] };
        assert!((conditional_drift(&[up.clone(), trade.clone()]).unwrap() - 1.0).abs() < 1e-15);
        assert!((risk_rate(&[up, trade]).unwrap() - 18.0).abs() < 1e-15);
    }

    #[test]
    fn unnormalized_marks_are_refused() {
        let e = MarkedEvent { rate: 1.0, marks: vec![(0.5, PriceMark { price_change: 1.0, exposure_before: 0.0 })] };
        assert!(conditional_drift(&[e]).is_err());
        assert_eq!(calibrated_rate(2.0, 1.5).unwrap(), 3.0);
        assert!(calibrated_rate(-1.0, 1.0).is_err());
    }
}
