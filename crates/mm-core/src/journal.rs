//! A process-local event chain and one atomic permanent account ledger.
//! Market data never enters the ledger file.
use crate::Result;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};
/// 64 lowercase hex digits.
pub fn parse_hex(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; 32];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
/// Admission class against the byte budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Can add or enable exposure. Refused beyond the soft watermark.
    Risk,
    /// Ordinary records. Refused inside the safety reserve.
    Routine,
    /// Cancel, reduce, reconciliation and halt records. Refused only at the
    /// hard limit.
    Safety,
}
pub(crate) fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
/// Bytes an unprivileged writer can still allocate on the file system of `path`.
fn available_bytes(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(err)?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs fills the output on success; the path is NUL-terminated.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let stats = unsafe { stats.assume_init() };
    Ok(u64::try_from(u128::from(stats.f_bavail) * u128::from(stats.f_frsize)).unwrap_or(u64::MAX))
}
pub(crate) fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    File::open(path).and_then(|f| f.sync_all()).map_err(err)
}

const MAGIC: &[u8; 8] = b"MMACCT01";

pub(crate) struct Journal {
    path: PathBuf,
    owner: Option<File>,
    stage: Option<(PathBuf, File)>,
    head: (u64, [u8; 32]),
    durable: u64,
    max_record: usize,
    limit: u64,
    bytes: u64,
    inactive_bytes: u64,
    written: u64,
    syncs: u64,
    latencies: Vec<u64>,
    failed: bool,
}

fn regular(path: &Path, writable: bool) -> Result<File> {
    let file = OpenOptions::new()
        .write(writable)
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(err)?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err("invalid account ledger".into());
    }
    Ok(file)
}

fn decode(file: &mut File) -> Result<(u64, [u8; 32], Vec<u8>)> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() <= 80 || &bytes[..8] != MAGIC {
        return Err("invalid permanent ledger format".into());
    }
    let end = bytes.len() - 32;
    if Sha256::digest(&bytes[..end])[..] != bytes[end..] {
        return Err("account ledger checksum mismatch".into());
    }
    let sequence = u64::from_le_bytes(bytes[8..16].try_into().map_err(err)?);
    if sequence == 0 || sequence == u64::MAX {
        return Err("invalid ledger sequence".into());
    }
    let hash = bytes[16..48].try_into().map_err(err)?;
    bytes.truncate(end);
    bytes.drain(..48);
    Ok((sequence, hash, bytes))
}

impl Journal {
    pub(crate) fn read(path: &Path) -> Result<(u64, [u8; 32], Vec<u8>)> {
        Self::inspect(path, || false)
    }
    // A publisher may exchange the path during verification. Never return
    // a stale inode. Retry only a proven generation change within the lease.
    pub(crate) fn inspect(path:&Path, mut retry:impl FnMut()->bool)->Result<(u64,[u8;32],Vec<u8>)>{
        loop {
            let mut file=regular(path,false)?;
            let before=file.metadata().map_err(err)?;
            let result=decode(&mut file);
            let after=file.metadata().map_err(err)?;
            let current=std::fs::symlink_metadata(path).map_err(err)?;
            if !current.is_file() || current.nlink()!=1 {return Err("invalid account path".into())}
            if (before.dev(),before.ino())==(current.dev(),current.ino())
                && before.modified().map_err(err)?==after.modified().map_err(err)?
                && before.len()==after.len() {return result}
            if !retry(){return Err("account changed during inspection".into())}
        }
    }
    pub(crate) fn new(path: &Path, max_record: usize, head: (u64, [u8; 32])) -> Self {
        Self {
            path: path.into(),
            owner: None,
            stage: None,
            head,
            durable: 0,
            max_record,
            limit: u64::MAX,
            bytes: 0,
            inactive_bytes: 0,
            written: 0,
            syncs: 0,
            latencies: vec![],
            failed: false,
        }
    }
    pub(crate) fn open(path: &Path, max_record: usize) -> Result<(Self, Vec<u8>)> {
        let mut file = regular(path, true)?;
        file.try_lock().map_err(err)?;
        let (seq, hash, body) = decode(&mut file)?;
        let mut j = Self::new(path, max_record, (seq + 1, hash));
        j.bytes = file.metadata().map_err(err)?.len();
        j.owner = Some(file);
        j.durable = seq;
        j.check_owner()?;
        Ok((j, body))
    }
    fn check_owner(&self) -> Result<()> {
        if let Some(owner) = &self.owner {
            let m = owner.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&self.path).map_err(err)?;
            if !n.is_file() || (m.dev(), m.ino()) != (n.dev(), n.ino()) {
                return Err("ledger writer lost ownership".into());
            }
        } else if self.path.try_exists().map_err(err)? {
            return Err("ledger already exists".into());
        }
        Ok(())
    }
    pub(crate) fn head(&self) -> (u64, [u8; 32]) {
        self.head
    }
    pub(crate) fn ensure_ready(&self) -> Result<()> {
        if self.failed {
            return Err("account ledger write failed".into());
        }
        Ok(())
    }
    pub(crate) fn propose(&self, pieces: &[&str]) -> Result<(u64, [u8; 32])> {
        self.propose_embedded(pieces, &[])
    }
    /// With `digests`, every odd piece is an embedded value whose SHA-256
    /// its publisher already holds (`Encoded::sha256`). The chain then
    /// binds that digest in place of the text: the same commitment, and
    /// a 2 MB model installed three times a second is not hashed again on
    /// the event thread each time. The capacity still counts the text.
    pub(crate) fn propose_embedded(&self, pieces: &[&str], digests: &[String]) -> Result<(u64, [u8; 32])> {
        self.ensure_ready()?;
        if !digests.is_empty() && pieces.len() != 2 * digests.len() + 1 {
            return Err("embedded digests do not match the record pieces".into());
        }
        let (seq, prev) = self.head;
        seq.checked_add(1).ok_or("commit sequence overflow")?;
        let mut digest = Sha256::new();
        digest.update(prev);
        digest.update(seq.to_le_bytes());
        let mut remaining = self.max_record;
        for (i, piece) in pieces.iter().enumerate() {
            remaining = remaining
                .checked_sub(piece.len())
                .ok_or("record capacity exceeded")?;
            match digests.get(i / 2).filter(|_| i % 2 == 1) {
                Some(embedded) => digest.update(embedded.as_bytes()),
                None => digest.update(piece.as_bytes()),
            }
        }
        Ok((seq, digest.finalize().into()))
    }
    pub(crate) fn accept(
        &mut self,
        seq: u64,
        hash: [u8; 32],
        class: Class,
        body: Option<Vec<u8>>,
    ) -> Result<()> {
        self.ensure_ready()?;
        if seq != self.head.0 || seq == u64::MAX {
            return Err("ledger commit discontinuity".into());
        }
        if let Some(body) = body {
            let size = (body.len() as u64)
                .checked_add(80)
                .ok_or("ledger size overflow")?;
            let reserve = match class {
                Class::Risk => self.limit / 8,
                Class::Routine => self.limit / 16,
                Class::Safety => 0,
            };
            if size > self.limit - reserve {
                return Err("account ledger budget exceeded".into());
            }
            let start = Instant::now();
            self.failed = true;
            let written = self.publish(seq, hash, body)?;
            self.failed = false;
            self.bytes = size;
            self.written = self.written.saturating_add(written);
            self.durable = seq;
            self.syncs += 1;
            self.latencies
                .push(start.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        }
        self.head = (seq + 1, hash);
        Ok(())
    }
    fn publish(&mut self, seq: u64, hash: [u8; 32], body: Vec<u8>) -> Result<u64> {
        let started = Instant::now();
        let (tmp, file) = if let Some(pair) = self.stage.take() {
            pair
        } else {
            let mut name = self.path.as_os_str().to_owned();
            // Never open or truncate a leftover path from a failed publication.
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(err)?
                .as_nanos();
            name.push(format!(".{}.{seq}.{stamp}.pending", std::process::id()));
            let tmp = PathBuf::from(name);
            let file = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .mode(0o640)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&tmp)
                .map_err(err)?;
            file.try_lock().map_err(err)?;
            (tmp, file)
        };
        let verify = |f: &File| -> Result<()> {
            let m = f.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&tmp).map_err(err)?;
            if !m.is_file()
                || m.nlink() != 1
                || !n.is_file()
                || (m.dev(), m.ino()) != (n.dev(), n.ino())
            {
                return Err("ledger staging file replaced or aliased".into());
            }
            Ok(())
        };
        verify(&file)?;
        self.check_owner()?;
        // Preserve the exact account bytes and atomic replacement protocol.
        let mut header = [0u8; 48];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&seq.to_le_bytes());
        header[16..].copy_from_slice(&hash);
        let checksum = Sha256::new()
            .chain_update(header)
            .chain_update(&body)
            .finalize();
        // Compare against the actual inactive inode, never the active
        // account or an assumed in-memory copy. Preserve the reader format.
        let metadata = file.metadata().map_err(err)?;
        let page = usize::try_from(metadata.blksize()).map_err(err)?;
        if page == 0 {
            return Err("invalid account filesystem block size".into());
        }
        let inspected = Instant::now();
        // Compare only the inactive body. Sequence and digest change on
        // every publication. Write each contiguous dirty extent once.
        let existing = usize::try_from(metadata.len().saturating_sub(80).min(body.len() as u64)).map_err(err)?;
        let mut prior = vec![0u8; existing];
        if existing != 0 {
            file.read_exact_at(&mut prior, 48).map_err(err)?;
        }
        let compared = Instant::now();
        file.write_all_at(&header, 0).map_err(err)?;
        let mut written = 80u64;
        let mut extents = 0;
        let mut start = None;
        for pos in (0..body.len()).step_by(page).chain(std::iter::once(body.len())) {
            let end = pos.saturating_add(page).min(body.len());
            if pos < end && prior.get(pos..end) != Some(&body[pos..end]) {
                start.get_or_insert(pos);
            } else if let Some(from) = start.take() {
                file.write_all_at(&body[from..pos], 48 + from as u64).map_err(err)?;
                written += (pos - from) as u64;
                extents += 1;
            }
        }
        file.write_all_at(&checksum, 48 + body.len() as u64).map_err(err)?;
        let offset = body.len() as u64 + 80;
        if offset < metadata.len() {
            file.set_len(offset).map_err(err)?;
        }
        let updated = Instant::now();
        file.sync_all().map_err(err)?;
        let synced = Instant::now();
        verify(&file)?;
        self.check_owner()?;
        if let Some(owner) = self.owner.as_ref() {
            // Both inodes remain locked across the atomic directory swap.
            if owner.metadata().map_err(err)?.nlink() != 1 {
                return Err("aliased active ledger".into());
            }
            exchange(&tmp, &self.path)?;
        } else {
            std::fs::hard_link(&tmp, &self.path).map_err(err)?;
            std::fs::remove_file(&tmp).map_err(err)?;
        }
        let swapped = Instant::now();
        sync_directory(directory(&self.path))?;
        let durable = Instant::now();
        if let Some(old) = self.owner.replace(file) {
            self.inactive_bytes = self.bytes;
            self.stage = Some((tmp, old));
        }
        self.check_owner()?;
        if started.elapsed().as_millis() >= 100 {
            eprintln!("ledger publish seq={seq} bytes={written}/{offset} extents={extents} us prepare={} read={} write={} file_sync={} swap={} dir_sync={}",
                (inspected-started).as_micros(), (compared-inspected).as_micros(),
                (updated-compared).as_micros(), (synced-updated).as_micros(),
                (swapped-synced).as_micros(), (durable-swapped).as_micros());
        }
        Ok(written)
    }
    pub(crate) fn fit_to_disk(&mut self, configured: u64) -> Result<()> {
        let free = available_bytes(directory(&self.path))?;
        self.limit = configured.min(free);
        if self.bytes > self.limit {
            return Err("insufficient room for atomic ledger replacement".into());
        }
        Ok(())
    }
    pub(crate) fn risk_headroom_exhausted(&self) -> bool {
        self.bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 8
    }
    pub(crate) fn routine_headroom_exhausted(&self) -> bool {
        self.bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 16
    }
    pub(crate) fn appended_bytes(&self) -> u64 {
        self.written
    }
    pub(crate) fn retained_wal_bytes(&self) -> u64 {
        self.bytes.saturating_add(self.inactive_bytes)
    }
    pub(crate) fn fsyncs(&self) -> u64 {
        self.syncs
    }
    pub(crate) fn take_fsync_ns(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.latencies)
    }
    pub(crate) fn sequence_durable(&self, sequence: u64) -> Result<bool> {
        self.ensure_ready()?;
        Ok(sequence <= self.durable)
    }
}

// No rename sequence can emulate an atomic exchange across a crash.
fn exchange(a: &Path, b: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let a = std::ffi::CString::new(a.as_os_str().as_bytes()).map_err(err)?;
    let b = std::ffi::CString::new(b.as_os_str().as_bytes()).map_err(err)?;
    // SAFETY: both NUL-terminated path buffers outlive the synchronous call.
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    if rc != 0 {
        return Err(err(std::io::Error::last_os_error()));
    }
    Ok(())
}
impl Drop for Journal {
    fn drop(&mut self) {
        if let Some((path, file)) = &self.stage
            && let (Ok(m), Ok(n)) = (file.metadata(), std::fs::symlink_metadata(path))
            && n.is_file()
            && m.nlink() == 1
            && (m.dev(), m.ino()) == (n.dev(), n.ino())
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[test]
fn inactive_blocks_are_reused_and_stable_corruption_is_fatal() {
    let path = std::env::temp_dir().join(format!("mm-ledger-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let mut journal = Journal::new(&path, 65536, (1, [0; 32]));
    for seq in 1..=3 {
        let before = journal.appended_bytes();
        let body = vec![(seq % 2) as u8; 16384];
        let hash = [seq as u8; 32];
        journal.accept(seq, hash, Class::Safety, Some(body.clone())).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (seq, hash, body));
        if seq == 3 { assert_eq!(journal.appended_bytes() - before, 80); }
    }
    for (seq, len) in [(4, 8193), (5, 32761), (6, 73), (7, 16384)] {
        let mut body = vec![3; len];
        body[len / 2] = seq as u8;
        let hash = [seq as u8; 32];
        journal.accept(seq, hash, Class::Safety, Some(body.clone())).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (seq, hash, body));
    }
    regular(&path, true).unwrap().write_all_at(&[42], 48).unwrap();
    assert!(Journal::inspect(&path, || panic!("stable integrity error retried")).is_err());
    drop(journal);
    std::fs::remove_file(path).unwrap();
}
