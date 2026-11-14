//! A stream worker that the venue throttles beyond what it waits out
//! in-process (HTTP 418, or a 429 whose Retry-After is past the in-process
//! ceiling) stops, and the process must then not be restarted automatically:
//! a restart would connect again before the venue's limit has lifted.
//! `network::exit_code` gives such a process its own exit status, which the
//! systemd units list in RestartPreventExitStatus. Scripted dials only: no
//! socket, no venue host, no credentials. One test per process, because the
//! notice is process-wide and sticky.
use exchange_connectors::{
    Environment, Venue, network,
    stream::{self, Clock, Options, Record, Restart, Tuning},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

struct TestClock {
    base: Instant,
    offset_ns: AtomicU64,
}
impl Clock for TestClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_ns.load(Ordering::SeqCst))
    }
    fn wait(&self, duration: Duration) {
        self.offset_ns.fetch_add(
            u64::try_from(duration.as_nanos()).unwrap(),
            Ordering::SeqCst,
        );
    }
}

fn run(failures: Vec<network::ConnectError>) -> (exchange_connectors::Result<()>, usize) {
    let clock = TestClock {
        base: Instant::now(),
        offset_ns: AtomicU64::new(0),
    };
    let disconnects = Mutex::new(0usize);
    let script = Mutex::new(failures.into_iter());
    let stop = Arc::new(AtomicBool::new(false));
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Binance,
        environment: Environment::Demo,
        symbol: "BTCUSDC".into(),
        timeout_ms: 5_000,
        maximum_bytes: 1 << 20,
        duration: None,
        reconnects: 100,
        private: false,
        reference: false,
        origin: clock.base,
        base_ns: 1_000_000_000,
        restart: Restart::default(),
        overload: Restart::default(),
        stop: stop.clone(),
        tuning: Default::default(),
    };
    let rest = production_client(&options);
    let result = stream::run_with_clock(
        options,
        Tuning::default(),
        &clock,
        rest,
        None,
        |_, _, _, _| match script.lock().unwrap().next() {
            Some(failure) => Err(failure),
            None => {
                stop.store(true, Ordering::SeqCst);
                Err(network::ConnectError::Transport("script ended".into()))
            }
        },
        |_, _| panic!("no connection succeeds"),
        |record: Record| {
            if record.kind == "disconnect" {
                *disconnects.lock().unwrap() += 1;
            }
            Ok(())
        },
    );
    (result, disconnects.into_inner().unwrap())
}

#[test]
fn a_throttle_the_worker_does_not_wait_out_stops_the_process_from_restarting() {
    use network::ConnectError::{Throttled, Transport};
    // Transport failures and a 429 the worker waits out in-process leave the
    // ordinary error status.
    let (result, disconnects) = run(vec![
        Transport("scripted".into()),
        Throttled {
            status: 429,
            retry_after_seconds: Some(120),
        },
        Throttled {
            status: 429,
            retry_after_seconds: None,
        },
    ]);
    result.unwrap();
    assert_eq!(disconnects, 4);
    assert!(network::throttle_stop().is_none());
    assert_eq!(network::exit_code(), 1);
    // A 429 whose Retry-After is past the in-process ceiling stops the
    // worker; the process must not restart before it.
    let (result, disconnects) = run(vec![Throttled {
        status: 429,
        retry_after_seconds: Some(7_200),
    }]);
    assert!(result.unwrap_err().contains("429"));
    assert_eq!(disconnects, 1);
    let notice = network::throttle_stop().expect("throttle stop noted");
    assert!(notice.contains("429"), "{notice}");
    assert_eq!(network::exit_code(), network::THROTTLE_STOP_EXIT);
    // An IP ban, with or without Retry-After, as well; the first notice stays.
    let (result, _) = run(vec![Throttled {
        status: 418,
        retry_after_seconds: None,
    }]);
    assert!(result.unwrap_err().contains("418"));
    assert!(network::throttle_stop().unwrap().contains("429"));
    assert_eq!(network::exit_code(), network::THROTTLE_STOP_EXIT);
}

/// The production REST client for a public session (never asked to send
/// here: the tests' dialers and snapshots stand in for the venue).
fn production_client(options: &stream::Options) -> exchange_connectors::rest::Client {
    exchange_connectors::rest::Client::new(
        options.venue,
        options.environment,
        Duration::from_millis(options.timeout_ms),
        options.maximum_bytes,
    )
    .unwrap()
}
