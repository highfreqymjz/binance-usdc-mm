//! Environment-proxy refusal. Own test binary: `set_var` is process-global and
//! unsafe in Rust 2024, so everything runs inside one sequential test.
use exchange_connectors::{Environment, Venue, network, rest::Client};
use std::{net::TcpListener, time::Duration};

const VARIABLES: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

fn client() -> exchange_connectors::Result<Client> {
    Client::new(
        Venue::Kraken,
        Environment::Demo,
        Duration::from_millis(500),
        4096,
    )
}

#[test]
fn any_proxy_variable_refuses_before_dns_or_connect() {
    // A listener standing in for the proxy: any accepted connection means a
    // request was routed through the environment proxy.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    for name in VARIABLES {
        // SAFETY: this binary has a single test and no other thread reads the
        // environment while it runs.
        unsafe {
            for other in VARIABLES {
                std::env::remove_var(other);
            }
            std::env::set_var(name, &url);
        }
        let refusal = client().err().unwrap_or_else(|| {
            panic!("{name}: REST client was created under an environment proxy")
        });
        assert!(refusal.contains(name), "{refusal}");
        assert!(!refusal.contains(&url), "proxy value leaked: {refusal}");
        // Defence in depth: even if a client were built, its agent has no proxy.
        assert!(
            network::agent_config(Duration::from_secs(1))
                .proxy()
                .is_none(),
            "{name}: REST agent picked up the environment proxy"
        );
        let refusal = network::reject_proxy_environment().unwrap_err();
        assert!(refusal.contains(name), "{refusal}");
        // Refused locally: no DNS for the venue and nothing reaches the proxy.
        let refusal = network::public_get(
            "demo-futures.kraken.com",
            "/derivatives/api/v3/instruments",
            Duration::from_millis(500),
            4096,
        )
        .unwrap_err();
        assert!(refusal.contains(name), "{refusal}");
        let refusal = network::connect(
            "demo-futures.kraken.com",
            "/ws/v1",
            Duration::from_millis(500),
            4096,
        )
        .err()
        .unwrap();
        assert!(matches!(&refusal, network::ConnectError::Refused(r) if r.contains(name)));
        assert_eq!(network::reconnect_delay(Some(&refusal), 0), None);
        let state = tempfile::tempdir().unwrap();
        assert!(network::Egress::new().arm(state.path()).is_err());
        assert!(
            proxy.accept().is_err(),
            "{name}: a connection reached the environment proxy"
        );
    }
    unsafe {
        for name in VARIABLES {
            std::env::remove_var(name);
        }
        // An empty value is "unset"; NO_PROXY alone never routes anything.
        std::env::set_var("HTTPS_PROXY", "");
        std::env::set_var("NO_PROXY", "localhost,127.0.0.1");
        std::env::set_var("no_proxy", "localhost");
    }
    network::reject_proxy_environment().unwrap();
    client().unwrap();
    let state = tempfile::tempdir().unwrap();
    network::Egress::new().arm(state.path()).unwrap();
}
