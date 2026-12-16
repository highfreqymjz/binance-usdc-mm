//! Independent process takeover. Fences the old owner before forking its WAL;
//! a restarted watchdog resumes its emergency WAL, and its driver cannot post
//! or amend.
use crate::{
    Result,
    daemon::{ConfigFile, Report},
    driver::Clock,
};
use mm_core::{engine::Engine, fencing::Authority};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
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
    let path = PathBuf::from("/proc/self/exe");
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
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(readiness_path(&self.authority, ".watchdog.lock"))
            .map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        match lock.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {}
            Ok(()) => return Err(format!("{WATCHDOG_UNAVAILABLE}: process lock is free")),
            Err(error) => return Err(format!("{WATCHDOG_UNAVAILABLE}: {error}")),
        }
        verify_lock(&lock, &self.authority).map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        let path = readiness_path(&self.authority, ".watchdog.ready");
        let bytes = read_published(&path, open_ready(&path)?)?;
        let heartbeat: Heartbeat =
            serde_json::from_slice(&bytes).map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        // Date the observation after any replacement read.
        let read = crate::driver::Clock::sample_epoch(&sample.epoch)?;
        if sample.lower_ns > sample.upper_ns || read.lower_ns < sample.upper_ns {
            return Err(format!("{WATCHDOG_UNAVAILABLE}: regressive heartbeat read clock"));
        }
        self.check_heartbeat(&heartbeat, lease, &read, write_budget_ns)?;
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
fn open_ready(path: &Path) -> Result<File> {
    OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path).map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))
}

// Publication renames a locked inode over the old one before releasing
// the previous lock. Discard a raced read entirely. Only a distinct inode
// can supply a second proof, and it must itself remain locked after I/O.
fn read_published(path: &Path, mut ready: File) -> Result<Vec<u8>> {
    let metadata = |file: &File| file.metadata().map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"));
    let mut replaced = false;
    loop {
        let held = metadata(&ready)?;
        if !held.is_file() {
            return Err(format!("{WATCHDOG_UNAVAILABLE}: invalid heartbeat file"));
        }
        let mut bytes = Vec::new();
        (&ready).take(READINESS_BYTES + 1).read_to_end(&mut bytes)
            .map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        if bytes.len() as u64 > READINESS_BYTES {
            return Err(format!("{WATCHDOG_UNAVAILABLE}: oversized heartbeat"));
        }
        // During rename the previous inode can still be locked. Only
        // accept the named, singly linked file at the observation cut.
        let live = match ready.try_lock_shared() {
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(error) => return Err(format!("{WATCHDOG_UNAVAILABLE}: {error}")),
            Ok(()) => false,
        };
        let named = std::fs::symlink_metadata(path)
            .map_err(|e| format!("{WATCHDOG_UNAVAILABLE}: {e}"))?;
        if !named.is_file() || named.nlink() != 1 {
            return Err(format!("{WATCHDOG_UNAVAILABLE}: invalid heartbeat identity"));
        }
        if (named.dev(), named.ino()) != (held.dev(), held.ino()) {
            if replaced {
                return Err(format!("{WATCHDOG_UNAVAILABLE}: heartbeat changed during reread"));
            }
            ready = open_ready(path)?;
            replaced = true;
            continue;
        }
        if live && held.nlink() == 1 { return Ok(bytes); }
        return Err(format!("{WATCHDOG_UNAVAILABLE}: heartbeat publisher is gone"));
    }
}

#[test]
fn publication_race_requires_live_replacement() {
    let dir = std::env::temp_dir().join(format!("mm-readiness-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("ready");
    let next = dir.join("next");
    std::fs::write(&path, b"old").unwrap();
    let old = open_ready(&path).unwrap();
    let other = open_ready(&path).unwrap();
    assert!(read_published(&path, open_ready(&path).unwrap()).is_err());
    let mut writer = File::create_new(&next).unwrap();
    writer.try_lock().unwrap();
    writer.write_all(b"new").unwrap();
    std::fs::rename(&next, &path).unwrap();
    assert_eq!(read_published(&path, old).unwrap(), b"new");
    drop(writer);
    assert!(read_published(&path, other).is_err());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

fn verify_lock(file: &File, authority: &Path) -> Result<()> {
    let held = file.metadata().map_err(|e| e.to_string())?;
    let named = std::fs::symlink_metadata(readiness_path(authority, ".watchdog.lock"))
        .map_err(|e| e.to_string())?;
    if !held.is_file() || held.nlink() != 1 || !named.is_file()
        || (held.dev(), held.ino()) != (named.dev(), named.ino())
    {
        return Err("watchdog lifetime lock replaced or aliased".into());
    }
    Ok(())
}

struct ReadinessWriter {
    proof: Readiness,
    lock: File,
    published: Option<(File, Heartbeat)>,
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
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(readiness_path(&proof.authority, ".watchdog.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|e| format!("another watchdog owns readiness: {e}"))?;
        verify_lock(&lock, &proof.authority)?;
        Ok(Self {
            proof,
            lock,
            published: None,
            validity_ns,
        })
    }
    fn publish(
        &mut self,
        primary: &mm_core::fencing::Lease,
        sample: &mm_core::fencing::ClockSample,
        preflight: Preflight,
    ) -> Result<()> {
        verify_lock(&self.lock, &self.proof.authority)?;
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
        // Poll takeover on every turn. Replacing a locked file with
        // exactly the same coverage only creates fsync load and read races.
        // No extension of a lease or preflight is inferred from this cache.
        if let Some((file, old)) = &self.published
            && old.primary == *primary
            && old.preflight_started_ns == preflight.started_ns
            && old.preflight_valid_until_ns == preflight.valid_until_ns
            && old.valid_until_ns == heartbeat.valid_until_ns
            && old.valid_until_ns > sample.upper_ns
        {
            let held = file.metadata().map_err(|e| e.to_string())?;
            let path = readiness_path(&self.proof.authority, ".watchdog.ready");
            if std::fs::symlink_metadata(path).is_ok_and(|named| {
                named.is_file() && named.nlink() == 1
                    && (named.dev(), named.ino()) == (held.dev(), held.ino())
            }) {
                return Ok(());
            }
        }
        let bytes = serde_json::to_vec(&heartbeat).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > READINESS_BYTES {
            return Err("oversized watchdog heartbeat".into());
        }
        let temporary = readiness_path(&self.proof.authority, ".watchdog.next");
        let mut options = OpenOptions::new();
        match std::fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove stale watchdog heartbeat: {e}")),
        }
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| format!("lock watchdog heartbeat: {e}"))?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        verify_lock(&self.lock, &self.proof.authority)?;
        std::fs::rename(
            &temporary,
            readiness_path(&self.proof.authority, ".watchdog.ready"),
        )
        .map_err(|e| e.to_string())?;
        self.published = Some((file, heartbeat));
        Ok(())
    }
    fn invalidate(&mut self) {
        self.published = None;
        if verify_lock(&self.lock, &self.proof.authority).is_err() { return; }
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
    ) -> Result<Self> {
        let (request, requests) = std::sync::mpsc::sync_channel::<Preflight>(1);
        let (results, result) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("watchdog-preflight".into())
            .spawn(move || {
                // Frames already authenticated after the same checkpoint are
                // not read again: a full read from a ten-minute-old checkpoint
                // outlasted the proof's lease on Tokyo Live and withdrew a
                // live watchdog's readiness.
                let mut bound = None;
                while let Ok(preflight) = requests.recv() {
                    let checked = Engine::advance_recovery_bound(
                        &source,
                        maximum_record_bytes,
                        mm_core::journal::TailPolicy::RepairTorn,
                        maximum_records,
                        bound.take(),
                    )
                    .map(|advanced| bound = Some(advanced))
                    .and_then(|()| storage_ready(&emergency_wal, false));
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
fn storage_ready(path: &Path, resume_emergency: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if resume_emergency {
        let file = OpenOptions::new().read(true).write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path).map_err(|e| e.to_string())?;
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("emergency WAL is not a regular file".into());
        }
    } else {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("inspect emergency destination: {e}")),
            Ok(_) => return Err("emergency destination occupied during primary monitoring".into()),
        }
    }
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?.as_nanos();
    let probe = parent.join(format!(".watchdog-storage-{}-{nonce}", std::process::id()));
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
    Engine::verify_recovery_bound(
        path,
        maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
        maximum_records,
    )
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
    config.binding.check_bound_state(&state)
}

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
) -> Result<Outcome> {
    // Before the wait for the primary's lease: a SIGTERM or SIGINT while
    // waiting ends the watchdog without a takeover (`signals`).
    crate::signals::install()?;
    let stop = crate::signals::requested();
    config.validate_protection()?;
    let configuration_hash = configuration_hash(&config)?;
    let maximum_source_records = config.execution.scheduling.watchdog_maximum_source_records;
    if emergency_wal == config.core_wal {
        return Err("watchdog requires bounded independent emergency storage".into());
    }
    let emergency_stop_file = emergency_wal.with_extension("stop");
    if emergency_stop_file.try_exists().map_err(|e| format!("inspect emergency stop file: {e}"))? {
        return Err("remove existing stop file before starting service".into());
    }
    let credentials = crate::auth::Credentials::from_env()?;
    let primary_execution = &config.execution;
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
    // Valid for one lease, still capped by the primary lease and the
    // preflight proof it states. Half a lease (1 s) was shorter than the
    // observed publication interval plus the primary's write budget, so
    // the primary judged a live watchdog unavailable about 40% of the time.
    let mut readiness = ReadinessWriter::start(
        readiness,
        primary_execution
            .lease_ms
            .checked_mul(1_000_000)
            .ok_or("watchdog readiness interval overflow")?,
    )?;
    let resume_emergency = emergency_wal
        .try_exists()
        .map_err(|e| format!("inspect emergency core WAL: {e}"))?;
    if !resume_emergency {
        primary_readable(&config, maximum_source_records)?;
    }
    storage_ready(&emergency_wal, resume_emergency)?;
    if resume_emergency {
        let state = Engine::inspect_state(
            &emergency_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
        config.binding.check_bound_state(&state)?;
        if !state.halted.contains(mm_core::engine::WATCHDOG_TAKEOVER_HALT) {
            return Err("emergency ledger has no watchdog takeover identity".into());
        }
    }
    let execution = &mut config.execution;
    execution.owner = format!("{}/watchdog", execution.owner);
    execution.emergency_only = true;
    let owner = execution.owner.clone();
    let lease_ns = execution
        .lease_ms
        .checked_mul(1_000_000)
        .ok_or("lease overflow")?;
    let clock = Clock {
        origin: Instant::now(),
        base_ns: 0,
        epoch: execution.clock_epoch.clone(),
    };
    let authority = Authority::open(&execution.authority, config.maximum_record_bytes)?;
    let preflight_worker = if resume_emergency {
        None
    } else {
        Some(PreflightWorker::start(
            config.core_wal.clone(),
            config.maximum_record_bytes,
            maximum_source_records,
            emergency_wal.clone(),
        )?)
    };
    let mut preflight = None::<Preflight>;
    let mut preflight_pending = false;
    let mut next_preflight_ns = 0;
    // A local capability observation can never be kept alive indefinitely by
    // repeated lease heartbeats. A single bounded worker rechecks at lease/3;
    // its proof expires one lease after the check started, not after completion.
    readiness.invalidate();
    let preflight_interval_ns = lease_ns / 3;
    let poll_interval = Duration::from_nanos(preflight_interval_ns)
        .min(Duration::from_millis(execution.scheduling.delivery_margin_ms));
    let term = loop {
        if stop.load(std::sync::atomic::Ordering::SeqCst)
            || emergency_stop_file.exists()
        {
            return Ok(Outcome {
                source_torn_tail: None,
                took_over: false,
                report: None,
            });
        }
        let turn = Instant::now();
        let mut wait = poll_interval;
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
                    .checked_add(preflight_interval_ns)
                    .ok_or("watchdog preflight interval overflow")?;
            }
        }
        if preflight_worker.is_some() && !preflight_pending {
            wait = wait.min(Duration::from_nanos(next_preflight_ns.saturating_sub(sample.lower_ns)));
        }
        if preflight.is_some_and(|proof| sample.upper_ns >= proof.valid_until_ns) {
            preflight = None;
            readiness.invalidate();
        }
        match authority.inspect() {
            Ok(lease) => {
                // inspect may have raced a renewal. Date the observation
                // at completion, without extending the preflight proof.
                let observed = clock.fencing_sample()?;
                if observed.lower_ns < sample.upper_ns || observed.lower_ns < lease.last_lower_ns {
                    return Err("watchdog lease observation clock regressed".into());
                }
                let sample = observed;
                if lease.epoch != sample.epoch {
                    return Err("watchdog clock epoch differs from primary".into());
                }
                if lease.term != 0 && lease.owner != primary_owner && lease.owner != owner {
                    return Err("authority belongs to a different deployment owner".into());
                }
                if resume_emergency && lease.owner != owner {
                    // A primary must not resume trading against a stale emergency
                    // ledger. Resolve the previous takeover before reauthorization.
                    return Err(
                        "existing emergency ledger blocks a new primary watchdog session".into(),
                    );
                }
                if sample.lower_ns < lease.valid_until_ns
                    && lease.owner == primary_owner
                    && let Some(proof) = preflight
                    && sample.upper_ns < proof.valid_until_ns
                {
                    if let Err(reason) = readiness.publish(&lease, &sample, proof) {
                        // A heartbeat storage failure must withdraw new-risk
                        // coverage without terminating the takeover loop.
                        readiness.invalidate();
                        preflight = None;
                        eprintln!("watchdog heartbeat withheld: {reason}");
                    }
                }
                if sample.lower_ns < lease.valid_until_ns {
                    wait = wait.min(Duration::from_nanos(lease.valid_until_ns - sample.lower_ns));
                } else {
                    verify_lock(&readiness.lock, &readiness.proof.authority)?;
                    match authority.takeover(&owner, &sample, lease_ns, &lease) {
                        Ok(Some(next)) => break next.term,
                        Ok(None) => continue,
                        Err(error) if error.starts_with("authority currently held") => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(error) if error.starts_with("authority currently held") => {}
            Err(error) => return Err(error),
        }
        std::thread::sleep(wait.saturating_sub(turn.elapsed()));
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
        let (engine, torn_tail) = Engine::fork_recovery_with_policy(
            &config.core_wal,
            &emergency_wal,
            config.maximum_record_bytes,
            maximum_source_records,
            config.wal_tail_policy,
            || {
                if last_renew.elapsed().as_nanos() >= u128::from(preflight_interval_ns) {
                    // Checkpoint decoding or sync may outlast a lease.
                    // Reclaim only this unchanged term before continuing.
                    authority.reclaim(&owner, term, &clock.fencing_sample()?, lease_ns)?;
                    last_renew = Instant::now();
                }
                Ok(())
            },
            // Keep the term locked through the WAL link and directory sync.
            |state| {
                config.binding.check_bound_state(state)?;
                verify_lock(&readiness.lock, &readiness.proof.authority)?;
                authority.guard(&owner, term, &clock.fencing_sample()?, 0)
            },
        )?;
        if let Some(tail) = &torn_tail {
            eprintln!(
                "watchdog fork left out a torn source tail: {}",
                serde_json::to_string(tail).map_err(|e| e.to_string())?
            );
        }
        drop(engine);
        torn_tail
    };
    config.stop_file = emergency_stop_file;
    config.core_wal = emergency_wal;
    config.control_socket = None;
    let report = crate::daemon::run_claimed(config, true, Some(term))?;
    Ok(Outcome {
        source_torn_tail,
        took_over: true,
        report: Some(report),
    })
}

#[test]
fn heartbeat_must_fit_the_window_after_reading() {
    use mm_core::fencing::{ClockSample, Lease};
    let readiness = Readiness {
        authority: PathBuf::new(), configuration_hash: "c".into(), binding_hash: "b".into(),
        credential_hash: "k".into(), executable_hash: "x".into(),
    };
    let primary = Lease { epoch: "clock".into(), term: 2, owner: "primary".into(),
        last_lower_ns: 100, valid_until_ns: 170 };
    let mut heartbeat = Heartbeat {
        schema: 2, configuration_hash: "c".into(), binding_hash: "b".into(),
        credential_hash: "k".into(), executable_hash: "x".into(),
        process_id: std::process::id().checked_add(1).unwrap(), primary: primary.clone(),
        observed_ns: 112, preflight_started_ns: 90, preflight_valid_until_ns: 150, valid_until_ns: 135,
    };
    let sample = |t| ClockSample { epoch: "clock".into(), lower_ns: t, upper_ns: t };
    assert!(readiness.check_heartbeat(&heartbeat, &primary, &sample(110), 10).is_err());
    assert!(readiness.check_heartbeat(&heartbeat, &primary, &sample(115), 10).is_ok());
    assert!(readiness.check_heartbeat(&heartbeat, &primary, &sample(125), 10).is_err());
    heartbeat.primary.term = 1;
    assert!(readiness.check_heartbeat(&heartbeat, &primary, &sample(115), 10).is_err());
}
