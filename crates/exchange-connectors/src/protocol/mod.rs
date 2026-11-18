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
pub mod rules;

pub mod metadata;

pub mod account;

pub mod market;

pub use market::{AggTrade, Mark};

#[cfg(test)]
mod signing_tests {
    //! Vectors: general-info, "SIGNED Endpoint Examples for POST
    //! /fapi/v1/order - HMAC Keys" (tests/fixtures/README.md).
    use super::*;

    fn fixture(name: &str) -> String {
        include_str!("../../tests/fixtures/general_info_hmac.txt")
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(' ')?;
                (k == name).then(|| v.to_owned())
            })
            .unwrap_or_else(|| panic!("fixture value {name}"))
    }

    #[test]
    fn hmac_matches_the_documented_examples() {
        let secret = fixture("secretKey");
        for example in ["example1", "example3"] {
            assert_eq!(
                hmac_hex(
                    &fixture(&format!("{example}.totalParams")),
                    secret.as_bytes()
                )
                .unwrap(),
                fixture(&format!("{example}.signature")),
                "{example}"
            );
        }
        assert!(hmac_hex("a=1", b"").is_err());
    }

    /// The page's parameters through `signed_query`: sorted by key (the
    /// page: "Parameters may be sent in any order"), so the string differs
    /// from Example 1, but the signature is over exactly the bytes sent.
    #[test]
    fn signed_query_signs_exactly_the_string_it_sends() {
        let secret = fixture("secretKey");
        let params: BTreeMap<String, String> = fixture("example1.totalParams")
            .split('&')
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap();
                (k.to_owned(), v.to_owned())
            })
            .collect();
        let sent = signed_query(&params, secret.as_bytes()).unwrap();
        let (payload, signature) = sent.rsplit_once("&signature=").unwrap();
        assert_eq!(
            payload,
            "price=9000&quantity=1&recvWindow=5000&side=BUY&symbol=BTCUSDT\
             &timeInForce=GTC&timestamp=1591702613943&type=LIMIT"
        );
        assert_eq!(signature, hmac_hex(payload, secret.as_bytes()).unwrap());
        assert_eq!(signature.len(), 64);
        // `signature` is the last parameter and appears once.
        assert_eq!(sent.matches("signature=").count(), 1);

        // Reordering the documented string gives the documented signature
        // only in the documented order: the signature binds the byte order.
        assert_ne!(signature, fixture("example1.signature"));

        // Encoding happens before signing: the signed bytes are the encoded ones.
        let spaced = BTreeMap::from([("a".to_owned(), "x y/é".to_owned())]);
        let sent = signed_query(&spaced, secret.as_bytes()).unwrap();
        let (payload, signature) = sent.rsplit_once("&signature=").unwrap();
        assert_eq!(payload, "a=x%20y%2F%C3%A9");
        assert_eq!(signature, hmac_hex(payload, secret.as_bytes()).unwrap());

        let mut forged = params.clone();
        forged.insert("signature".into(), "0".into());
        assert!(signed_query(&forged, secret.as_bytes()).is_err());
        assert!(signed_query(&params, b"").is_err());
    }
}
