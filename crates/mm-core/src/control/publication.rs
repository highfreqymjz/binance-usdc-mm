use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceBinding {
    pub rolling: bool,
    pub start_ns: u64,
    pub operating_end_ns: u64,
    pub bridge_ns: u64,
    pub valuation_touch: super::market::Touch,
    pub parameters: String,
    pub observations: usize,
}
impl SurfaceBinding {
    pub fn validate(&self) -> Result<()> {
        if self.start_ns >= self.bridge_ns
            || self.bridge_ns > self.operating_end_ns
            || !super::model::is_sha256(&self.parameters)
        {
            return Err("invalid conditional surface cut".into());
        }
        Ok(())
    }
    pub fn validate_model_binding(&self, m: &super::model::Model) -> Result<()> {
        if self.parameters != m.market.parameters_sha256 {
            return Err("surface parameter mismatch".into());
        }
        self.validate()
    }
    pub fn surface_summary(&self) -> SurfaceSummary {
        SurfaceSummary {
            observations: self.observations,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SurfaceSummary {
    pub observations: usize,
}
pub(crate) fn fee_schedule_until(
    contract: &crate::contracts::Contract,
    at_ns: u64,
) -> Result<Option<u64>> {
    let fees = contract
        .fee_schedule
        .as_ref()
        .filter(|fees| fees.usable_at(at_ns / 1_000_000))
        .ok_or("no eligible official fee schedule")?;
    fees.expires_ms
        .map(|ms| {
            ms.checked_mul(1_000_000)
                .ok_or_else(|| "fee schedule expiry overflow".into())
        })
        .transpose()
}
