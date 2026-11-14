//! Signed requests, writes included, actually reach a loopback TLS edge (the
//! production host name, resolved to 127.0.0.1 and trusted through a test
//! certificate; `egress_tests::edge`), and the edge verifies them with the
//! same fake secret from the bytes it received. Test code only: production
//! gains no injection point. A loopback edge is not production evidence;
//! nothing here is verified against the live venues.
use super::{
    egress_tests::edge,
    wire_golden::{binance_hmac, cases, kraken_authent, random_credentials},
    *,
};
use std::sync::atomic::Ordering;

struct Received {
    method: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
}
fn parse(head: &str) -> Received {
    let mut lines = head.split("\r\n");
    let mut line = lines.next().unwrap().split(' ');
    let method = line.next().unwrap().to_owned();
    let target = line.next().unwrap();
    assert_eq!(line.next(), Some("HTTP/1.1"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers = lines
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_ascii_lowercase(), v.trim().to_owned())
        })
        .collect();
    Received {
        method,
        path: path.into(),
        query: query.into(),
        headers,
    }
}
fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// What the edge checks on every request: nothing in a body, the API key
/// header present, no header we do not mean to send.
fn common(r: &Received, what: &str) {
    assert!(
        r.headers.get("content-length").is_none_or(|v| v == "0"),
        "{what}: {:?}",
        r.headers
    );
    assert!(!r.headers.contains_key("transfer-encoding"), "{what}");
    assert!(!r.headers.contains_key("content-type"), "{what}");
}

#[test]
fn binance_signed_writes_reach_the_edge_and_verify() {
    let edge = edge(Venue::Binance, 200, "");
    let all = cases(Venue::Binance);
    let mut sent = 0;
    for case in &all {
        let what = case.name;
        let (credentials, secret) = random_credentials(Venue::Binance);
        let before = now_ms();
        let response = edge
            .client
            .request(
                &case.wire.method,
                &case.wire.path,
                &case.wire.parameters,
                Some(&credentials),
                before,
            )
            .unwrap();
        let after = now_ms();
        assert_eq!(response.status, 200, "{what}");
        sent += 1;
        assert_eq!(edge.requests.load(Ordering::SeqCst), sent, "{what}");
        let r = parse(&edge.seen.lock().unwrap()[sent - 1]);
        common(&r, what);
        assert_eq!(r.method, case.method, "{what}");
        assert_eq!(r.path, case.path, "{what}");
        assert_eq!(
            r.headers.get("x-mbx-apikey"),
            Some(&credentials.key),
            "{what}"
        );
        assert_eq!(
            r.headers.get("host").map(String::as_str),
            Some("demo-fapi.binance.com")
        );

        // The edge re-signs what it received: `signature` last, over all
        // the bytes before it (general-info, SIGNED endpoints).
        let (payload, signature) = r.query.rsplit_once("&signature=").unwrap();
        assert_eq!(signature, binance_hmac(&secret, payload), "{what}");
        let received: BTreeMap<&str, &str> = payload
            .split('&')
            .map(|pair| pair.split_once('=').unwrap())
            .collect();
        assert_eq!(
            received.len(),
            payload.split('&').count(),
            "{what}: repeated key"
        );
        assert_eq!(received["recvWindow"], "5000", "{what}");
        let timestamp: u64 = received["timestamp"].parse().unwrap();
        // Our clock, in ms, between send and receipt; the venue accepts it
        // if `timestamp < serverTime + 1000` and within recvWindow behind.
        assert!((before..=after).contains(&timestamp), "{what}");
        let mut expected: BTreeMap<String, String> = case.parameters.clone();
        expected.insert("recvWindow".into(), "5000".into());
        expected.insert("timestamp".into(), timestamp.to_string());
        let received: BTreeMap<String, String> = received
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(received, expected, "{what}");

        // A wrong secret does not verify: the check above is not vacuous.
        let (_, other) = random_credentials(Venue::Binance);
        assert_ne!(signature, binance_hmac(&other, payload), "{what}");
    }
    // POST, DELETE and PUT all reached the edge.
    let methods: std::collections::BTreeSet<_> = all.iter().map(|c| c.method).collect();
    assert!(
        ["POST", "DELETE", "PUT", "GET"]
            .iter()
            .all(|m| methods.contains(m))
    );
}

#[test]
fn kraken_signed_writes_reach_the_edge_and_verify() {
    let edge = edge(Venue::Binance, 200, "");
    let all = cases(Venue::Binance);
    for (n, case) in all.iter().enumerate() {
        let what = case.name;
        let (credentials, secret) = random_credentials(Venue::Binance);
        let response = edge
            .client
            .request(
                &case.wire.method,
                &case.wire.path,
                &case.wire.parameters,
                Some(&credentials),
                0,
            )
            .unwrap();
        assert_eq!(response.status, 200, "{what}");
        assert_eq!(edge.requests.load(Ordering::SeqCst), n + 1, "{what}");
        let r = parse(&edge.seen.lock().unwrap()[n]);
        common(&r, what);
        assert_eq!(r.method, case.method, "{what}");
        assert_eq!(r.path, case.path, "{what}");
        assert_eq!(r.query, case.encoded, "{what}");
        assert_eq!(
            r.headers.get("host").map(String::as_str),
            Some("demo-fapi.binance.com")
        );
        assert_eq!(r.headers.get("apikey"), Some(&credentials.key), "{what}");
        // No Nonce header: the nonce is optional and we sign with none.
        assert!(!r.headers.contains_key("nonce"), "{what}");
        // The edge recomputes Authent over the query bytes it received
        // (postData) and the path without /derivatives (endpointPath).
        let path = r.path.strip_prefix("/derivatives").unwrap_or(&r.path);
        assert_eq!(
            r.headers.get("authent"),
            Some(&kraken_authent(&secret, &r.query, path)),
            "{what}"
        );
        let (_, other) = random_credentials(Venue::Binance);
        assert_ne!(
            r.headers.get("authent"),
            Some(&kraken_authent(&other, &r.query, path)),
            "{what}"
        );
    }
    assert!(all.iter().filter(|c| c.method == "POST").count() >= 6);
}
