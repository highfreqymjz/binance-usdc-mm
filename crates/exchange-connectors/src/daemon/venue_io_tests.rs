//! The service's execution driver reached through an injected `VenueIo`: a
//! loopback venue double, random fake credentials and a scripted wall
//! clock. The whole service setup runs (validation, egress arming, WALs,
//! the cooldown gate) before the driver's startup clock check. Nothing
//! reads or sets an environment variable. The server-time body is the
//! documented Check-Server-Time example. Loopback only, not verified
//! against the live venue.
use super::*;
use crate::{
    driver::{ClockProbe, Link},
    venue_double::{Double, Reply, fake_credentials},
};
use std::collections::VecDeque;

const SERVER_TIME: &str = include_str!("../../tests/fixtures/binance/serverTime.json");
const SERVER_MS: u64 = 1_499_827_319_559;

fn binance_execution(dir: &Path) -> ConfigFile {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../../examples/binance-service.json")).unwrap();
    let demo: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../archive/kraken/examples/kraken-demo-execution.json"
    ))
    .unwrap();
    // The Binance example runs no execution. Take from the Kraken
    // execution example the exit capabilities it declares, and
    for contract in ["/binding/contract", "/core/contract"] {
        let capabilities = &mut v.pointer_mut(contract).unwrap()["capabilities"];
        capabilities["cancel"] = true.into();
        capabilities["reduce_only_limit"] = true.into();
    }
    // Its execution, timing and request budget, which pass the service's
    // validation together.
    v["execution"] = demo["execution"].clone();
    v["execution"]["authority"] = dir.join("authority").to_str().unwrap().into();
    // A Binance recovery cycle reads more than a Kraken one: fewer cycles
    // fit the request budget, and shorter ones keep health_ttl_ms valid.
    v["execution"]["recovery"]["refresh_ms"] = 1_400.into();
    v["execution"]["recovery"]["maximum_cycle_ms"] = 1_000.into();
    for key in [
        "private",
        "timeout_ms",
        "ping_interval_ms",
        "silence_timeout_ms",
    ] {
        v[key] = demo[key].clone();
    }
    for key in ["requests", "safety_policy"] {
        v["core"][key] = demo["core"][key].clone();
    }
    // A Binance stream worker also has its listen key and depth snapshot
    // admitted.
    for kind in ["public_read", "listen_key"] {
        v["core"]["requests"]["command_costs"][kind] = serde_json::json!({"account": 1});
    }
    v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = dir.join("stop").to_str().unwrap().into();
    serde_json::from_value(v).unwrap()
}
fn double() -> Arc<Double> {
    Arc::new(Double::start(
        crate::Venue::Binance,
        Arc::new(|request| {
            if request.method == "GET" && request.path == "/fapi/v1/time" {
                Reply::json(200, SERVER_TIME)
            } else {
                Reply::json(404, "{}")
            }
        }),
    ))
}
fn loopback_io(double: Arc<Double>, readings: &[u64]) -> VenueIo {
    let readings = Arc::new(Mutex::new(
        readings.iter().copied().collect::<VecDeque<_>>(),
    ));
    VenueIo::injected(move |binding, timeout, maximum_bytes| {
        let readings = readings.clone();
        Ok(Link {
            client: double.client(binding.environment, timeout, maximum_bytes),
            credentials: fake_credentials(binding.venue),
            probe: ClockProbe::scripted(move || {
                readings
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| "scripted wall clock exhausted".to_string())
            }),
        })
    })
}
fn from_env_calls() -> u64 {
    crate::auth::FROM_ENV_CALLS.with(std::cell::Cell::get)
}

/// The service's startup clock check runs on the injected link and refuses
/// with the measured offset; no authority is taken and only the unsigned
/// server-time query was sent. Loopback, unverified live.
#[test]
fn the_service_driver_measures_the_clock_through_the_injected_io_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let double = double();
    let calls = from_env_calls();
    let refused = run_stoppable(
        binance_execution(dir.path()),
        false,
        None,
        None,
        Arc::new(crate::registry::AdapterRegistry::new()),
        None,
        &wall_ns,
        None,
        // Local clock 2.5 s behind the venue: offset 2459..2559 ms.
        loopback_io(double.clone(), &[SERVER_MS - 2_559, SERVER_MS - 2_459]),
    )
    .err()
    .unwrap();
    assert_eq!(
        refused,
        "server clock offset 2459..2559 ms exceeds server_uncertainty_ms 1000"
    );
    let seen = double.requests.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].path, "/fapi/v1/time");
    assert!(!seen[0].headers.contains_key("x-mbx-apikey"));
    assert!(!dir.path().join("authority").exists());
    assert_eq!(from_env_calls(), calls, "the service read the environment");
}

/// With an in-bounds offset (-41..59 ms) the service's driver starts on the
/// injected link and takes authority; the run then ends on the missing
/// stream adapter. Loopback, unverified live.
#[test]
fn the_service_driver_starts_on_the_injected_io_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let double = double();
    let calls = from_env_calls();
    let result = run_stoppable(
        binance_execution(dir.path()),
        false,
        None,
        None,
        Arc::new(crate::registry::AdapterRegistry::new()),
        None,
        &wall_ns,
        None,
        loopback_io(double.clone(), &[SERVER_MS - 59, SERVER_MS + 41]),
    );
    // No stream adapter is registered: the workers end at once.
    assert_eq!(
        result.err().unwrap(),
        "stream worker exhausted; service remains recovery-locked"
    );
    let seen = double.requests.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].path, "/fapi/v1/time");
    assert!(!seen[0].headers.contains_key("x-mbx-apikey"));
    assert!(dir.path().join("authority").exists());
    assert_eq!(from_env_calls(), calls, "the service read the environment");
}
