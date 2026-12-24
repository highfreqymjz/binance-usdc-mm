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
    sync::Arc,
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

// An inode is either a checkpoint or that checkpoint plus authenticated
// splices. Its last 32 bytes authenticate the complete committed generation.
const DELTA: &[u8; 8] = b"MMDLT001";
struct Image {
    // Immutable prefix of this inode while edits accumulate. When there
    // are no edits, body itself is the checkpoint.
    checkpoint: Option<Body>,
    checkpoint_root: [u8; 32],
    body: Body,
    root: [u8; 32],
    base: usize,
    end: usize,
    stamp: (i64, i64, u64),
}
fn stamp(m: &std::fs::Metadata) -> (i64, i64, u64) {
    (m.ctime(), m.ctime_nsec(), m.len())
}
fn extend(root: [u8; 32], frame: &[u8]) -> [u8; 32] {
    Sha256::new().chain_update(DELTA).chain_update(root).chain_update(frame).finalize().into()
}
fn seal(header: &[u8], base: usize, root: [u8; 32]) -> [u8; 32] {
    Sha256::new().chain_update(header).chain_update((base as u64).to_le_bytes())
        .chain_update(root).finalize().into()
}
fn number(bytes: &[u8]) -> Result<usize> {
    usize::try_from(u64::from_le_bytes(bytes.try_into().map_err(err)?)).map_err(err)
}

// Offset in each splice is relative to the already patched image. Changing
// the length of e.g. a cursor must not rewrite the settled archive between
// it and the next change (clock, requests, etc.). Only reuse byte-identical
// regions, even when the total size is unchanged by opposing edits.
const FRAME_HEADER: usize = 3 * size_of::<u64>();

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let len = a.len().min(b.len());
    let mut i = 0;
    while len - i >= 1024 && a[i..i+1024] == b[i..i+1024] { i += 1024; }
    i + a[i..len].iter().zip(&b[i..len]).take_while(|(x,y)| x == y).count()
}

// Logical account sections. Unchanged persistent components share their
// bytes across both inodes. Only full checkpoints concatenate the account.
#[derive(PartialEq)]
pub(crate) struct Body(pub(crate) Vec<Arc<[u8]>>);
impl From<Vec<u8>> for Body {
    fn from(bytes: Vec<u8>) -> Self { Self(vec![bytes.into()]) }
}
impl Body {
    fn len(&self) -> usize { self.0.iter().map(|v| v.len()).sum() }
    fn materialize(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.len());
        for part in &self.0 { bytes.extend_from_slice(part); }
        bytes
    }
}

// One edit per changed section, independent of the number of matches in
// the archive. Positions address the output after all preceding edits.
fn splices(old: &Body, new: &Body, mut room: usize) -> Option<Vec<u8>> {
    if old.0.len() != new.0.len() { return None; }
    let mut out = Vec::new();
    let mut pos = 0usize;
    for (a,b) in old.0.iter().zip(&new.0) {
        if !Arc::ptr_eq(a,b) {
            let lo = common_prefix(a,b);
            if lo != a.len() || lo != b.len() {
                let mut tail = 0;
                let max = a.len().min(b.len()) - lo;
                while max-tail >= 1024 && a[a.len()-tail-1024..a.len()-tail] == b[b.len()-tail-1024..b.len()-tail] {
                    tail += 1024;
                }
                while tail < max && a[a.len()-tail-1] == b[b.len()-tail-1] { tail += 1; }
                let added = &b[lo..b.len()-tail];
                room = room.checked_sub(FRAME_HEADER)?.checked_sub(added.len())?;
                for n in [pos+lo, a.len()-lo-tail, added.len()] {
                    out.extend_from_slice(&(n as u64).to_le_bytes());
                }
                out.extend_from_slice(added);
            }
        }
        pos += b.len();
    }
    Some(out)
}

fn frames<'a>(mut bytes: &'a [u8], mut visit: impl FnMut(&'a [u8],usize,usize) -> Result<()>) -> Result<()> {
    while !bytes.is_empty() {
        let h = bytes.get(..FRAME_HEADER).ok_or("truncated ledger delta")?;
        let n = number(&h[16..])?.checked_add(FRAME_HEADER).ok_or("ledger delta overflow")?;
        visit(bytes.get(..n).ok_or("short ledger delta")?, number(&h[..8])?, number(&h[8..16])?)?;
        bytes = &bytes[n..];
    }
    Ok(())
}

pub(crate) struct Journal {
    path: PathBuf,
    owner: Option<File>,
    active: Option<Image>,
    inactive: Option<Image>,
    stage: Option<(PathBuf, File)>,
    head: (u64, [u8; 32]),
    durable: u64,
    max_record: usize,
    limit: u64,
    bytes: u64,
    checkpoint_bytes: u64,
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

// A run of edits preserves the order of surviving input ranges. Compose two
// runs with one forward scan, carrying literal slices of the immutable log.
// Balanced composition costs O(k log k) for k edits, plus one linear copy.
// No byte-level tree or repeated shifts of the unmodified account archive.
#[derive(Clone, Copy)]
enum Piece<'a> {
    Input(usize, usize),
    Literal(&'a [u8]),
}

fn compose<'a>(left: &[Piece<'a>], right: &[Piece<'a>]) -> Vec<Piece<'a>> {
    use Piece::*;
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut index, mut offset) = (0, 0);
    for &part in right {
        let Input(mut start, end) = part else {
            out.push(part);
            continue;
        };
        while start < end {
            let piece = left[index];
            let next = offset + match piece {
                Input(a, b) => b - a,
                Literal(bytes) => bytes.len(),
            };
            if start < next {
                let lo = start - offset;
                let hi = end.min(next) - offset;
                out.push(match piece {
                    Input(a, _) => Input(a + lo, a + hi),
                    Literal(bytes) => Literal(&bytes[lo..hi]),
                });
                start = offset + hi;
            }
            if next <= start {
                index += 1;
                offset = next;
            }
        }
    }
    out
}

fn replay<'a>(base: &[u8], log: &'a [u8]) -> Result<(Vec<u8>, [u8;32])> {
    let mut root = Sha256::digest(base).into();
    let mut len = base.len();
    // Each occupied level represents 2^level consecutive frames.
    let mut levels: Vec<Option<Vec<Piece<'a>>>> = Vec::new();
    frames(log, |frame, pos, remove| {
        let end = pos.checked_add(remove).filter(|&n| n <= len).ok_or("invalid ledger splice")?;
        let added = &frame[FRAME_HEADER..];
        let mut run = Vec::with_capacity(3);
        if pos > 0 { run.push(Piece::Input(0, pos)); }
        if !added.is_empty() { run.push(Piece::Literal(added)); }
        if end < len { run.push(Piece::Input(end, len)); }
        len = len - remove + added.len();
        root = extend(root, frame);
        for level in &mut levels {
            match level.take() {
                None => { *level = Some(run); return Ok(()); }
                Some(prior) => run = compose(&prior, &run),
            }
        }
        levels.push(Some(run));
        Ok(())
    })?;
    let parts = levels.into_iter().rev().flatten()
        .reduce(|prior, run| compose(&prior, &run)).ok_or("empty ledger generation")?;
    let mut body = Vec::with_capacity(len);
    for piece in parts {
        body.extend_from_slice(match piece {
            Piece::Input(a, b) => &base[a..b],
            Piece::Literal(bytes) => bytes,
        });
    }
    Ok((body, root))
}

fn read_image(file: &mut File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(err)?;
    Ok(bytes)
}

type Decoded = (u64, [u8; 32], Vec<u8>, Option<(usize, usize, [u8;32])>);
fn decode(bytes: Vec<u8>) -> Result<Decoded> {
    decode_account(bytes, None)
}
fn decode_account(mut bytes: Vec<u8>, checkpoint: Option<&mut Option<Vec<u8>>>) -> Result<Decoded> {
    if bytes.len() <= 80 { return Err("short permanent ledger".into()); }
    let end = bytes.len() - 32;
    let sequence = u64::from_le_bytes(bytes[8..16].try_into().map_err(err)?);
    if sequence == 0 || sequence == u64::MAX {
        return Err("invalid ledger sequence".into());
    }
    let hash = bytes[16..48].try_into().map_err(err)?;
    let (body, layout) = if &bytes[..8] == MAGIC {
        if Sha256::digest(&bytes[..end])[..] != bytes[end..] {
            return Err("account ledger checksum mismatch".into());
        }
        bytes.truncate(end);
        bytes.drain(..48);
        // Header fields have already been captured.
        (bytes, None)
    } else if &bytes[..8] == DELTA && end > 56 {
        let base = number(&bytes[end-8..end])?;
        let (initial, log) = bytes[48..end-8].split_at_checked(base).ok_or("invalid checkpoint length")?;
        if initial.is_empty() || log.is_empty() { return Err("empty ledger generation".into()); }
        let (body, root) = replay(initial, log)?;
        if seal(&bytes[..48],base,root)[..] != bytes[end..] {
            return Err("account delta checksum mismatch".into());
        }
        if let Some(slot) = checkpoint { *slot = Some(initial.to_vec()); }
        (body, Some((base, base + log.len(), root)))
    } else { return Err("invalid permanent ledger format".into()); };
    Ok((sequence, hash, body, layout))
}

impl Journal {
    pub(crate) fn read(path: &Path) -> Result<(u64, [u8; 32], Vec<u8>)> {
        Self::inspect(path, || false)
    }
    // A preflight proves recoverability at the copy cut, not ownership.
    // A later swap cannot change the private bytes. Takeover reads afresh
    // under the fence. Never retry corruption of a stable generation.
    pub(crate) fn inspect(path: &Path, retry: impl FnMut() -> bool) -> Result<(u64,[u8;32],Vec<u8>)> {
        let bytes = Self::snapshot(path, retry)?;
        decode(bytes).map(|(seq, hash, body, _)| (seq, hash, body))
    }
    fn snapshot(path: &Path, mut retry: impl FnMut() -> bool) -> Result<Vec<u8>> {
        loop {
            let mut file = regular(path, false)?;
            let before = file.metadata().map_err(err)?;
            let bytes = read_image(&mut file)?;
            let current = std::fs::symlink_metadata(path).map_err(err)?;
            if !current.is_file() || current.nlink() != 1 {
                return Err("invalid account path".into());
            }
            if (before.dev(), before.ino()) == (current.dev(), current.ino())
                && stamp(&before) == stamp(&current) && current.len() == bytes.len() as u64 {
                return Ok(bytes);
            }
            if !retry() { return Err("account changed during inspection".into()); }
        }
    }
    pub(crate) fn new(path: &Path, max_record: usize, head: (u64, [u8; 32])) -> Self {
        Self {
            path: path.into(),
            owner: None,
            active: None,
            inactive: None,
            stage: None,
            head,
            durable: 0,
            max_record,
            limit: u64::MAX,
            bytes: 0,
            checkpoint_bytes: 0,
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
        let before = stamp(&file.metadata().map_err(err)?);
        let mut checkpoint = None;
        let (seq, hash, body, layout) = decode_account(read_image(&mut file)?, Some(&mut checkpoint))?;
        if stamp(&file.metadata().map_err(err)?) != before {
            return Err("account changed during recovery".into());
        }
        let mut j = Self::new(path, max_record, (seq + 1, hash));
        j.checkpoint_bytes = body.len() as u64 + 80;
        j.bytes = file.metadata().map_err(err)?.len();
        // The recovered inode becomes the inactive staging file after the
        // first swap. Its verified physical layout can continue the chain.
        let (base, end, root) = layout.unwrap_or_else(||
            (body.len(), body.len(), Sha256::digest(&body).into()));
        let checkpoint_root = checkpoint.as_ref().map_or(root, |v| Sha256::digest(v).into());
        j.active = Some(Image {
            checkpoint: checkpoint.map(Body::from), checkpoint_root,
            body: body.clone().into(), base, end, root, stamp: before,
        });
        j.owner = Some(file);
        j.durable = seq;
        j.check_owner()?;
        Ok((j, body))
    }
    fn check_owner(&self) -> Result<()> {
        if let Some(owner) = &self.owner {
            let m = owner.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&self.path).map_err(err)?;
            if self.active.as_ref().is_some_and(|image| image.stamp != stamp(&m)) {
                return Err("active ledger changed outside publisher".into());
            }
            if !n.is_file() || m.nlink() != 1 || (m.dev(), m.ino()) != (n.dev(), n.ino()) {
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
    pub(crate) fn max_record(&self) -> usize {
        self.max_record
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
        body: Option<Body>,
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
            let (written, physical) = self.publish(seq, hash, body, self.limit - reserve)?;
            self.failed = false;
            self.checkpoint_bytes = size;
            self.bytes = physical;
            self.written = self.written.saturating_add(written);
            self.durable = seq;
            self.syncs += 1;
            self.latencies
                .push(start.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        }
        self.head = (seq + 1, hash);
        Ok(())
    }
    fn publish(&mut self, seq: u64, hash: [u8; 32], body: Body, budget: u64) -> Result<(u64, u64)> {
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
        let verify = |f: &File| -> Result<std::fs::Metadata> {
            let m = f.metadata().map_err(err)?;
            let n = std::fs::symlink_metadata(&tmp).map_err(err)?;
            if !m.is_file()
                || m.nlink() != 1
                || !n.is_file()
                || (m.dev(), m.ino()) != (n.dev(), n.ino())
            {
                return Err("ledger staging file replaced or aliased".into());
            }
            Ok(m)
        };
        let metadata = verify(&file)?;
        self.check_owner()?;
        let inspected = Instant::now();
        let prior = self.inactive.take();
        if prior.as_ref().is_some_and(|image| image.stamp != stamp(&metadata)) {
            return Err("inactive ledger changed outside publisher".into());
        }
        // Compact the *log*, not the unchanged checkpoint. Never edit
        // the active inode. Both layouts use the same authenticated replay.
        let patch = prior.as_ref().and_then(|image| {
            let room = |end: usize| {
                let smaller = body.len().checked_sub(9)?.checked_sub(end - image.base)?;
                let physical = budget.checked_sub(88)?.checked_sub(end as u64)?;
                Some(smaller.min(physical as usize))
            };
            if let Some(delta) = room(image.end).and_then(|n| splices(&image.body, &body, n)) {
                return Some((image.end, image.root, delta));
            }
            let base = image.checkpoint.as_ref()?;
            let delta = splices(base, &body, room(image.base)?)?;
            Some((image.base, image.checkpoint_root, delta))
        });
        let mut header = [0u8; 48];
        header[8..16].copy_from_slice(&seq.to_le_bytes());
        header[16..].copy_from_slice(&hash);
        let compared = Instant::now();
        let mut written = 80u64;
        let mut extents = 0usize;
        let (root,base,end,checksum,offset) = if let (Some(image),Some((from, initial_root, delta))) = (&prior,patch)
            && (from > image.base || !delta.is_empty())
            && let Some(end) = from.checked_add(delta.len())
        {
            header[..8].copy_from_slice(DELTA);
            let mut root = initial_root;
            frames(&delta, |frame,_,_| { root = extend(root,frame); extents += 1; Ok(()) })?;
            file.write_all_at(&delta, 48 + from as u64).map_err(err)?;
            file.write_all_at(&(image.base as u64).to_le_bytes(), 48 + end as u64).map_err(err)?;
            written += delta.len() as u64 + 8;
            (root, image.base, end, seal(&header,image.base,root), 88 + end as u64)
        } else {
            header[..8].copy_from_slice(MAGIC);
            // A delta image may equal the requested logical body while its
            // physical payload still starts with a different checkpoint.
            let bytes = body.materialize();
            if !prior.as_ref().is_some_and(|image|
                image.checkpoint.as_ref().unwrap_or(&image.body) == &body)
            {
                file.write_all_at(&bytes, 48).map_err(err)?;
                written += body.len() as u64;
                extents = 1;
            }
            let checksum: [u8;32] = Sha256::new().chain_update(header).chain_update(&bytes).finalize().into();
            (Sha256::digest(&bytes).into(), body.len(), body.len(), checksum, 80 + body.len() as u64)
        };
        file.write_all_at(&header, 0).map_err(err)?;
        file.write_all_at(&checksum,offset-32).map_err(err)?;
        if offset < metadata.len() { file.set_len(offset).map_err(err)?; }
        let updated = Instant::now();
        file.sync_all().map_err(err)?;
        let synced = Instant::now();
        verify(&file)?;
        self.check_owner()?;
        if self.owner.is_some() {
            // Both inodes remain locked across the atomic directory swap.
            rename_atomic(&tmp, &self.path, RenameMode::Exchange)?;
        } else {
            install_new(&tmp, &self.path)?;
        }
        let swapped = Instant::now();
        sync_directory(directory(&self.path))?;
        let durable = Instant::now();
        if let Some(old) = self.owner.replace(file) {
            self.inactive_bytes = self.bytes;
            self.inactive = self.active.take();
            if let Some(image) = &mut self.inactive { image.stamp = stamp(&old.metadata().map_err(err)?); }
            self.stage = Some((tmp, old));
        }
        self.check_owner()?;
        if started.elapsed().as_millis() >= 100 {
            eprintln!("ledger publish seq={seq} bytes={written}/{offset} extents={extents} us prepare={} diff={} write={} file_sync={} swap={} dir_sync={}",
                (inspected-started).as_micros(), (compared-inspected).as_micros(),
                (updated-compared).as_micros(), (synced-updated).as_micros(),
                (swapped-synced).as_micros(), (durable-swapped).as_micros());
        }
        let (checkpoint, checkpoint_root) = if end > base {
            let image = prior.ok_or("missing physical ledger checkpoint")?;
            (Some(image.checkpoint.unwrap_or(image.body)), image.checkpoint_root)
        } else { (None, root) };
        self.active = Some(Image { checkpoint, checkpoint_root, body, root, base, end,
            stamp: stamp(&self.owner.as_ref().ok_or("missing ledger owner")?.metadata().map_err(err)?) });
        Ok((written,offset))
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
        self.checkpoint_bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 8
    }
    pub(crate) fn routine_headroom_exhausted(&self) -> bool {
        self.checkpoint_bytes.saturating_add(self.max_record as u64) > self.limit - self.limit / 16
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
    pub(crate) fn last_publish_ns(&self) -> Option<u64> {
        self.latencies.last().copied()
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
enum RenameMode { Exchange, Create }

/// A hard-link followed by unlink can leave two names after a crash.
/// Recovery rejects aliased files, so publish the first name in one step.
pub(crate) fn install_new(a: &Path, b: &Path) -> Result<()> {
    rename_atomic(a, b, RenameMode::Create)
}

fn rename_atomic(a: &Path, b: &Path, mode: RenameMode) -> Result<()> {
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
            match mode {
                RenameMode::Exchange => libc::RENAME_EXCHANGE,
                RenameMode::Create => libc::RENAME_NOREPLACE,
            },
        )
    };
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        libc::renamex_np(a.as_ptr(), b.as_ptr(), match mode {
            RenameMode::Exchange => libc::RENAME_SWAP,
            RenameMode::Create => libc::RENAME_EXCL,
        })
    };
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
fn multiple_resized_fields_do_not_rewrite_unchanged_archive() {
    let path = std::env::temp_dir().join(format!("mm-resize-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let archive: Vec<u8> = (0..65536u32).flat_map(u32::to_le_bytes).collect();
    let mut journal = Journal::new(&path, 1 << 20, (1,[0;32]));
    for seq in 1..=8u64 {
        let sections = Body(vec![
            vec![0; seq as usize * 19].into(), archive.clone().into(),
            vec![1; (10-seq as usize)*19].into(), archive.clone().into(),
            vec![2; (seq as usize / 4)+1].into(),
        ]);
        let body = sections.materialize();
        let hash = [seq as u8; 32];
        if seq == 5 {
            drop(journal);
            (journal, _) = Journal::open(&path, 1 << 20).unwrap();
        }
        let before = journal.appended_bytes();
        journal.accept(seq, hash, Class::Safety, Some(sections)).unwrap();
        if seq > 2 && seq != 5 && seq != 6 { assert!(journal.appended_bytes() - before < 1024); }
        assert_eq!(Journal::read(&path).unwrap(), (seq,hash,body));
    }
    drop(journal);
    std::fs::remove_file(path).unwrap();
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
        journal.accept(seq, hash, Class::Safety, Some(body.clone().into())).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (seq, hash, body));
        if seq == 3 { assert_eq!(journal.appended_bytes() - before, 80); }
    }
    for (seq, len) in [(4, 8193), (5, 32761), (6, 73), (7, 16384)] {
        let mut body = vec![3; len];
        body[len / 2] = seq as u8;
        let hash = [seq as u8; 32];
        journal.accept(seq, hash, Class::Safety, Some(body.clone().into())).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (seq, hash, body));
    }
    regular(&path, true).unwrap().write_all_at(&[42], 48).unwrap();
    assert!(Journal::inspect(&path, || panic!("stable integrity error retried")).is_err());
    drop(journal);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn local_cut_is_not_a_send_and_attempt_is_a_recovery_boundary() {
    let path = std::env::temp_dir().join(format!("mm-prepared-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let mut j = Journal::new(&path, 65536, (1, [0; 32]));
    j.accept(1, [1; 32], Class::Safety, Some(vec![1; 256].into())).unwrap();
    let before = j.appended_bytes();
    j.accept(2, [2; 32], Class::Risk, None).unwrap();
    assert_eq!(j.appended_bytes(), before);
    assert_eq!(Journal::read(&path).unwrap(), (1, [1; 32], vec![1; 256]));
    j.accept(3, [3; 32], Class::Risk, Some(vec![3; 512].into())).unwrap();
    drop(j);
    assert_eq!(Journal::read(&path).unwrap(), (3, [3; 32], vec![3; 512]));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn watchdog_copy_survives_publication_and_staging_inode_reuse() {
    let path = std::env::temp_dir().join(format!("mm-inspection-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let mut journal = Journal::new(&path, 65536, (1, [0; 32]));
    let mut body = vec![0; 16_384];
    let mut publish = |seq: u64| {
        body[0] = seq as u8;
        journal.accept(seq, [seq as u8; 32], Class::Safety, Some(body.clone().into())).unwrap();
    };
    for seq in 1..=3 { publish(seq); }
    let snapshot = Journal::snapshot(&path, || false).unwrap();
    for seq in 4..=7 { publish(seq); }
    let (seq, hash, old, layout) = decode(snapshot).unwrap();
    assert!(layout.is_some());
    assert_eq!((seq, hash, old[0]), (3, [3; 32], 3));
    assert_eq!(Journal::read(&path).unwrap(), (7, [7; 32], body));
    drop(journal);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn compose_interleaved_edits_matches_sequential_splices() {
    let base = [23; 4096];
    let mut expected = base.to_vec();
    let mut log = Vec::new();
    let mut root = Sha256::digest(base).into();
    for i in 0..12_000usize {
        let pos = i.wrapping_mul(7919) % (expected.len() + 1);
        let remove = (i % 13).min(expected.len() - pos);
        let added = vec![i as u8; (i * 7) % 13];
        expected.splice(pos..pos + remove, added.iter().copied());
        let from = log.len();
        for n in [pos, remove, added.len()] {
            log.extend_from_slice(&(n as u64).to_le_bytes());
        }
        log.extend_from_slice(&added);
        root = extend(root, &log[from..]);
    }
    assert_eq!(replay(&base, &log).unwrap(), (expected, root));
    for n in [usize::MAX, 1, 0] { log.extend_from_slice(&(n as u64).to_le_bytes()); }
    assert!(replay(&base, &log).is_err());
}

#[test]
fn delta_budget_includes_every_frame_and_payload() {
    let old = vec![b'a'; 8192];
    let mut new = old.clone();
    new.splice(37..39, [b'b', b'c', b'd']);
    new[8123] = b'z';
    let (old, new) = (Body::from(old), Body::from(new));
    let delta = splices(&old, &new, usize::MAX).unwrap();
    assert!(delta.len() < new.len());
    assert_eq!(replay(&old.materialize(), &delta).unwrap().0, new.materialize());
    assert_eq!(splices(&old, &new, delta.len()), Some(delta.clone()));
    assert!(splices(&old, &new, delta.len()-1).is_none());
    assert_eq!(splices(&old, &old, 0), Some(Vec::new()));
}

#[test]
fn single_frame_budget_survives_rotation_and_reopen() {
    let path = std::env::temp_dir().join(format!("mm-compact-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let mut journal = Journal::new(&path, 65536, (1, [0; 32]));
    let delta_bytes = 88 + FRAME_HEADER as u64 + 1;
    let mut body = vec![0u8; 1024];
    for seq in 1..=8 {
        journal.limit = body.len() as u64 + delta_bytes;
        *body.last_mut().unwrap() = seq as u8;
        let hash = [seq as u8; 32];
        let before = journal.appended_bytes();
        journal.accept(seq, hash, Class::Safety, Some(body.clone().into())).unwrap();
        assert_eq!(Journal::read(&path).unwrap(), (seq, hash, body.clone()));
        // The first publication after reopening has no staging inode.
        if seq > 2 && seq != 6 {
            assert_eq!(journal.appended_bytes() - before, delta_bytes);
        }
        if seq == 5 {
            drop(journal);
            let (reopened, restored) = Journal::open(&path, 65536).unwrap();
            assert_eq!(restored, body);
            journal = reopened;
        }
    }
    drop(journal);
    std::fs::remove_file(path).unwrap();
}
