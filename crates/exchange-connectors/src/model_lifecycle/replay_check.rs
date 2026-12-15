//! Offline acceptance on a copied Trader state directory (package F).
//! Not part of the service: compiled only for tests and run by hand:
//!   MM_REPLAY_CONFIG=<local-config.json> cargo test --release -p exchange-connectors \
//!     replay_check -- --ignored --nocapture
//! Opens the copied Core WAL, forms the learning statistics the way the
//! Trader does at start, waits for the background solve, installs its release
//! through the ordinary Core events and decides at the head.
use super::*;
use std::time::{Duration, Instant};

fn peak_rss_mib() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    // macOS reports bytes, Linux KiB.
    let raw = usage.ru_maxrss as f64;
    if cfg!(target_os = "macos") { raw / 1048576.0 } else { raw / 1024.0 }
}

#[test]
#[ignore = "offline acceptance on a copied state directory"]
fn replay_check() {
    let path = std::env::var("MM_REPLAY_CONFIG").expect("MM_REPLAY_CONFIG");
    let limit = std::env::var("MM_REPLAY_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(3600u64);
    let config = crate::daemon::load(std::path::Path::new(&path), 1 << 20).expect("config");
    let opened = Instant::now();
    let resumed = Engine::resume_with_handback(
        &config.core_wal, config.maximum_record_bytes, config.wal_tail_policy, None,
    ).expect("resume");
    let mut engine = resumed.engine;
    config.binding.bind_engine(&mut engine).expect("bind");
    println!("RESUME {:.1}s head {:?} rss {:.0} MiB", opened.elapsed().as_secs_f64(),
        engine.committed_watermark(), peak_rss_mib());
    let started = Instant::now();
    let mut host = host::Host::start(Arc::new(config.clone()), &mut engine).expect("host");
    println!("FORMED {:.1}s {} rss {:.0} MiB", started.elapsed().as_secs_f64(),
        host.status().formed, peak_rss_mib());
    let cost = host.status().cost;
    println!("OBSERVE records {} mean {:.1}us max {:.1}us", cost.observed_records,
        cost.observe_total_ns as f64 / cost.observed_records.max(1) as f64 / 1e3,
        cost.observe_maximum_ns as f64 / 1e3);
    let now_ns = engine.state().clock_ns;
    let deadline = Instant::now() + Duration::from_secs(limit);
    let mut last_report = Instant::now();
    let mut seen_solves = 0;
    let mut publication = None;
    while Instant::now() < deadline {
        match host.tick(&mut engine) {
            Ok(Some(release)) => { publication = Some(release); }
            Ok(None) => {}
            Err(reason) => { println!("TICK ERROR {reason}"); break; }
        }
        let status = host.status();
        if status.solves != seen_solves {
            seen_solves = status.solves;
            println!("SOLVE #{} {:.1}s error {:?} snapshot {:.1}ms rss {:.0} MiB published {}",
                status.solves, status.cost.last_solve_ns.unwrap_or(0) as f64 / 1e9,
                status.last_solve_error, status.cost.last_snapshot_ns.unwrap_or(0) as f64 / 1e6,
                peak_rss_mib(),
                publication.as_ref().map_or("none".to_string(), |p: &Arc<learner::Publication>|
                    format!("model {} control {}", &p.model_sha256[..12], p.snapshot.is_some())));
            if publication.as_ref().is_some_and(|p| p.snapshot.is_some()) { break; }
        }
        if let Some(failure) = &status.failure { println!("LEARNING FAILURE {failure}"); break; }
        if last_report.elapsed() > Duration::from_secs(60) {
            last_report = Instant::now();
            println!("WAIT fit {} solve {} solves {} rss {:.0} MiB", status.fit_running,
                status.solve_running, status.solves, peak_rss_mib());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let Some(publication) = publication else { println!("RESULT no publication"); return; };
    if engine.state().model.is_none() {
        let through = publication.model.market.memory_initialization.as_ref().map(|i| i.through.clone())
            .or_else(|| publication.model.market.memory_initialization_bound.as_ref().map(|b| b.through.clone()));
        let cut = through.and_then(|t| mm_core::journal::parse_hex(&t.chain_sha256)
            .and_then(|hash| engine.state_sequence_at(t.sequence, &hash)));
        println!("INSTALL MODEL {:?}", engine.install_model(publication.model.clone(), now_ns, cut));
    } else {
        println!("SWITCH MODEL {:?}", engine.switch_model(publication.model.clone(), None, now_ns));
    }
    if let Some(snapshot) = &publication.snapshot {
        println!("INSTALL CONTROL covers {} {:?}", snapshot.covers(now_ns),
            engine.install_control(snapshot.clone(), now_ns));
    }
    for round in 0..20 {
        let started = Instant::now();
        let decided = resource_pressure::with_solver_memory(|| engine.state().decide(now_ns, resource_pressure::check_solver_memory));
        let elapsed = started.elapsed();
        match decided {
            Ok(record) if round == 0 => println!("DECIDE {:.2}ms {}", elapsed.as_secs_f64() * 1e3,
                serde_json::to_string(&record.decision).unwrap_or_default()),
            Ok(_) => println!("DECIDE {:.2}ms", elapsed.as_secs_f64() * 1e3),
            Err(reason) => { println!("DECIDE ERROR {:.2}ms {reason}", elapsed.as_secs_f64() * 1e3); break; }
        }
    }
    println!("DONE rss {:.0} MiB", peak_rss_mib());
}
