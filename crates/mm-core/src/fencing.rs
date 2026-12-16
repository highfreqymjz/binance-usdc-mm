//! Process-independent local authority lease. An exclusive file lock
//! serializes every lease rewrite (acquire, renewal) with each external
//! write callback, which holds the lock shared for its final check.
//! Primary and watchdog use the same file and never infer ownership from PID.
use crate::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lock {
    Shared,
    Exclusive,
}
/// Longest wait for another holder's record rewrite (a write and fsync).
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockSample {
    pub epoch: String,
    pub lower_ns: u64,
    pub upper_ns: u64,
}
impl ClockSample {
    fn validate(&self) -> Result<()> {
        if self.epoch.is_empty() || self.lower_ns > self.upper_ns {
            Err("invalid shared fencing clock".into())
        } else {
            Ok(())
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub epoch: String,
    pub term: u64,
    pub owner: String,
    pub valid_until_ns: u64,
    pub last_lower_ns: u64,
}
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    lease: Lease,
    hash: String,
}
#[derive(Clone)]
pub struct Authority {
    path: PathBuf,
    maximum_bytes: usize,
}
pub struct Guard {
    file: File,
    pub lease: Lease,
}
impl Guard {
    pub fn finish(self) {
        drop(self.file);
    }
}
impl Authority {
    pub fn create(path: &Path, epoch: String, maximum_bytes: usize) -> Result<Self> {
        if epoch.is_empty() || maximum_bytes < 256 {
            return Err("invalid authority storage configuration".into());
        }
        let authority = Self { path: path.to_owned(), maximum_bytes };
        // Initial publication must never replace a pre-existing term.
        authority.publish(&Lease {
            epoch, term: 0, owner: String::new(), valid_until_ns: 0, last_lower_ns: 0,
        }, true)?;
        Ok(authority)
    }
    pub fn open(path: &Path, maximum_bytes: usize) -> Result<Self> {
        let authority = Self {
            path: path.to_owned(),
            maximum_bytes,
        };
        let _ = authority.read_with(Lock::Shared, LOCK_WAIT)?;
        Ok(authority)
    }
    /// Open the record under `lock`. Reads and fenced writes share the
    /// lock, so the watchdog's polling never refuses the primary's sends
    /// and neither refuses the other's check; only an acquire or renewal
    /// (record rewrite and fsync) excludes them. `wait` bounds how long a
    /// caller whose decision stays conservative under a later read (a
    /// read, renewal or acquire on an earlier clock sample) waits for a
    /// rewrite to finish; a fenced write never waits, its deadline was
    /// computed from the sample it was given.
    fn read_with(&self, lock: Lock, wait: std::time::Duration) -> Result<(File, Lease)> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(lock == Lock::Exclusive)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(|e| e.to_string())?;
        let started = std::time::Instant::now();
        loop {
            let attempt = match lock {
                Lock::Shared => file.try_lock_shared(),
                Lock::Exclusive => file.try_lock(),
            };
            match attempt {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err("authority currently held: lock busy".into()),
                Err(e) => return Err(format!("authority lock failed: {e}")),
            }
        }
        // An opener can wait on the old inode while a renewal publishes
        // the next one. Never authorize a socket write from a detached file.
        let locked = file.metadata().map_err(|e| e.to_string())?;
        let live = std::fs::symlink_metadata(&self.path).map_err(|e| e.to_string())?;
        if (locked.dev(), locked.ino()) != (live.dev(), live.ino()) {
            return Err("authority currently held: record replaced".into());
        }
        if !locked.is_file() || !live.is_file() || locked.nlink() != 1 {
            return Err("invalid or aliased authority record".into());
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(self.maximum_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > self.maximum_bytes {
            return Err("authority record exceeds byte budget".into());
        }
        let record: Record = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let hash = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&record.lease).map_err(|e| e.to_string())?)
        );
        if hash != record.hash {
            return Err("authority record checksum mismatch; external recovery required".into());
        }
        let lease = record.lease;
        if lease.epoch.is_empty() || (lease.term == 0 && (!lease.owner.is_empty()
            || lease.valid_until_ns != 0 || lease.last_lower_ns != 0))
            || (lease.term != 0 && (lease.owner.is_empty() || lease.valid_until_ns <= lease.last_lower_ns))
        {
            return Err("invalid authority owner, term or validity interval".into());
        }
        Ok((file, lease))
    }
    fn publish(&self, lease: &Lease, initialize: bool) -> Result<()> {
        let hash = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(lease).map_err(|e| e.to_string())?)
        );
        let bytes = serde_json::to_vec(&Record {
            lease: lease.clone(),
            hash,
        })
        .map_err(|e| e.to_string())?;
        if bytes.len() > self.maximum_bytes {
            return Err("authority record byte budget exceeded".into());
        }
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut name = self.path.as_os_str().to_owned();
        name.push(if initialize { ".initial" } else { ".next" });
        let path = PathBuf::from(name);
        // A crash can leave only the unpublished file. Lock before
        // truncation and refuse links, including aliases of the live inode.
        let mut next = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path).map_err(|e| e.to_string())?;
        next.try_lock().map_err(|e| format!("authority publication busy: {e}"))?;
        let meta = next.metadata().map_err(|e| e.to_string())?;
        let named = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.nlink() != 1 || !named.is_file()
            || (meta.dev(), meta.ino()) != (named.dev(), named.ino())
        {
            return Err("unexpected authority staging file".into());
        }
        next.set_len(0).and_then(|_| next.write_all(&bytes))
            .and_then(|_| next.sync_all()).map_err(|e| e.to_string())?;
        if initialize {
            std::fs::hard_link(&path, &self.path).map_err(|e| e.to_string())?;
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        } else {
            std::fs::rename(&path, &self.path).map_err(|e| e.to_string())?;
        }
        File::open(parent).and_then(|dir| dir.sync_all()).map_err(|e| e.to_string())
    }
    fn clock(lease: &Lease, clock: &ClockSample) -> Result<()> {
        clock.validate()?;
        if lease.epoch != clock.epoch || clock.lower_ns < lease.last_lower_ns {
            return Err("fencing clock epoch changed or regressed".into());
        }
        Ok(())
    }
    pub fn inspect(&self) -> Result<Lease> {
        let (_file, lease) = self.read_with(Lock::Shared, LOCK_WAIT)?;
        Ok(lease)
    }
    #[cfg(test)]
    fn acquire(&self, owner: &str, clock: &ClockSample, duration_ns: u64) -> Result<Lease> {
        let initial = self.inspect()?;
        self.takeover(owner, clock, duration_ns, &initial)?.ok_or_else(|| "lease changed".into())
    }

    /// Compare under the same exclusive lock that publishes the successor.
    pub fn takeover(&self, owner: &str, clock: &ClockSample, duration_ns: u64, observed: &Lease) -> Result<Option<Lease>> {
        if owner.is_empty() || duration_ns == 0 {
            return Err("invalid fencing owner/duration".into());
        }
        let (_guard, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
        if observed != &old {
            return Ok(None);
        }
        Self::clock(&old, clock)?;
        if clock.lower_ns < old.valid_until_ns {
            return Err("prior writer lease has not provably expired".into());
        }
        let next = Lease {
            epoch: old.epoch,
            term: old.term.checked_add(1).ok_or("fencing term overflow")?,
            owner: owner.into(),
            valid_until_ns: clock
                .lower_ns
                .checked_add(duration_ns)
                .ok_or("lease time overflow")?,
            last_lower_ns: clock.lower_ns,
        };
        if clock.upper_ns >= next.valid_until_ns {
            return Err("clock uncertainty exhausts lease".into());
        }
        self.publish(&next, false)?;
        Ok(Some(next))
    }
    pub fn renew(
        &self,
        owner: &str,
        term: u64,
        clock: &ClockSample,
        duration_ns: u64,
    ) -> Result<Lease> {
        let (_guard, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
        Self::clock(&old, clock)?;
        if old.owner != owner
            || old.term != term
            || clock.upper_ns >= old.valid_until_ns
            || duration_ns == 0
        {
            return Err("writer no longer owns an active lease".into());
        }
        self.extend_term(old, clock, duration_ns)
    }
    /// Extend this writer's own term after it lapsed during work that could
    /// not renew (a takeover's WAL validation). Under the exclusive lock the
    /// record must still be exactly `owner`/`term`: `acquire` is the only way
    /// another party takes the authority, and it always rewrites both, so an
    /// unchanged record proves nobody else held a term since this writer's
    /// last renewal. A lapsed writer performs no fenced write (`guard`
    /// refuses it), so resuming the same term after such an interval cannot
    /// interleave two writers. A record that another party rewrote is
    /// refused, exactly as `renew` refuses it.
    pub fn reclaim(
        &self,
        owner: &str,
        term: u64,
        clock: &ClockSample,
        duration_ns: u64,
    ) -> Result<()> {
        if owner.is_empty() || duration_ns == 0 {
            return Err("invalid fencing owner/duration".into());
        }
        let (_guard, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
        Self::clock(&old, clock)?;
        if old.owner != owner || old.term != term {
            return Err("writer no longer owns its term".into());
        }
        self.extend_term(old, clock, duration_ns).map(|_| ())
    }

    fn extend_term(&self, old: Lease, clock: &ClockSample, duration_ns: u64) -> Result<Lease> {
        let next = Lease {
            valid_until_ns: clock
                .lower_ns
                .checked_add(duration_ns)
                .ok_or("lease extension overflow")?,
            last_lower_ns: clock.lower_ns,
            ..old
        };
        if next.valid_until_ns <= clock.upper_ns {
            return Err("lease extension cannot cover clock uncertainty".into());
        }
        self.publish(&next, false)?;
        Ok(next)
    }
    pub fn guard(
        &self,
        owner: &str,
        term: u64,
        clock: &ClockSample,
        write_budget_ns: u64,
    ) -> Result<Guard> {
        let (file, lease) = self.read_with(Lock::Shared, std::time::Duration::ZERO)?;
        Self::clock(&lease, clock)?;
        let deadline = clock
            .upper_ns
            .checked_add(write_budget_ns)
            .ok_or("write deadline overflow")?;
        if lease.owner != owner || lease.term != term || deadline >= lease.valid_until_ns {
            return Err("stale writer or insufficient fenced write window".into());
        }
        Ok(Guard { file, lease })
    }
}

#[test]
fn renewal_invalidates_stale_takeover_and_only_the_new_term_can_write() {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("mm-authority-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("lease");
    let at = |t| ClockSample { epoch: "fixture".into(), lower_ns: t, upper_ns: t };
    let primary = Authority::create(&path, "fixture".into(), 1024).unwrap();
    let old = primary.acquire("primary", &at(10), 10).unwrap();
    let other = Authority::open(&path, 1024).unwrap();
    let renewed = primary.renew("primary", old.term, &at(15), 10).unwrap();
    assert_eq!(other.inspect().unwrap(), renewed);
    assert_eq!(other.takeover("protection", &at(21), 10, &old).unwrap(), None);
    assert!(other.takeover("protection", &at(21), 10, &renewed).is_err());
    primary.guard("primary", old.term, &at(22), 2).unwrap().finish();
    assert!(primary.guard("primary", old.term, &at(22), 3).is_err());
    let next = other.takeover("protection", &at(25), 10, &renewed).unwrap().unwrap();
    assert!(primary.guard("primary", old.term, &at(26), 1).is_err());
    other.guard("protection", next.term, &at(26), 1).unwrap().finish();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
