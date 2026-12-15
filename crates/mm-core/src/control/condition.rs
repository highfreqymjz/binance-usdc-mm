use crate::{Result, joint::hawkes::Parameters};
pub(crate) fn intensities(
    law: &Parameters,
    memory: &[Vec<f64>],
    features: &[f64],
) -> Result<Vec<f64>> {
    if memory.len() != law.channels.len()
        || memory.iter().any(|row| {
            row.len() != law.beta.len() || row.iter().any(|v| !(v.is_finite() && *v >= 0.0))
        })
    {
        return Err("condition memory does not match the market law".into());
    }
    let mut rates = law.baseline(features)?;
    for (e, rows) in law.excitation.iter().enumerate() {
        for (j, coefficients) in rows.iter().enumerate() {
            for (k, a) in coefficients.iter().enumerate() {
                rates[e] += a * memory[j][k];
            }
        }
    }
    if rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0)) {
        return Err("condition intensity overflow".into());
    }
    Ok(rates)
}
