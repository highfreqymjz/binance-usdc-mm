//! T08, local part: an open-loop replay of recorded market frame arrival
//! times into the real service (`daemon::run_stoppable`, the real `Driver`,
//! full core and evidence WALs) against the Binance double. Run in a release
//! build:
//!
//! ```text
//! MM_BENCH_SCHEDULE=<offsets file> cargo test --release --locked \
//!   -p exchange-connectors --lib -- --ignored --nocapture \
//!   driver_e2e_tests::bench::bench_replay_recorded_arrivals_unverified_live
//! ```
//!
//! The offsets file lists one arrival offset (ns from the first frame) per
//! line, lines starting with `#` ignored; it is extracted from a recorded
//! Binance USD-M feed (`kraken-census/l2/server-bn`: the receive times of
//! one symbol's `depth@100ms` and `bookTicker` frames) by a script outside
//! the repository. Each offset becomes one Binance depth frame of the double at
//! that time after the start of the replay (open loop: the service's pace
//! never delays the next frame). Only the arrival times are recorded; the
//! frames' content is the double's fixed book. Without the variable the
//! double's own 50 ms cadence is used, and the output says so.
//!
//! Printed (one JSON line): latency distributions (P50, P99, P99.9, max)
//! of frame arrival to its application in the core WAL, frame arrival to
//! the model's decision record, the decision (or deadman request) to the
//! write's attempt record, the attempt to the write's arrival at the
//! double (ms resolution, through the run log's paired clocks), and for
//! each order the frame its decision was taken on to its attempt and to its
//! arrival at the double; WAL batch
//! fsyncs per drained ingress batch; the largest batch (a lower bound of
//! the queue depth); the deadline exceedances and overloads recorded; and
//! the records received and shed (an overloaded public backlog is dropped
//! and resubscribed).
//!
//! NOT VERIFIED AGAINST THE LIVE VENUE. Numbers from the machine it runs
//! on; a laptop's are not acceptance evidence for the target host.
use super::*;
use crate::venue_double::binance::DepthSchedule;

fn quantiles(mut v: Vec<u64>) -> serde_json::Value {
    if v.is_empty() {
        return serde_json::json!({"count": 0});
    }
    v.sort_unstable();
    let at = |q: f64| v[(((v.len() - 1) as f64) * q).round() as usize];
    serde_json::json!({
        "count": v.len(),
        "p50_us": at(0.5) / 1_000,
        "p99_us": at(0.99) / 1_000,
        "p999_us": at(0.999) / 1_000,
        "max_us": v[v.len() - 1] / 1_000,
    })
}

#[test]
#[ignore = "benchmark: run in a release build with MM_BENCH_SCHEDULE"]
fn bench_replay_recorded_arrivals_unverified_live() {
    let schedule_path = std::env::var_os("MM_BENCH_SCHEDULE").map(PathBuf::from);
    let (offsets, source): (Vec<u64>, String) = match &schedule_path {
        Some(path) if path.exists() => {
            let text = std::fs::read_to_string(path).unwrap();
            let header = text
                .lines()
                .find(|l| l.starts_with('#'))
                .unwrap_or("")
                .to_owned();
            (
                text.lines()
                    .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
                    .map(|l| l.trim().parse().unwrap())
                    .collect(),
                format!(
                    "{} sha256 {} ({header})",
                    path.display(),
                    crate::hash(text.as_bytes())
                ),
            )
        }
        _ => (
            vec![],
            "no recording: the double's own 50 ms depth cadence".into(),
        ),
    };
    let span_ns = offsets.last().copied().unwrap_or(30_000_000_000);
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = quoting_config(dir.path(), BID_TICKS);
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    let started_ms = wall_ms();
    if !offsets.is_empty() {
        run.venue.state.lock().unwrap().depth_schedule = Some(DepthSchedule {
            start: Instant::now(),
            offsets_ns: Arc::new(offsets.clone()),
            next: 0,
        });
    }
    let end = Instant::now() + Duration::from_nanos(span_ns) + Duration::from_secs(1);
    // Longer than `wait_with`'s bound: the service must stay up throughout.
    while Instant::now() < end {
        assert!(
            !run.handle.as_ref().unwrap().is_finished(),
            "service ended during the replay\n{}",
            run.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let finished = run.finish();
    let sent = finished
        .venue
        .state
        .lock()
        .unwrap()
        .depth_schedule
        .as_ref()
        .map_or(0, |s| s.next);
    // The core WAL as the run left it.
    let rows = mm_core::journal::Journal::reader_with_policy(
        &finished.config.core_wal,
        finished.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    let lines = runlog_lines(finished.dir.path());
    // Wall ms to the service clock, from the run log's paired readings.
    let mut offsets_wall: Vec<i128> = lines
        .iter()
        .filter_map(|l| {
            Some(
                i128::from(l["wall_ms"].as_u64()?) * 1_000_000 - i128::from(l["mono_ns"].as_u64()?),
            )
        })
        .collect();
    offsets_wall.sort_unstable();
    let wall_to_mono = offsets_wall[offsets_wall.len() / 2];
    let replay_from_ns = i128::from(started_ms) * 1_000_000 - wall_to_mono;
    let mut applied = vec![];
    let mut decided = vec![];
    let mut admitted = vec![];
    let mut attempts: Vec<(String, u64)> = vec![];
    let mut last_receive: Option<u64> = None;
    let mut last_trigger: Option<u64> = None;
    // The receive time of the frame the latest decision was taken on, and
    // for each order attempt that frame's receive time (frame to send).
    let mut decided_on: Option<u64> = None;
    let mut order_frames: Vec<Option<u64>> = vec![];
    let mut frame_to_attempt = vec![];
    for row in &rows {
        let p = &row.payload;
        if let Some(e) = p.get("EvidenceApplied") {
            let source = e["frame"]["source"].as_str().unwrap_or("");
            if source.starts_with("private") {
                continue;
            }
            let receive = e["frame"]["receive_ns"].as_u64().unwrap();
            let at = e["applied_ns"].as_u64().unwrap();
            if i128::from(receive) >= replay_from_ns {
                applied.push(at.saturating_sub(receive));
            }
            last_receive = Some(receive);
        } else if let Some(d) = p.get("ContinuousDecision") {
            let time = d["delivered"]["time"].as_f64().unwrap_or(0.0);
            let at = (time * 1e9) as u64;
            if let Some(receive) = last_receive
                && i128::from(receive) >= replay_from_ns
            {
                decided.push(at.saturating_sub(receive));
            }
            decided_on = last_receive;
            last_trigger = Some(at);
        } else if let Some(a) = p.get("Attempt") {
            let at = a["now_ns"].as_u64().unwrap();
            if let Some(t) = last_trigger {
                admitted.push(at.saturating_sub(t));
            }
            let frame = decided_on.filter(|r| i128::from(*r) >= replay_from_ns);
            if let Some(receive) = frame {
                frame_to_attempt.push(at.saturating_sub(receive));
            }
            order_frames.push(frame);
            attempts.push(("order".into(), at));
        } else if let Some(a) = p.get("DeadmanRequested") {
            last_trigger = a["now_ns"].as_u64();
        } else if let Some(a) = p.get("ServiceAttempt")
            && a["kind"] == "Deadman"
        {
            let at = a["now_ns"].as_u64().unwrap();
            attempts.push(("deadman".into(), at));
        }
    }
    // Attempt to arrival at the double, in order of each kind.
    let log = finished.venue.log();
    let arrivals = |path: &str| -> Vec<u64> {
        log.iter()
            .filter(|l| l.path == path && l.method == "POST")
            .map(|l| u64::try_from(i128::from(l.at_ms) * 1_000_000 - wall_to_mono).unwrap_or(0))
            .collect()
    };
    // Frame arrival to the order's arrival at the double (ms resolution).
    let frame_to_venue: Vec<u64> = order_frames
        .iter()
        .zip(arrivals("/fapi/v1/order"))
        .filter_map(|(frame, arrival)| Some(arrival.saturating_sub((*frame)?)))
        .collect();
    let mut left = vec![];
    for (kind, path) in [
        ("order", "/fapi/v1/order"),
        ("deadman", "/fapi/v1/countdownCancelAll"),
    ] {
        let sent: Vec<u64> = attempts
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, t)| *t)
            .collect();
        for (attempt, arrival) in sent.iter().zip(arrivals(path)) {
            if i128::from(*attempt) >= replay_from_ns {
                left.push(arrival.saturating_sub(*attempt));
            }
        }
    }
    let batches: Vec<&serde_json::Value> = lines
        .iter()
        .filter(|l| l["reason"] == "ingress_batch")
        .collect();
    let sum = |field: &str| -> u64 {
        batches
            .iter()
            .map(|l| l["values"][field].as_u64().unwrap_or(0))
            .sum()
    };
    let deadline = lines
        .iter()
        .filter(|l| {
            matches!(
                l["reason"].as_str(),
                Some(
                    "reconnect_delivery_deadline"
                        | "reconnect_ingress_overload"
                        | "halt_public_ingress_overload"
                        | "public_stopped_wal_reserve"
                )
            )
        })
        .count();
    let report = serde_json::json!({
        "source": source,
        "frames_scheduled": offsets.len(),
        "frames_sent": sent,
        "frames_applied_in_replay": applied.len(),
        "frame_to_applied": quantiles(applied),
        "frame_to_decision": quantiles(decided),
        "decision_or_renewal_to_attempt": quantiles(admitted),
        "frame_to_order_attempt": quantiles(frame_to_attempt),
        "frame_to_order_venue_receipt_ms_resolution": quantiles(frame_to_venue),
        "attempt_to_venue_receipt_ms_resolution": quantiles(left),
        "batches": sum("batches"),
        "batch_records": sum("records"),
        "core_fsyncs": sum("core_fsyncs"),
        "evidence_fsyncs": sum("evidence_fsyncs"),
        "fsyncs_per_batch": (sum("core_fsyncs") + sum("evidence_fsyncs")) as f64
            / sum("batches").max(1) as f64,
        "largest_batch": batches.iter().map(|l| l["values"]["max"].as_u64().unwrap_or(0)).max(),
        "deadline_exceeded": deadline,
        "clean_shutdown": finished.result.as_ref().map(|r| r.clean_shutdown).ok(),
        "records_received": finished.result.as_ref().map(|r| r.records).ok(),
        "records_shed": finished.result.as_ref().map(|r| r.shed_records).ok(),
        "build": if cfg!(debug_assertions) { "debug" } else { "release" },
    });
    println!("BENCH {report}");
}
