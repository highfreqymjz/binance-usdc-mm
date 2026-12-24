//! Authentication material is deliberately neither Debug nor Serialize.
use crate::Result;
use std::collections::BTreeMap;
#[derive(Clone)]
pub struct Credentials {
    pub(crate) key: String,
    pub(crate) secret: Vec<u8>,
}
impl Credentials {
    fn new(key: String, secret: Vec<u8>) -> Result<Self> {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) || secret.is_empty() {
            return Err("invalid API credentials".into());
        }
        Ok(Self { key, secret })
    }
    pub fn from_env() -> Result<Self> {
        let key = std::env::var("BINANCE_API_KEY")
            .map_err(|_| "API key environment variable missing")?;
        let secret = std::env::var("BINANCE_API_SECRET")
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
    /// (`BINANCE_API_KEY`, `BINANCE_API_SECRET`, as REST).
    Hmac,
    /// `session.logon` with an Ed25519 key: `BINANCE_ED25519_API_KEY` and
    /// the PKCS#8 DER private key at `BINANCE_ED25519_PRIVATE_KEY_PATH`.
    Ed25519,
}

/// The command connection's signing for `key`, from the environment.
pub(crate) fn command_signing(key: CommandKey) -> Result<crate::network::command::Signing> {
    use crate::network::command::Signing;
    match key {
        CommandKey::Hmac => Ok(Signing::Hmac(std::sync::Arc::new(Credentials::from_env()?))),
        CommandKey::Ed25519 => {
            let api_key = std::env::var("BINANCE_ED25519_API_KEY")
                .map_err(|_| "Ed25519 API key environment variable missing")?;
            let path = std::env::var("BINANCE_ED25519_PRIVATE_KEY_PATH")
                .map_err(|_| "Ed25519 private key path environment variable missing")?;
            let der = std::fs::read(path).map_err(|_| "Ed25519 private key unreadable")?;
            Signing::ed25519(api_key, der)
        }
    }
}
fn encode(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 15)] as char);
        }
    }
}

// REST escapes each component. ws-fapi signs the original sorted text.
pub fn form(params: &BTreeMap<String, String>) -> String {
    rest_form(params, None)
}

fn rest_form(params: &BTreeMap<String, String>, timing: Option<(u64, u64)>) -> String {
    use std::fmt::Write;
    let capacity: usize = params.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
    // Allow two u64 decimal fields and the lowercase HMAC suffix.
    let extra = "&recvWindow=&timestamp=&signature=".len() + 40 + 64;
    let mut out = String::with_capacity(capacity + if timing.is_some() { extra } else { 0 });
    let mut fields = params.iter().peekable();
    let pair = |out: &mut String, k: &str, v: &str| {
        if !out.is_empty() { out.push('&'); }
        encode(out, k);
        out.push('=');
        encode(out, v);
    };
    if let Some((window, timestamp)) = timing {
        for (key, value) in [("recvWindow", window), ("timestamp", timestamp)] {
            while let Some((k, v)) = fields.next_if(|(k, _)| k.as_str() < key) {
                pair(&mut out, k, v);
            }
            // The transport has always overwritten supplied timing fields.
            fields.next_if(|(k, _)| k.as_str() == key);
            if !out.is_empty() { out.push('&'); }
            write!(out, "{key}={value}").unwrap();
        }
    }
    for (k, v) in fields {
        pair(&mut out, k, v);
    }
    out
}

/// Merge the three reserved transport fields into the already sorted order.
/// WireParams rejects reserved names before calling this function.
pub(crate) fn ws_payload<'a>(
    fields: impl Iterator<Item = (&'a str, &'a str)> + Clone, key: Option<&str>, window: Option<i64>, timestamp: i64,
) -> String {
    let bytes: usize = fields.clone().map(|(k, v)| k.len() + v.len() + 2).sum();
    // Each nonnegative i64 takes at most 19 digits.
    let mut out = String::with_capacity(bytes + key.map_or(0, |k| 8 + k.len())
        + if window.is_some() { 31 } else { 0 } + 30);
    write_ws_payload(&mut out, fields, key, window, timestamp);
    out
}

fn write_ws_payload<'a>(
    out: &mut impl std::fmt::Write,
    fields: impl Iterator<Item = (&'a str, &'a str)>,
    key: Option<&str>, window: Option<i64>, timestamp: i64,
) {
    let mut fields = fields.peekable();
    for name in ["apiKey", "recvWindow", "timestamp"] {
        while let Some((k, v)) = fields.next_if(|&(k, _)| k < name) {
            write!(out, "{k}={v}&").unwrap();
        }
        match name {
            "apiKey" => if let Some(k) = key { write!(out, "apiKey={k}&").unwrap(); },
            "recvWindow" => if let Some(w) = window { write!(out, "recvWindow={w}&").unwrap(); },
            _ => write!(out, "timestamp={timestamp}").unwrap(),
        }
    }
    for (k, v) in fields {
        write!(out, "&{k}={v}").unwrap();
    }
}

#[test]
fn sorted_payloads_preserve_transport_encoding() {
    let params = BTreeMap::from([
        ("z".into(), "a+b&= %中".into()),
        ("a/".into(), "-_.~".into()),
    ]);
    assert_eq!(form(&params), "a%2F=-_.~&z=a%2Bb%26%3D%20%25%E4%B8%AD");
    assert_eq!(ws_payload(params.iter().map(|(k,v)| (k.as_str(),v.as_str())), Some("k"), Some(5), 42), "a/=-_.~&apiKey=k&recvWindow=5&timestamp=42&z=a+b&= %中");
    assert_eq!(form(&BTreeMap::new()), "");
    assert_eq!(ws_payload(std::iter::empty(), None, None, 0), "timestamp=0");
}

struct Signer(hmac::Hmac<sha2::Sha256>);

impl Signer {
    fn new(secret: &[u8]) -> Result<Self> {
        use hmac::Mac;
        if secret.is_empty() { return Err("invalid signing input".into()); }
        Ok(Self(hmac::Hmac::new_from_slice(secret).map_err(|e| e.to_string())?))
    }

    fn finish(self) -> [u8; 32] {
        use hmac::Mac;
        self.0.finalize().into_bytes().into()
    }
}

impl std::fmt::Write for Signer {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        use hmac::Mac;
        self.0.update(text.as_bytes());
        Ok(())
    }
}

pub(crate) fn ws_hmac<'a>(
    fields: impl Iterator<Item = (&'a str, &'a str)>,
    key: Option<&str>, window: Option<i64>, timestamp: i64, secret: &[u8],
) -> Result<String> {
    let mut signer = Signer::new(secret)?;
    write_ws_payload(&mut signer, fields, key, window, timestamp);
    Ok(crate::digest_hex(&signer.finish()))
}

/// Sign exactly the URL-encoded query bytes sent over REST.
pub(crate) fn signed_query(params: &BTreeMap<String, String>, secret: &[u8], timestamp: u64) -> Result<String> {
    use std::fmt::Write;
    if params.contains_key("signature") {
        return Err("invalid signing input".into());
    }
    let mut payload = rest_form(params, Some((crate::rest::BINANCE_RECV_WINDOW_MS, timestamp)));
    let mut signer = Signer::new(secret)?;
    signer.write_str(&payload).unwrap();
    payload.push_str("&signature=");
    crate::append_digest_hex(&mut payload, &signer.finish());
    Ok(payload)
}
