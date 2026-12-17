use crate::{Result, joint::hawkes::Memory};
use super::model::MarketLaw;

pub(crate) fn intensities(
    law: &MarketLaw, memory: &[Vec<f64>], features: &[f64],
) -> Result<(Vec<f64>, Vec<f64>)> {
    let p = &law.parameters;
    Memory::validate_coordinates(p, memory)?;
    let base = p.baseline(features)?;
    let rates = Memory::excited_rates(p, memory, base.clone())?;
    Ok((base, rates))
}
