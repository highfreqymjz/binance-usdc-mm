//! Authentication material is deliberately neither Debug nor Serialize.
use crate::Result;
use std::collections::BTreeMap;
pub struct Credentials {
    pub(crate) key: String,
    pub(crate) secret: Vec<u8>,
}
impl Credentials {
    pub fn new(key: String, secret: Vec<u8>) -> Result<Self> {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) || secret.is_empty() {
            return Err("invalid API credentials".into());
        }
        Ok(Self { key, secret })
    }
    pub fn from_env(venue: crate::Venue) -> Result<Self> {
        let prefix = venue.name().to_uppercase();
        let key = std::env::var(format!("{prefix}_API_KEY"))
            .map_err(|_| "API key environment variable missing")?;
        let secret = std::env::var(format!("{prefix}_API_SECRET"))
            .map_err(|_| "API secret environment variable missing")?;
        Self::new(key, secret.into_bytes())
    }
}

/// The key type the ordinary command connection (ws-fapi) signs with
/// (`network::command::Signing`): a type declaration only; the key itself
/// comes from the environment the operator provisions and is never read
/// into a log or a file here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKey {
    /// Every request signed with the account's HMAC credentials
    /// (`{VENUE}_API_KEY`, `{VENUE}_API_SECRET`, as REST).
    Hmac,
    /// `session.logon` with an Ed25519 key: `{VENUE}_ED25519_API_KEY` and
    /// the PKCS#8 DER private key at `{VENUE}_ED25519_PRIVATE_KEY_PATH`.
    Ed25519,
}

/// The command connection's signing for `key`, from the environment.
pub(crate) fn command_signing(venue: crate::Venue, key: CommandKey) -> Result<crate::network::command::Signing> {
    use crate::network::command::Signing;
    let prefix = venue.name().to_uppercase();
    match key {
        CommandKey::Hmac => Ok(Signing::Hmac(std::sync::Arc::new(Credentials::from_env(venue)?))),
        CommandKey::Ed25519 => {
            let api_key = std::env::var(format!("{prefix}_ED25519_API_KEY"))
                .map_err(|_| "Ed25519 API key environment variable missing")?;
            let path = std::env::var(format!("{prefix}_ED25519_PRIVATE_KEY_PATH"))
                .map_err(|_| "Ed25519 private key path environment variable missing")?;
            let der = std::fs::read(path).map_err(|_| "Ed25519 private key unreadable")?;
            Signing::ed25519(api_key, der)
        }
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
pub fn form(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn hmac_hex(payload: &str, secret: &[u8]) -> Result<String> {
    use hmac::{Hmac, Mac};
    if secret.is_empty() {
        return Err("invalid signing input".into());
    }
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(payload.as_bytes());
    Ok(mm_core::journal::hex(&mac.finalize().into_bytes()))
}

/// Sign exactly the URL-encoded query bytes sent over REST.
pub(crate) fn signed_query(params: &BTreeMap<String, String>, secret: &[u8]) -> Result<String> {
    if params.contains_key("signature") {
        return Err("invalid signing input".into());
    }
    let payload = form(params);
    let hex = hmac_hex(&payload, secret)?;
    Ok(format!("{payload}&signature={hex}"))
}
