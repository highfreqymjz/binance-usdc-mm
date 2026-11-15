//! A real `Driver` built offline: a loopback venue double
//! (`venue_double`), random fake credentials generated here, and a
//! scripted wall clock. Nothing reads or sets an environment variable and
//! nothing leaves 127.0.0.1. The server-time body is the documented
//! Check-Server-Time example (tests/fixtures/binance/serverTime.json).
//! Loopback and scripted time only: none of this is verified against the
//! live venue.
use super::*;
use crate::{
    Environment, Venue,
    venue_double::{Double, Reply, fake_credentials},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

const SERVER_TIME: &str = include_str!("../../tests/fixtures/binance/serverTime.json");
/// The documented `serverTime`.
const SERVER_MS: u64 = 1_499_827_319_559;
const TIMEOUT_MS: u64 = 1_000;
const MAXIMUM_BYTES: usize = 1 << 20;

fn binance_double() -> Double {
    Double::start(
        Venue::Binance,
        Arc::new(|request| {
            if request.method == "GET" && request.path == "/fapi/v1/time" {
                Reply::json(200, SERVER_TIME)
            } else {
                Reply::json(404, "{}")
            }
        }),
    )
}
/// A wall clock that answers exactly these readings, then fails.
fn scripted(readings: &[u64]) -> (ClockProbe, Arc<Mutex<VecDeque<u64>>>) {
    let queue = Arc::new(Mutex::new(
        readings.iter().copied().collect::<VecDeque<_>>(),
    ));
    let source = queue.clone();
    (
        ClockProbe::scripted(move || {
            source
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "scripted wall clock exhausted".to_string())
        }),
        queue,
    )
}
fn service_config() -> crate::daemon::ConfigFile {
    serde_json::from_str(include_str!("../../../../examples/binance-service.json")).unwrap()
}
fn driver_config(dir: &std::path::Path) -> Config {
    let demo: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../examples/binance-demo-execution.json"
    ))
    .unwrap();
    let mut config: Config = serde_json::from_value(demo["execution"].clone()).unwrap();
    config.authority = dir.join("authority");
    config
}
fn link(double: &Double, probe: ClockProbe, timeout_ms: u64) -> Link {
    Link {
        client: double.client(
            Environment::Demo,
            Duration::from_millis(timeout_ms),
            MAXIMUM_BYTES,
        ),
        credentials: fake_credentials(Venue::Binance),
        probe,
    }
}
fn build(
    dir: &std::path::Path,
    double: &Double,
    probe: ClockProbe,
    delivery_budget_ms: u64,
) -> Result<Driver> {
    let binding = service_config().binding;
    assert_eq!(binding.environment, Environment::Demo);
    Driver::with_claim(
        driver_config(dir),
        &binding,
        Instant::now(),
        1,
        TIMEOUT_MS,
        MAXIMUM_BYTES,
        delivery_budget_ms,
        None,
        std::sync::Arc::new(crate::registry::default_registry()),
        link(double, probe, TIMEOUT_MS),
    )
}
fn from_env_calls() -> u64 {
    crate::auth::FROM_ENV_CALLS.with(std::cell::Cell::get)
}
/// Every request the double saw was the unsigned server-time query.
fn only_unsigned_server_time(double: &Double, expected: usize) {
    let seen = double.requests.lock().unwrap().clone();
    assert_eq!(seen.len(), expected, "{seen:?}");
    for request in seen {
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("GET", "/fapi/v1/time")
        );
        assert!(!request.query.contains("signature"), "{}", request.query);
        assert!(!request.headers.contains_key("x-mbx-apikey"));
        assert_eq!(request.headers["host"], "demo-fapi.binance.com");
    }
}

/// Startup on loopback with fake credentials: the one clock query goes
/// through the injected client and is timed by the injected wall clock
/// (sent 500 ms, received 600 ms before the documented server time + 59),
/// so the measured offset is exactly -41..59 ms. Unverified live.
#[test]
fn a_loopback_driver_passes_the_startup_clock_check_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let double = binance_double();
    let calls = from_env_calls();
    let (probe, left) = scripted(&[SERVER_MS - 59, SERVER_MS + 41]);
    let driver = build(dir.path(), &double, probe, 500).unwrap();
    assert_eq!(from_env_calls(), calls, "the driver read the environment");
    only_unsigned_server_time(&double, 1);
    assert!(left.lock().unwrap().is_empty());
    assert!(driver.clock_check.as_ref().is_some_and(|c| !c.tripped()));
    assert!(driver.term >= 1);
    assert!(dir.path().join("authority").exists());
}

/// The startup check refuses with the measured values, and before the
/// driver takes authority: a delivery budget below the 100 ms round trip
/// plus margin, an offset past `server_uncertainty_ms`, a client that does
/// not match the binding's timeout. Loopback, unverified live.
#[test]
fn a_loopback_driver_refuses_measured_clock_faults_before_taking_authority_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let double = binance_double();
    let calls = from_env_calls();

    let (probe, _) = scripted(&[SERVER_MS - 59, SERVER_MS + 41]);
    let refused = build(dir.path(), &double, probe, 150).err().unwrap();
    assert!(refused.contains("delivery_budget_ms (150)"), "{refused}");
    assert!(
        refused.contains("round trip to the venue (100 ms)"),
        "{refused}"
    );

    // Local clock 2.5 s behind the venue: offset 2459..2559 ms.
    let (probe, _) = scripted(&[SERVER_MS - 2_559, SERVER_MS - 2_459]);
    let refused = build(dir.path(), &double, probe, 500).err().unwrap();
    assert_eq!(
        refused,
        "server clock offset 2459..2559 ms exceeds server_uncertainty_ms 1000"
    );
    only_unsigned_server_time(&double, 2);

    let (probe, _) = scripted(&[]);
    let refused = Driver::with_claim(
        driver_config(dir.path()),
        &service_config().binding,
        Instant::now(),
        1,
        TIMEOUT_MS,
        MAXIMUM_BYTES,
        500,
        None,
        std::sync::Arc::new(crate::registry::default_registry()),
        link(&double, probe, TIMEOUT_MS / 2),
    )
    .err()
    .unwrap();
    assert!(refused.contains("does not match"), "{refused}");
    only_unsigned_server_time(&double, 2);

    assert!(!dir.path().join("authority").exists());
    assert_eq!(from_env_calls(), calls);
}

/// `Driver::check_clock` wiring, driver level: a due measurement is
/// admitted through the request budget (`admit_stream`), sent through the
/// driver's own client, booked by `finish_stream` with the response's hash,
/// and judged; an in-bounds offset leaves the halt clear and lets a
/// reconciliation clear it, an out-of-bounds one latches
/// `SERVER_CLOCK_HALT` and stops a reconciliation from clearing it. Due
/// times are injected (`now`); nothing sleeps for the interval. Loopback,
/// unverified live.
#[test]
fn check_clock_admits_sends_books_and_judges_through_the_driver_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let double = binance_double();
    let (probe, readings) = scripted(&[SERVER_MS - 59, SERVER_MS + 41]);
    let mut driver = build(dir.path(), &double, probe, 500).unwrap();

    let mut service = service_config();
    // The example carries no `public_read` cost (it runs no execution);
    // the clock query is admitted as one.
    let costs = &mut service.core.requests.command_costs;
    let query = costs[mm_core::service::Kind::Query.cost_key()].clone();
    costs.insert(mm_core::service::Kind::PublicRead.cost_key().into(), query);
    let mut engine = Engine::create(
        &dir.path().join("core.wal"),
        service.core.clone(),
        MAXIMUM_BYTES,
    )
    .unwrap();
    service.binding.bind_engine(&mut engine).unwrap();
    let mut session = Session::new(service.binding.clone(), &engine).unwrap();
    // The bootstrap proof a first tick would commit, as if that tick had
    // run an hour ago: its windows and drain are over, so admission does not
    // wait for real time to pass.
    let wall = crate::rest::system_wall_ms().unwrap();
    let then = wall - 3_600_000;
    let time = TimeRange {
        lower_ms: then - driver.config.server_uncertainty_ms,
        upper_ms: then + driver.config.server_uncertainty_ms + driver.config.maximum_admission_ms,
    };
    let proof = crate::bootstrap::prepare(&engine, &driver.config.bootstrap, time).unwrap();
    crate::bootstrap::commit(&mut engine, &proof).unwrap();
    driver.bootstrap_proof = Some(proof);
    driver.bootstrapped = true;

    let interval = Duration::from_millis(driver.config.clock_check_interval_ms);
    let started = Instant::now();
    let measure = |driver: &mut Driver,
                   engine: &mut Engine,
                   session: &mut Session,
                   due: Instant,
                   sent: u64,
                   received: u64| {
        readings.lock().unwrap().extend([sent, received]);
        let before = engine.state().last_service_id;
        driver.check_clock(engine, session, due, wall).unwrap();
        let id = engine.state().last_service_id;
        assert_eq!(id, before + 1, "the measurement was not admitted");
        assert!(engine.state().services[&id].evidence_hash.is_none());
        // The worker thread answers; poll until it is booked.
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.state().services[&id].evidence_hash.is_none() {
            assert!(Instant::now() < deadline, "measurement never booked");
            std::thread::sleep(Duration::from_millis(1));
            driver.check_clock(engine, session, due, wall).unwrap();
        }
        assert_eq!(
            engine.state().services[&id].evidence_hash.as_deref(),
            Some(crate::hash(SERVER_TIME.as_bytes()).as_str())
        );
        assert!(readings.lock().unwrap().is_empty());
        // Not due again at the same instant.
        driver.check_clock(engine, session, due, wall).unwrap();
        assert_eq!(engine.state().last_service_id, id);
    };

    // Not yet due: nothing is admitted or sent.
    driver
        .check_clock(&mut engine, &mut session, started, wall)
        .unwrap();
    assert_eq!(engine.state().last_service_id, 0);
    only_unsigned_server_time(&double, 1);

    // In bounds: -41..59 ms.
    measure(
        &mut driver,
        &mut engine,
        &mut session,
        started + interval,
        SERVER_MS - 59,
        SERVER_MS + 41,
    );
    only_unsigned_server_time(&double, 2);
    let halt = crate::clock_check::SERVER_CLOCK_HALT;
    assert!(!engine.state().halted.contains(halt));
    assert!(session.clears_clock_halt_on_reconcile());

    // The host clock was stepped 1.5 s ahead: offset -1541..-1441 ms.
    measure(
        &mut driver,
        &mut engine,
        &mut session,
        started + interval * 2,
        SERVER_MS + 1_441,
        SERVER_MS + 1_541,
    );
    only_unsigned_server_time(&double, 3);
    assert!(engine.state().halted.contains(halt));
    assert!(driver.clock_check.as_ref().unwrap().tripped());
    assert!(!session.clears_clock_halt_on_reconcile());
}
