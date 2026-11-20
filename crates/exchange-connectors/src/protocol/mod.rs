//! USDⓈ-M wire contracts. No account mutations or networking.
pub use mm_core::{Result, Units, atoms, wide_atoms};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DepthSnapshot {
    #[serde(rename = "lastUpdateId")]
    pub last_update_id: u64,
    pub bids: Vec<[String; 2]>,
    pub asks: Vec<[String; 2]>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DepthDelta {
    pub e: String,
    pub s: String,
    #[serde(rename = "U")]
    pub first: u64,
    pub u: u64,
    pub pu: u64,
    #[serde(rename = "E")]
    pub event_ms: u64,
    #[serde(rename = "T")]
    pub transaction_ms: u64,
    pub b: Vec<[String; 2]>,
    pub a: Vec<[String; 2]>,
}
impl DepthDelta {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let raw: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Self::from_payload(raw.get("data").unwrap_or(&raw))
    }
    pub(crate) fn from_payload(payload: &serde_json::Value) -> Result<Self> {
        let e = Self::deserialize(payload).map_err(|e| e.to_string())?;
        if e.e != "depthUpdate" || e.first > e.u {
            return Err("invalid depth event".into());
        }
        Ok(e)
    }
}
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char)
        } else {
            out.push_str(&format!("%{b:02X}"))
        }
    }
    out
}
/// Lower-case hex HMAC-SHA256 of `payload` exactly as given: general-info,
/// "Use your `secretKey` as the key and `totalParams` as the value".
fn hmac_hex(payload: &str, secret: &[u8]) -> Result<String> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    if secret.is_empty() {
        return Err("invalid signing input".into());
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(payload.as_bytes());
    Ok(mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
/// REST canonical query. Signature is over the exact transmitted encoded bytes.
pub fn signed_query(params: &BTreeMap<String, String>, secret: &[u8]) -> Result<String> {
    if params.contains_key("signature") || secret.is_empty() {
        return Err("invalid signing input".into());
    }
    let payload = params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let hex = hmac_hex(&payload, secret)?;
    Ok(format!("{payload}&signature={hex}"))
}

pub mod private;

pub mod metadata;

pub mod account;

pub mod market;

pub use market::{AggTrade, Mark};
