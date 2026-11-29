//! Shared market identity, stable semantic hashes and legal action compilation.
use crate::Result;
use serde::{Deserialize, Serialize};

pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    // The digest of the same serialized bytes, streamed: a release-sized
    // value is never held a second time as one buffer.
    struct Hashing(Sha256);
    impl std::io::Write for Hashing {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hashing = Hashing(Sha256::new());
    use std::io::Write;
    let mut writer = std::io::BufWriter::with_capacity(1 << 16, &mut hashing);
    serde_json::to_writer(&mut writer, value).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    drop(writer);
    Ok(format!("{:x}", hashing.0.finalize()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceMarket {
    pub symbol: String,
    pub units: crate::rules::Units,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub venue: String,
    pub account: String,
    pub instrument: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_market: Option<ReferenceMarket>,
    pub settlement_currency: String,
    pub rules_version: u64,
    pub model_version: u64,
    pub mandate_version: u64,
}
impl Identity {
    /// Strategy parameter versions do not change exchange/account/rule facts.
    pub fn same_market_rules(&self, other: &Self) -> bool {
        self.venue == other.venue
            && self.account == other.account
            && self.instrument == other.instrument
            && self.reference_market == other.reference_market
            && self.settlement_currency == other.settlement_currency
            && self.rules_version == other.rules_version
            && self.mandate_version == other.mandate_version
    }
    pub fn validate(&self) -> Result<()> {
        if let Some(reference) = &self.reference_market {
            reference.units.validate()?;
            if reference.symbol.is_empty() || reference.symbol == self.instrument {
                return Err("invalid reference market identity".into());
            }
        }
        if [
            &self.venue,
            &self.account,
            &self.instrument,
            &self.settlement_currency,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err("incomplete core market identity".into());
        }
        Ok(())
    }
}
