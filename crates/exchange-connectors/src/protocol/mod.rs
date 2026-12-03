//! USDⓈ-M wire contracts. No account mutations or networking.
pub use mm_core::{Result, Units, atoms, wide_atoms};
use std::collections::BTreeMap;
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

pub mod wire;
