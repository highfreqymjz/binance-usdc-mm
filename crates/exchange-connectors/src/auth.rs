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
    pub fn from_env(venue: crate::Venue, environment: crate::Environment) -> Result<Self> {
        let venue = venue.name().to_uppercase();
        let prefix = match environment {
            crate::Environment::Live => venue,
            crate::Environment::Demo => format!("{venue}_DEMO"),
        };
        let key = std::env::var(format!("{prefix}_API_KEY"))
            .map_err(|_| "API key environment variable missing")?;
        let secret = std::env::var(format!("{prefix}_API_SECRET"))
            .map_err(|_| "API secret environment variable missing")?;
        Self::new(key, secret.into_bytes())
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
