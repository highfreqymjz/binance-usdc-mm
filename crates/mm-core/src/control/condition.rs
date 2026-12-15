use crate::{Result, joint::hawkes::{Memory, Parameters}};
pub(crate) fn intensities(
    law: &Parameters,
    memory: &[Vec<f64>],
    features: &[f64],
) -> Result<Vec<f64>> {
    Memory::validate_coordinates(law, memory)?;
    Memory::excited_rates(law, memory, law.baseline(features)?)
}
