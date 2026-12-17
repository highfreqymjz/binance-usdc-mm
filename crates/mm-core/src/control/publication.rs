use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketBinding {
    pub rolling: bool,
    pub start_ns: u64,
    pub operating_end_ns: u64,
    pub bridge_ns: u64,
    pub external_touch: super::market::Touch,
    pub parameters: String,
    pub observations: usize,
}
impl MarketBinding {
    pub fn validate(&self) -> Result<()> {
        if self.start_ns >= self.bridge_ns
            || self.bridge_ns > self.operating_end_ns
            || !super::model::is_sha256(&self.parameters)
        {
            return Err("invalid market cut".into());
        }
        Ok(())
    }
    pub fn validate_model_binding(&self, m: &super::model::Model) -> Result<()> {
        if self.parameters != m.market.parameters_sha256 {
            return Err("market parameter mismatch".into());
        }
        self.validate()
    }
}
