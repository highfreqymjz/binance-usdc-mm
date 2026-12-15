//! Absolute truncation error for a finite observed prefix. This never
//! certifies an unobserved exchange stream or a stationary realization.
use super::{Parameters, nonnegative_add_upper as add, nonnegative_product_upper as mul};
use crate::Result;

#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryError {
    pub memory_l1: f64,
    pub intensity_l1: f64,
    pub compensator_l1: f64,
}

impl HistoryError {
    pub fn negligible(self) -> bool {
        self.memory_l1
            .max(self.intensity_l1)
            .max(self.compensator_l1)
            <= f64::EPSILON
    }
}

impl Parameters {
    /// N omitted marks, each g <= 1. At fixed k the sum across all
    /// source channels is <= N beta_k exp(-beta_k t). Use the largest
    /// column sum of A_k. Integrating this same-history rate error all the
    /// way to infinity removes beta_k. This is not a branching forecast.
    pub fn history_error(&self, n: u64, elapsed_lower: f64) -> Result<HistoryError> {
        let mut err = HistoryError::default();
        if n == 0 {
            return Ok(err);
        }
        if !(elapsed_lower.is_finite() && elapsed_lower >= 0.) || self.beta.is_empty() {
            return Err("missing prehistory age or decay basis".into());
        }
        for (k, &beta) in self.beta.iter().enumerate() {
            if !(beta.is_finite() && beta > 0.) {
                return Err("invalid history decay".into());
            }
            // exp(-x) <= 2^-floor(x/ln(2)). Construct an exact normal
            // power of two, never underflow an unknown tail to zero.
            let x = (beta * elapsed_lower).next_down().max(0.);
            let bits = (x / std::f64::consts::LN_2.next_up())
                .next_down()
                .clamp(0., 1022.) as u64;
            let tail = mul((n as f64).next_up(), f64::from_bits((1023 - bits) << 52))?;
            let mass = mul(beta, tail)?;
            let mut gain = 0_f64;
            for j in 0..self.channels.len() {
                let mut total = 0.;
                for row in &self.excitation {
                    total = add(
                        total,
                        *row.get(j)
                            .and_then(|a| a.get(k))
                            .ok_or("history kernel dimension")?,
                    )?;
                }
                gain = gain.max(total);
            }
            err.memory_l1 = add(err.memory_l1, mass)?;
            err.intensity_l1 = add(err.intensity_l1, mul(gain, mass)?)?;
            err.compensator_l1 = add(err.compensator_l1, mul(gain, tail)?)?;
        }
        Ok(err)
    }
}
