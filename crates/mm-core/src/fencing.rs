//! Process-independent local authority lease. An exclusive file lock
//! serializes every lease rewrite (acquire, renewal) with each external
//! write callback, which holds the lock shared for its final check.
//! Primary and watchdog use the same file and never infer ownership from PID.
use crate::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| e.to_string())?;
        Self::write(
            &mut file,
            &Lease {
                epoch,
                term: 0,
                owner: String::new(),
                valid_until_ns: 0,
                last_lower_ns: 0,
            },
            maximum_bytes,
        )?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            path: path.to_owned(),
            maximum_bytes,
        })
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
                Err(e) => return Err(format!("authority currently held: {e}")),
            }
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
        Ok((file, record.lease))
    }
    fn write(file: &mut File, lease: &Lease, maximum_bytes: usize) -> Result<()> {
        let hash = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(lease).map_err(|e| e.to_string())?)
        );
        let bytes = serde_json::to_vec(&Record {
            lease: lease.clone(),
            hash,
        })
        .map_err(|e| e.to_string())?;
        if bytes.len() > maximum_bytes {
            return Err("authority record byte budget exceeded".into());
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        file.set_len(bytes.len() as u64)
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())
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
    pub fn acquire(&self, owner: &str, clock: &ClockSample, duration_ns: u64) -> Result<Lease> {
        if owner.is_empty() || duration_ns == 0 {
            return Err("invalid fencing owner/duration".into());
        }
        let (mut file, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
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
        Self::write(&mut file, &next, self.maximum_bytes)?;
        Ok(next)
    }
    pub fn renew(
        &self,
        owner: &str,
        term: u64,
        clock: &ClockSample,
        duration_ns: u64,
    ) -> Result<Lease> {
        let (mut file, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
        Self::clock(&old, clock)?;
        if old.owner != owner
            || old.term != term
            || clock.upper_ns >= old.valid_until_ns
            || duration_ns == 0
        {
            return Err("writer no longer owns an active lease".into());
        }
        let next = Lease {
            valid_until_ns: clock
                .lower_ns
                .checked_add(duration_ns)
                .ok_or("lease renewal overflow")?,
            last_lower_ns: clock.lower_ns,
            ..old
        };
        if next.valid_until_ns <= clock.upper_ns {
            return Err("lease extension cannot cover clock uncertainty".into());
        }
        Self::write(&mut file, &next, self.maximum_bytes)?;
        Ok(next)
    }
    /// Extend this writer's own term after it lapsed during work that could
    /// not renew (a takeover's WAL replay). Under the exclusive lock the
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
    ) -> Result<Lease> {
        if owner.is_empty() || duration_ns == 0 {
            return Err("invalid fencing owner/duration".into());
        }
        let (mut file, old) = self.read_with(Lock::Exclusive, LOCK_WAIT)?;
        Self::clock(&old, clock)?;
        if old.owner != owner || old.term != term {
            return Err("writer no longer owns its term".into());
        }
        let next = Lease {
            valid_until_ns: clock
                .lower_ns
                .checked_add(duration_ns)
                .ok_or("lease reclaim overflow")?,
            last_lower_ns: clock.lower_ns,
            ..old
        };
        if next.valid_until_ns <= clock.upper_ns {
            return Err("lease extension cannot cover clock uncertainty".into());
        }
        Self::write(&mut file, &next, self.maximum_bytes)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(lower_ns: u64) -> ClockSample {
        ClockSample { epoch: "e".into(), lower_ns, upper_ns: lower_ns + 10 }
    }

    /// A lapsed but unchallenged term is resumed; once another writer has
    /// acquired, the old term can neither be reclaimed nor write.
    #[test]
    fn lapsed_term_is_reclaimed_only_while_unchallenged() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("fencing-reclaim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("authority.json");
        let _ = std::fs::remove_file(&path);
        let authority = Authority::create(&path, "e".into(), 4096)?;
        let first = authority.acquire("watchdog", &sample(100), 1_000)?;
        // Lapsed: renew refuses, guard refuses, reclaim resumes the same term.
        assert!(authority.renew("watchdog", first.term, &sample(5_000), 1_000).is_err());
        assert!(authority.guard("watchdog", first.term, &sample(5_000), 10).is_err());
        let resumed = authority.reclaim("watchdog", first.term, &sample(5_000), 1_000)?;
        assert_eq!(resumed.term, first.term);
        authority.guard("watchdog", first.term, &sample(5_100), 10)?.finish();
        // Another writer acquires after the lapse: the old term is dead.
        let other = authority.acquire("primary", &sample(9_000), 1_000)?;
        assert!(other.term > first.term);
        assert!(authority.reclaim("watchdog", first.term, &sample(9_100), 1_000).is_err());
        assert!(authority.guard("watchdog", first.term, &sample(9_100), 10).is_err());
        let _ = std::fs::remove_file(&path);
        Ok(())
    }
}
