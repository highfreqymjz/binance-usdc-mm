//! Independent process takeover. Fences the old owner before copying its WAL;
//! emergency storage is separate and the resulting driver cannot post or amend.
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
    mut config: ConfigFile,
    emergency_wal: PathBuf,
    emergency_evidence: PathBuf,
    maximum_source_records: usize,
    duration: Option<Duration>,
) -> Result<Outcome> {
    config.validate()?;
    if maximum_source_records == 0
        || emergency_wal == config.core_wal
        || emergency_evidence == config.evidence_wal
        || emergency_wal == emergency_evidence
    {
        return Err("watchdog requires bounded independent emergency storage".into());
    }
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
        if duration.is_some_and(|d| started.elapsed() >= d) {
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
    let (mut engine, source_torn_tail) = Engine::fork_recovery_with_policy(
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
    if let Some(tail) = &source_torn_tail {
        eprintln!(
            "watchdog fork left out a torn source tail: {}",
            serde_json::to_string(tail).map_err(|e| e.to_string())?
        );
    }
    config.binding.bind_engine(&mut engine)?;
    drop(engine);
    config.stop_file = emergency_wal.with_extension("stop");
    config.core_wal = emergency_wal;
    config.evidence_wal = emergency_evidence;
    config.control_socket = None;
    // The emergency evidence log is initialized independently, with its own
    // binding proof. It cannot overwrite or truncate the primary raw journal.
    let mut evidence =
        mm_core::journal::Journal::create(&config.evidence_wal, config.maximum_record_bytes)?;
    evidence.append(&serde_json::json!({"Initialize":{"binding_hash":mm_core::joint::controller::fingerprint(&config.binding)?}}))?;
    drop(evidence);
    let remaining = duration.map(|d| d.saturating_sub(started.elapsed()));
    let report = crate::daemon::run_claimed(config, true, remaining, Some(term))?;
    Ok(Outcome {
        source_torn_tail,
        took_over: true,
        report: Some(report),
    })
}
