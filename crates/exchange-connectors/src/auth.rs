//! Authentication material is deliberately neither Debug nor Serialize.
use crate::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};
use std::collections::BTreeMap;
pub struct Credentials {
    pub(crate) key: String,
    pub(crate) secret: Vec<u8>,
}
#[cfg(test)]
thread_local! {
    /// `Credentials::from_env` calls on this thread (test builds only), so a
    /// test can assert it never reached the environment.
    pub(crate) static FROM_ENV_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
impl Credentials {
    pub fn new(key: String, secret: Vec<u8>) -> Result<Self> {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) || secret.is_empty() {
            return Err("invalid API credentials".into());
        }
        Ok(Self { key, secret })
    }
    pub fn from_env(venue: crate::Venue) -> Result<Self> {
        #[cfg(test)]
        FROM_ENV_CALLS.with(|calls| calls.set(calls.get() + 1));
        let prefix = venue.name().to_uppercase();
        let key = std::env::var(format!("{prefix}_API_KEY"))
            .map_err(|_| "API key environment variable missing")?;
        let secret = std::env::var(format!("{prefix}_API_SECRET"))
            .map_err(|_| "API secret environment variable missing")?;
        Self::new(key, secret.into_bytes())
    }
    pub fn challenge_request(&self) -> serde_json::Value {
        serde_json::json!({"event":"challenge","api_key":self.key})
    }
    pub fn kraken_subscription(&self, feed: &str, challenge: &str) -> Result<serde_json::Value> {
        if !matches!(
            feed,
            "fills" | "open_orders" | "open_positions" | "balances"
        ) || challenge.is_empty()
        {
            return Err("invalid private subscription".into());
        }
        let signed = kraken_challenge(&self.secret, challenge)?;
        Ok(
            serde_json::json!({"event":"subscribe","feed":feed,"api_key":self.key,"original_challenge":challenge,"signed_challenge":signed}),
        )
    }
}
pub fn encode(s: &str) -> String {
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
pub fn form(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}
fn kraken_mac(secret: &[u8], digest: &[u8]) -> Result<String> {
    let decoded = STANDARD
        .decode(secret)
        .map_err(|_| "invalid Kraken base64 secret")?;
    if decoded.is_empty() {
        return Err("empty Kraken secret".into());
    }
    let mut mac = Hmac::<Sha512>::new_from_slice(&decoded).map_err(|_| "invalid Kraken secret")?;
    mac.update(digest);
    Ok(STANDARD.encode(mac.finalize().into_bytes()))
}
/// Hash URL-encoded bytes as transmitted; signing path omits /derivatives.
/// Nonce is optional in Futures v3. Omitting it avoids multi-process nonce races.
pub fn kraken_signature(secret: &[u8], encoded: &str, nonce: &str, path: &str) -> Result<String> {
    if !path.starts_with("/api/v3/") && !path.starts_with("/api/history/v3/") {
        return Err("invalid Kraken signing path".into());
    }
    kraken_mac(
        secret,
        &Sha256::digest(format!("{encoded}{nonce}{path}").as_bytes()),
    )
}
pub fn kraken_challenge(secret: &[u8], challenge: &str) -> Result<String> {
    kraken_mac(secret, &Sha256::digest(challenge.as_bytes()))
}
