//! Independent process takeover. Fences the old owner before forking its WAL;
//! a restarted watchdog resumes its emergency WAL, and its driver cannot post
//! or amend.
use crate::{
    Result,
    daemon::{ConfigFile, Report},
    driver::Clock,
};
use mm_core::{engine::Engine, fencing::Authority, handoff::MonotonicClock};
use serde::Serialize;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
#[derive(Serialize)]
pub struct Outcome {
    /// Incomplete final record of the primary core WAL left out of the fork.
    pub source_torn_tail: Option<mm_core::journal::TornTail>,
    pub took_over: bool,
    pub report: Option<Report>,
}
pub fn run(
    config: ConfigFile,
    emergency_wal: PathBuf,
    emergency_evidence: PathBuf,
    maximum_source_records: usize,
    duration: Option<Duration>,
) -> Result<Outcome> {
    // Before the wait for the primary's lease: a SIGTERM or SIGINT while
    // waiting ends the watchdog without a takeover (`signals`).
    crate::signals::install()?;
    run_until(
        config,
        emergency_wal,
        emergency_evidence,
        maximum_source_records,
        duration,
        crate::signals::requested(),
    )
}
/// `run`, stopped while it waits for the primary's lease by `stop` (the
/// flag the signal handler sets; tests pass their own). Once the lease is
/// taken the takeover runs as the service, whose production entry reads the
/// handler's flag itself.
fn run_until(
    mut config: ConfigFile,
    emergency_wal: PathBuf,
    emergency_evidence: PathBuf,
    maximum_source_records: usize,
    duration: Option<Duration>,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Outcome> {
    config.validate()?;
    if maximum_source_records == 0
        || emergency_wal == config.core_wal
        || emergency_evidence == config.evidence_wal
        || emergency_wal == emergency_evidence
    {
        return Err("watchdog requires bounded independent emergency storage".into());
    }
    let emergency_core_exists = emergency_wal
        .try_exists()
        .map_err(|e| format!("inspect emergency core WAL: {e}"))?;
    let emergency_evidence_exists = emergency_evidence
        .try_exists()
        .map_err(|e| format!("inspect emergency evidence WAL: {e}"))?;
    if emergency_core_exists != emergency_evidence_exists {
        return Err(
            "incomplete watchdog state: emergency core/evidence WALs must both exist".into(),
        );
    }
    let resume_emergency = emergency_core_exists;
    let execution = config
        .execution
        .as_mut()
        .ok_or("watchdog requires explicit execution/fencing policy")?;
    execution.owner = format!("{}/watchdog", execution.owner);
    execution.emergency_only = true;
    let owner = execution.owner.clone();
    let lease_ns = execution
        .lease_ms
        .checked_mul(1_000_000)
        .ok_or("lease overflow")?;
    let mut clock = Clock {
        origin: Instant::now(),
        base_ns: 0,
        epoch: execution.clock_epoch.clone(),
    };
    let started = Instant::now();
    let authority = Authority::open(&execution.authority, config.maximum_record_bytes)?;
    let term = loop {
        if duration.is_some_and(|d| started.elapsed() >= d)
            || stop.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Outcome {
                source_torn_tail: None,
                took_over: false,
                report: None,
            });
        }
        let sample = clock.fencing_sample()?;
        match authority.inspect() {
            Ok(lease) => {
                if lease.epoch != sample.epoch {
                    return Err("watchdog clock epoch differs from primary".into());
                }
                if sample.lower_ns >= lease.valid_until_ns {
                    match authority.acquire(&owner, &sample, lease_ns) {
                        Ok(next) => break next.term,
                        Err(error) if error.starts_with("authority currently held") => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(error) if error.starts_with("authority currently held") => {}
            Err(error) => return Err(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut last_renew = Instant::now();
    let source_torn_tail = if resume_emergency {
        // A prior watchdog may have already taken over and recorded emergency
        // actions. `run_claimed` resumes that independent ledger after the
        // fresh fencing term; never fork the stale primary over it or resend
        // its unresolved commands as new intents.
        None
    } else {
        let (mut engine, torn_tail) = Engine::fork_recovery_with_policy(
            &config.core_wal,
            &emergency_wal,
            config.maximum_record_bytes,
            maximum_source_records,
            config.wal_tail_policy,
            || {
                if last_renew.elapsed().as_nanos() >= u128::from(lease_ns / 3) {
                    authority.renew(&owner, term, &clock.fencing_sample()?, lease_ns)?;
                    last_renew = Instant::now();
                }
                Ok(())
            },
        )?;
        if let Some(tail) = &torn_tail {
            eprintln!(
                "watchdog fork left out a torn source tail: {}",
                serde_json::to_string(tail).map_err(|e| e.to_string())?
            );
        }
        config.binding.bind_engine(&mut engine)?;
        drop(engine);
        torn_tail
    };
    config.stop_file = emergency_wal.with_extension("stop");
    config.core_wal = emergency_wal;
    config.evidence_wal = emergency_evidence;
    config.control_socket = None;
    // The emergency evidence log is initialized independently, with its own
    // binding proof. It cannot overwrite or truncate the primary raw journal.
    if !resume_emergency {
        let mut evidence =
            mm_core::journal::Journal::create(&config.evidence_wal, config.maximum_record_bytes)?;
        evidence.append(&serde_json::json!({"Initialize":{"binding_hash":mm_core::joint::controller::fingerprint(&config.binding)?}}))?;
        drop(evidence);
    }
    let remaining = duration.map(|d| d.saturating_sub(started.elapsed()));
    let report = crate::daemon::run_claimed(config, true, remaining, Some(term), false)?;
    Ok(Outcome {
        source_torn_tail,
        took_over: true,
        report: Some(report),
    })
}
