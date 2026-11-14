//! Kraken Futures `Authent` and challenge signing against the documentation
//! (https://docs.kraken.com/api/docs/guides/futures-rest, "Authentication")
//! and the one official known answer there is (kraken-cli's challenge test).
//! See archive/kraken/SOURCES.txt. There is no official Authent
//! result value: the Authent vectors here are our own. Not verified against
//! the real venue.
use base64::{Engine, engine::general_purpose::STANDARD};
use exchange_connectors::auth::{kraken_challenge, kraken_signature};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};

fn value(file: &str, name: &str) -> String {
    file.lines()
        .find_map(|line| {
            let (k, v) = line.split_once(' ')?;
            (k == name).then(|| v.to_owned())
        })
        .unwrap_or_else(|| panic!("fixture value {name}"))
}
const INPUTS: &str =
    include_str!("../../../archive/kraken/protocol/signing/futures_rest_authent_inputs.txt");
const CHALLENGE: &str =
    include_str!("../../../archive/kraken/protocol/signing/kraken_cli_sign_challenge.txt");

/// Our own secret: base64 of the bytes 0..64.
const SECRET: &[u8] =
    b"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+Pw==";

/// The page's five steps, written out one by one.
fn documented_steps(secret_b64: &[u8], post_data: &str, nonce: &str, path: &str) -> String {
    // 1. Concatenate postData + Nonce + endpointPath
    let message = format!("{post_data}{nonce}{path}");
    // 2. Hash the result of step 1 with the SHA-256 algorithm
    let digest = Sha256::digest(message.as_bytes());
    // 3. Base64-decode your api_secret
    let key = STANDARD.decode(secret_b64).unwrap();
    // 4. HMAC-SHA-512 of step 2, keyed with step 3
    let mut mac = Hmac::<Sha512>::new_from_slice(&key).unwrap();
    mac.update(&digest);
    // 5. Base64-encode the result of step 4
    STANDARD.encode(mac.finalize().into_bytes())
}

#[test]
fn authent_follows_the_documented_steps_on_the_documented_inputs() {
    let post_data = value(INPUTS, "postData");
    let nonce = value(INPUTS, "Nonce");
    let path = value(INPUTS, "endpointPath");
    let ours = kraken_signature(SECRET, &post_data, &nonce, &path).unwrap();
    assert_eq!(ours, documented_steps(SECRET, &post_data, &nonce, &path));
    // Pinned (self-computed with Python hashlib/hmac/base64; not official).
    assert_eq!(
        ours,
        "o2AgZbgSma4/J4Iig70DqrWJua4digjUDRKIh2AVyLiG7tPmxGKDIDs5pZAXmapMb4nNre4PXA+uCIrksOWNmA=="
    );
    // "Nonce is not required": we send none, so it is the empty string.
    assert_eq!(
        kraken_signature(SECRET, &post_data, "", &path).unwrap(),
        "Aa4ZoFbHybjmFBc5GRju+9td976h07BGcwn4yUCJbvUy8AfwnOKVnHRsdwsYN5QbmcthY05P+eMJ4VArmdDjRA=="
    );
    // Order matters: postData, then nonce, then path.
    assert_ne!(
        ours,
        documented_steps(SECRET, &nonce, &post_data, &path),
        "nonce before postData"
    );
}

/// The new method hashes the url-encoded form "as it appears in the
/// request"; `kraken_signature` hashes whatever string it is given, so the
/// caller must pass the encoded bytes it sends (rest.rs does: one
/// `encoded` string builds the URL and the Authent; the loopback test
/// `kraken_signed_writes_reach_the_edge_and_verify` checks the received bytes).
#[test]
fn authent_is_over_the_url_encoded_form() {
    let after = value(INPUTS, "after");
    let before = value(INPUTS, "before");
    let sent = exchange_connectors::auth::form(&std::collections::BTreeMap::from([(
        "greeting".to_owned(),
        "hello world".to_owned(),
    )]));
    assert_eq!(sent, after);
    let signed = kraken_signature(SECRET, &sent, "", "/api/v3/sendorder").unwrap();
    assert_eq!(
        signed,
        "8GR/LwbaNZXXss6iFWHUbr8f8loBB0h+DrupW4XlnsioCYdsuGc5YBaaMZX/V6i8XnrELpcHRIgDa4/mzdUrMg=="
    );
    assert_ne!(
        signed,
        kraken_signature(SECRET, &before, "", "/api/v3/sendorder").unwrap()
    );
}

/// endpointPath is "the URL extension of the endpoint" with the page's
/// example `/api/v3/orderbook`; the official samples strip `/derivatives`.
/// A path that still carries it is refused rather than silently signed.
#[test]
fn endpoint_path_is_without_the_derivatives_prefix() {
    assert!(kraken_signature(SECRET, "", "", "/derivatives/api/v3/sendorder").is_err());
    assert!(kraken_signature(SECRET, "", "", "/api/history/v3/executions").is_ok());
    assert!(kraken_signature(b"%%%", "", "", "/api/v3/sendorder").is_err());
    assert!(kraken_signature(b"", "", "", "/api/v3/sendorder").is_err());
}

/// kraken-cli's known answer for the challenge: the same decode / HMAC-SHA512
/// / encode step Authent ends with.
#[test]
fn challenge_signature_matches_the_official_known_answer() {
    let secret = STANDARD.encode(value(CHALLENGE, "secret_bytes"));
    assert_eq!(
        kraken_challenge(secret.as_bytes(), &value(CHALLENGE, "challenge")).unwrap(),
        value(CHALLENGE, "signed")
    );
}
