//! The released quantization of public aggregate trade sizes: the mark-law
//! bin edges the public Hawkes fit uses. Edges are ascending lots; quantities
//! from the last edge on form the geometric tail.
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub version: String,
    pub trade_lots: Vec<i64>,
}
impl Schema {
    pub fn validate(&self) -> Result<()> {
        if self.version.is_empty()
            || self.trade_lots.len() < 2
            || self.trade_lots[0] < 2
            || self.trade_lots.windows(2).any(|w| w[0] >= w[1])
        {
            return Err("invalid trade size quantization schema".into());
        }
        Ok(())
    }
}
