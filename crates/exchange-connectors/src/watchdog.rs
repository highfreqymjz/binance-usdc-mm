//! Independent process takeover. Fences the old owner before forking its WAL;
//! a restarted watchdog resumes its emergency WAL, and its driver cannot post
//! or amend.
use crate::{
    Result,
    daemon::{ConfigFile, Report},
    driver::Clock,
};
use mm_core::{engine::Engine, fencing::Authority, handoff::MonotonicClock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const READINESS_BYTES: u64 = 16 * 1024;
const MAXIMUM_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const WATCHDOG_UNAVAILABLE: &str = "independent watchdog readiness unavailable";

/// Fingerprint before changing runtime-only paths or the watchdog owner. Both
/// processes must start from the same complete, validated configuration.
pub fn configuration_hash(config: &ConfigFile) -> Result<String> {
    mm_core::joint::controller::fingerprint(config)
}
fn executable_hash() -> Result<String> {
    // On Linux current_exe can name an unlinked old image after replacement;
    // /proc/self/exe continues to identify the actual running image.
    #[cfg(target_os = "linux")]
    let path = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let path = std::env::current_exe().map_err(|e| e.to_string())?;
    let file = File::open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAXIMUM_EXECUTABLE_BYTES {
        return Err("watchdog executable identity exceeds file bounds".into());
    }
    let mut source = file.take(MAXIMUM_EXECUTABLE_BYTES + 1);
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = source.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        total += read as u64;
        hash.update(&buffer[..read]);
    }
    if total != metadata.len() {
        return Err("watchdog executable changed during identity check".into());
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn readiness_path(authority: &Path, suffix: &str) -> PathBuf {
    let mut path = authority.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}
#[derive(Clone)]
pub(crate) struct Readiness {
    authority: PathBuf,
    configuration_hash: String,
    binding_hash: String,
    credential_hash: String,
    executable_hash: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Heartbeat {
    schema: u32,
    configuration_hash: String,
    binding_hash: String,
    credential_hash: String,
    executable_hash: String,
    process_id: u32,
    primary: mm_core::fencing::Lease,
    observed_ns: u64,
    preflight_started_ns: u64,
    preflight_valid_until_ns: u64,
    valid_until_ns: u64,
}
impl Readiness {
    pub(crate) fn new(
        authority: PathBuf,
        configuration_hash: String,
        binding: &crate::execution::Binding,
        credentials: &crate::auth::Credentials,
    ) -> Result<Self> {
        if configuration_hash.len() != 64
            || !configuration_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("watchdog configuration fingerprint missing".into());
        }
        // Equal API keys alone do not prove the independent process has the
        // matching signing secret. Only the digest is stored, never material.
        let mut credential_identity = credentials.key.as_bytes().to_vec();
        credential_identity.push(0);
        credential_identity.extend_from_slice(&credentials.secret);
        let credential_hash = crate::hash(&credential_identity);
        Ok(Self {
            authority,
            configuration_hash,
            binding_hash: mm_core::joint::controller::fingerprint(binding)?,
            credential_hash,
            executable_hash: executable_hash()?,
        })
    }
    pub(crate) fn check(
        &self,
        lease: &mm_core::fencing::Lease,
        sample: &mm_core::fencing::ClockSample,
        write_budget_ns: u64,
    ) -> Result<u64> {
        // A stale record or PID is never enough: the independent process must
        // still own its lifetime lock. No authority lock is acquired here;
        // callers hold the existing Authority::guard through the socket write.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(readiness_path(&self.authority, ".watchdog.lock"))
            .map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        match lock.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {}
            Ok(()) => return Err(format!("{WATCHDOG_UNAVAILABLE}: process lock is free")),
            Err(error) => return Err(format!("{WATCHDOG_UNAVAILABLE}: {error}")),
        }
        let mut bytes = Vec::new();
        File::open(readiness_path(&self.authority, ".watchdog.ready"))
            .and_then(|f| f.take(READINESS_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        if bytes.len() as u64 > READINESS_BYTES {
            return Err(format!("{WATCHDOG_UNAVAILABLE}: oversized heartbeat"));
        }
        let heartbeat: Heartbeat =
            serde_json::from_slice(&bytes).map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        self.check_heartbeat(&heartbeat, lease, sample, write_budget_ns)?;
        Ok(heartbeat.valid_until_ns)
    }
    fn check_heartbeat(
        &self,
        heartbeat: &Heartbeat,
        lease: &mm_core::fencing::Lease,
        sample: &mm_core::fencing::ClockSample,
        write_budget_ns: u64,
    ) -> Result<()> {
        let end = sample
            .upper_ns
            .checked_add(write_budget_ns)
            .ok_or("watchdog readiness deadline overflow")?;
        if heartbeat.schema != 2
            || heartbeat.configuration_hash != self.configuration_hash
            || heartbeat.binding_hash != self.binding_hash
            || heartbeat.credential_hash != self.credential_hash
            || heartbeat.executable_hash != self.executable_hash
            || heartbeat.process_id == 0
            || heartbeat.process_id == std::process::id()
            || heartbeat.primary.epoch != lease.epoch
            || heartbeat.primary.term != lease.term
            || heartbeat.primary.owner != lease.owner
            || heartbeat.primary.valid_until_ns > lease.valid_until_ns
            || heartbeat.observed_ns < heartbeat.primary.last_lower_ns
            || heartbeat.observed_ns > sample.lower_ns
            || heartbeat.preflight_started_ns > heartbeat.observed_ns
            || heartbeat.preflight_valid_until_ns <= heartbeat.preflight_started_ns
            || sample.epoch != lease.epoch
            || sample.lower_ns > sample.upper_ns
            || heartbeat.valid_until_ns > heartbeat.primary.valid_until_ns
            || heartbeat.valid_until_ns > heartbeat.preflight_valid_until_ns
            || end >= heartbeat.valid_until_ns
        {
            return Err(format!(
                "{WATCHDOG_UNAVAILABLE}: stale or mismatched heartbeat"
            ));
        }
        Ok(())
    }
}
struct ReadinessWriter {
    proof: Readiness,
    _lock: File,
    validity_ns: u64,
}
impl ReadinessWriter {
    fn start(proof: Readiness, validity_ns: u64) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(readiness_path(&proof.authority, ".watchdog.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|e| format!("another watchdog owns readiness: {e}"))?;
        Ok(Self {
            proof,
            _lock: lock,
            validity_ns,
        })
    }
    fn publish(
        &self,
        primary: &mm_core::fencing::Lease,
        sample: &mm_core::fencing::ClockSample,
        preflight: Preflight,
    ) -> Result<()> {
        let heartbeat = Heartbeat {
            schema: 2,
            configuration_hash: self.proof.configuration_hash.clone(),
            binding_hash: self.proof.binding_hash.clone(),
            credential_hash: self.proof.credential_hash.clone(),
            executable_hash: self.proof.executable_hash.clone(),
            process_id: std::process::id(),
            primary: primary.clone(),
            observed_ns: sample.lower_ns,
            preflight_started_ns: preflight.started_ns,
            preflight_valid_until_ns: preflight.valid_until_ns,
            valid_until_ns: sample
                .lower_ns
                .checked_add(self.validity_ns)
                .ok_or("watchdog readiness time overflow")?
                .min(primary.valid_until_ns)
                .min(preflight.valid_until_ns),
        };
        let bytes = serde_json::to_vec(&heartbeat).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > READINESS_BYTES {
            return Err("oversized watchdog heartbeat".into());
        }
        let temporary = readiness_path(&self.proof.authority, ".watchdog.next");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        std::fs::rename(
            &temporary,
            readiness_path(&self.proof.authority, ".watchdog.ready"),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
    fn invalidate(&self) {
        match std::fs::remove_file(readiness_path(&self.proof.authority, ".watchdog.ready")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // The already bounded heartbeat will expire. Losing the ability
            // to remove it must not stop lease monitoring or emergency work.
            Err(error) => {
                eprintln!("could not remove watchdog readiness; bounded proof expires: {error}")
            }
        }
    }
}
#[derive(Clone, Copy)]
struct Preflight {
    started_ns: u64,
    valid_until_ns: u64,
}
struct PreflightWorker {
    request: std::sync::mpsc::SyncSender<Preflight>,
    result: std::sync::mpsc::Receiver<(Preflight, Result<()>)>,
}
impl PreflightWorker {
    fn start(
        source: PathBuf,
        maximum_record_bytes: usize,
        maximum_records: usize,
        emergency_wal: PathBuf,
        emergency_evidence: PathBuf,
    ) -> Result<Self> {
        let (request, requests) = std::sync::mpsc::sync_channel::<Preflight>(1);
        let (results, result) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("watchdog-preflight".into())
            .spawn(move || {
                while let Ok(preflight) = requests.recv() {
                    let checked =
                        primary_within_bound(&source, maximum_record_bytes, maximum_records)
                            .and_then(|()| storage_ready(&emergency_wal))
                            .and_then(|()| storage_ready(&emergency_evidence));
                    if results.send((preflight, checked)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("start watchdog preflight worker: {e}"))?;
        Ok(Self { request, result })
    }
}
/// Exercise the independent emergency storage before advertising readiness.
/// The small probe is distinct from the WAL; an empty WAL would falsely mean
/// a previous takeover exists. This is a local capability check, not proof of
/// future venue reachability or successful cancellation.
fn storage_ready(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if path.exists() {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("emergency WAL is not a regular file".into());
        }
    }
    let probe = parent.join(format!(".watchdog-storage-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&probe).map_err(|e| e.to_string())?;
    let checked = file
        .write_all(b"watchdog storage readiness\n")
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string());
    drop(file);
    let removed = std::fs::remove_file(&probe).map_err(|e| e.to_string());
    checked?;
    removed?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}
fn primary_within_bound(
    path: &Path,
    maximum_record_bytes: usize,
    maximum_records: usize,
) -> Result<()> {
    // Validate the retained chain's frames and takeover record bound. Complete
    // checkpoint/state/binding reconstruction is checked separately at startup.
    // A concurrently appended partial frame is not damaged or made durable.
    let mut records = mm_core::journal::Journal::reader_with_policy(
        path,
        maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )?;
    for (index, record) in records.by_ref().enumerate() {
        if index >= maximum_records {
            return Err("primary WAL exceeds watchdog takeover bound".into());
        }
        record?;
    }
    Ok(())
}
fn primary_readable(config: &ConfigFile, maximum_records: usize) -> Result<()> {
    primary_within_bound(
        &config.core_wal,
        config.maximum_record_bytes,
        maximum_records,
    )?;
    let state = Engine::inspect_state(
        &config.core_wal,
        config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )?;
    config.binding.check_state(&state)
}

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
    let configuration_hash = configuration_hash(&config)?;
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
    if !resume_emergency {
        primary_readable(&config, maximum_source_records)?;
    }
    storage_ready(&emergency_wal)?;
    storage_ready(&emergency_evidence)?;
    let credentials = crate::auth::Credentials::from_env(config.binding.venue)?;
    let primary_execution = config
        .execution
        .as_ref()
        .ok_or("watchdog requires explicit execution/fencing policy")?;
    if primary_execution.emergency_only {
        return Err("watchdog requires the primary configuration".into());
    }
    let primary_owner = primary_execution.owner.clone();
    let readiness = Readiness::new(
        primary_execution.authority.clone(),
        configuration_hash,
        &config.binding,
        &credentials,
    )?;
    let readiness = ReadinessWriter::start(
        readiness,
        primary_execution
            .lease_ms
            .checked_mul(500_000)
            .ok_or("watchdog readiness interval overflow")?,
    )?;
    if resume_emergency {
        let state = Engine::inspect_state(
            &emergency_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
        config.binding.check_state(&state)?;
        if !state.halted.contains("watchdog_takeover") {
            return Err("emergency ledger has no watchdog takeover identity".into());
        }
        // Existing raw evidence must also be a readable initialized journal.
        let mut evidence = mm_core::journal::Journal::reader_with_policy(
            &emergency_evidence,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
        let first = evidence
            .next()
            .ok_or("emergency evidence initialization missing")??;
        if first.payload["Initialize"]["binding_hash"].as_str()
            != Some(mm_core::joint::controller::fingerprint(&config.binding)?.as_str())
        {
            return Err("emergency evidence binding differs".into());
        }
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
    let preflight_worker = if resume_emergency {
        None
    } else {
        Some(PreflightWorker::start(
            config.core_wal.clone(),
            config.maximum_record_bytes,
            maximum_source_records,
            emergency_wal.clone(),
            emergency_evidence.clone(),
        )?)
    };
    let mut preflight = None::<Preflight>;
    let mut preflight_pending = false;
    let mut next_preflight_ns = 0;
    // A local capability observation can never be kept alive indefinitely by
    // repeated lease heartbeats. A single bounded worker rechecks at lease/3;
    // its proof expires one lease after the check started, not after completion.
    readiness.invalidate();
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
        if let Some(worker) = &preflight_worker {
            match worker.result.try_recv() {
                Ok((checked, Ok(()))) => {
                    preflight_pending = false;
                    preflight = Some(checked);
                }
                Ok((_, Err(reason))) => {
                    preflight_pending = false;
                    preflight = None;
                    readiness.invalidate();
                    eprintln!("watchdog readiness withheld: {reason}");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("watchdog preflight worker stopped".into());
                }
            }
            if !preflight_pending && sample.lower_ns >= next_preflight_ns {
                let check = Preflight {
                    started_ns: sample.lower_ns,
                    valid_until_ns: sample
                        .lower_ns
                        .checked_add(lease_ns)
                        .ok_or("watchdog preflight validity overflow")?,
                };
                worker
                    .request
                    .try_send(check)
                    .map_err(|e| format!("schedule watchdog preflight: {e}"))?;
                preflight_pending = true;
                next_preflight_ns = sample
                    .lower_ns
                    .checked_add((lease_ns / 3).max(1))
                    .ok_or("watchdog preflight interval overflow")?;
            }
        }
        if preflight.is_some_and(|proof| sample.upper_ns >= proof.valid_until_ns) {
            preflight = None;
            readiness.invalidate();
        }
        match authority.inspect() {
            Ok(lease) => {
                if lease.epoch != sample.epoch {
                    return Err("watchdog clock epoch differs from primary".into());
                }
                if lease.owner == primary_owner && resume_emergency {
                    // A primary must not resume trading against a stale emergency
                    // ledger. Resolve the previous takeover before reauthorization.
                    return Err(
                        "existing emergency ledger blocks a new primary watchdog session".into(),
                    );
                }
                if sample.lower_ns < lease.valid_until_ns
                    && lease.owner == primary_owner
                    && let Some(proof) = preflight
                {
                    readiness.publish(&lease, &sample, proof)?;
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
    readiness.invalidate();
    drop(preflight_worker);
    // The old term can no longer pass readiness after takeover. Keep the
    // lifetime lock so a second watchdog cannot claim this emergency ledger.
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

#[cfg(test)]
mod readiness_tests {
    use super::*;
    fn fixture() -> (Readiness, Heartbeat, mm_core::fencing::ClockSample) {
        let lease = mm_core::fencing::Lease {
            epoch: "boot-1".into(),
            term: 7,
            owner: "primary".into(),
            valid_until_ns: 1000,
            last_lower_ns: 10,
        };
        let proof = Readiness {
            authority: PathBuf::from("unused"),
            configuration_hash: "a".repeat(64),
            binding_hash: "b".repeat(64),
            credential_hash: "c".repeat(64),
            executable_hash: "e".repeat(64),
        };
        let heartbeat = Heartbeat {
            schema: 2,
            configuration_hash: proof.configuration_hash.clone(),
            binding_hash: proof.binding_hash.clone(),
            credential_hash: proof.credential_hash.clone(),
            executable_hash: proof.executable_hash.clone(),
            process_id: std::process::id().wrapping_add(1).max(1),
            primary: lease,
            observed_ns: 20,
            preflight_started_ns: 15,
            preflight_valid_until_ns: 200,
            valid_until_ns: 200,
        };
        let sample = mm_core::fencing::ClockSample {
            epoch: "boot-1".into(),
            lower_ns: 25,
            upper_ns: 30,
        };
        (proof, heartbeat, sample)
    }
    #[test]
    fn readiness_requires_current_term_identity_independent_process_and_bounded_time() {
        let (proof, mut heartbeat, sample) = fixture();
        let mut lease = heartbeat.primary.clone();
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 100)
                .is_ok()
        );
        lease.term += 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 100)
                .is_err()
        );
        lease.term -= 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 170)
                .is_err()
        );
        heartbeat.configuration_hash = "d".repeat(64);
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 100)
                .is_err()
        );
        heartbeat.configuration_hash = proof.configuration_hash.clone();
        heartbeat.executable_hash = "f".repeat(64);
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 100)
                .is_err()
        );
        heartbeat.executable_hash = proof.executable_hash.clone();
        heartbeat.process_id = std::process::id();
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 100)
                .is_err()
        );
    }
    #[test]
    fn readiness_cannot_outlive_the_observed_primary_lease_or_come_from_the_future() {
        let (proof, mut heartbeat, sample) = fixture();
        let lease = heartbeat.primary.clone();
        heartbeat.valid_until_ns = lease.valid_until_ns + 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 1)
                .is_err()
        );
        heartbeat.valid_until_ns = 200;
        heartbeat.observed_ns = sample.lower_ns + 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &lease, &sample, 1)
                .is_err()
        );
    }
    #[test]
    fn existing_heartbeat_is_not_ready_after_independent_lock_is_released() {
        let directory = tempfile::tempdir().unwrap();
        let (mut proof, heartbeat, sample) = fixture();
        proof.authority = directory.path().join("authority");
        let lock_path = readiness_path(&proof.authority, ".watchdog.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock_path)
            .unwrap();
        lock.try_lock().unwrap();
        std::fs::write(
            readiness_path(&proof.authority, ".watchdog.ready"),
            serde_json::to_vec(&heartbeat).unwrap(),
        )
        .unwrap();
        assert!(proof.check(&heartbeat.primary, &sample, 100).is_ok());
        drop(lock);
        assert!(proof.check(&heartbeat.primary, &sample, 100).is_err());
    }
    #[test]
    fn preflight_deadline_cannot_be_extended_by_heartbeat_renewal() {
        let (proof, mut heartbeat, sample) = fixture();
        heartbeat.preflight_valid_until_ns = heartbeat.valid_until_ns - 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &heartbeat.primary, &sample, 1)
                .is_err()
        );
        heartbeat.preflight_valid_until_ns = 200;
        heartbeat.preflight_started_ns = heartbeat.observed_ns + 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &heartbeat.primary, &sample, 1)
                .is_err()
        );
        heartbeat.preflight_started_ns = 15;
        heartbeat.schema = 1;
        assert!(
            proof
                .check_heartbeat(&heartbeat, &heartbeat.primary, &sample, 1)
                .is_err()
        );
    }
    #[test]
    fn later_wal_growth_exceeds_the_same_takeover_bound() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("primary.wal");
        let mut journal = mm_core::journal::Journal::create(&path, 4096).unwrap();
        journal
            .append(&serde_json::json!({"fixed_protocol_record": 1}))
            .unwrap();
        assert!(primary_within_bound(&path, 4096, 1).is_ok());
        journal
            .append(&serde_json::json!({"fixed_protocol_record": 2}))
            .unwrap();
        assert!(
            primary_within_bound(&path, 4096, 1)
                .unwrap_err()
                .contains("takeover bound")
        );
    }
}
