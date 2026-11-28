//! Versioned, hash-chained write-ahead journal. A failed append poisons the writer.
//!
//! Frame: `u32 LE length | JSON record | SHA-256(JSON record)`, written with one
//! `write_all`. A crash can still leave a strict prefix of the final frame; the
//! tail is then Torn. Anything else that fails validation is Corrupt.
//!
//! Current on-disk format only: `BMMWAL02`, a 48-byte first-segment
//! header with the first sequence and previous hash. The chained record's
//! `previous_hash` is 64 lowercase hex digits. Older/unknown formats are
//! refused without import or conversion.
use crate::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const MAGIC_V2: &[u8; 8] = b"BMMWAL02";
/// Length prefix plus checksum.
const FRAMING: u64 = 36;
#[derive(Debug, Deserialize)]
pub struct Record {
    pub sequence: u64,
    /// Current wire format is a lowercase hex hash only.
    #[serde(deserialize_with = "deserialize_hex_hash")]
    pub previous_hash: [u8; 32],
    pub payload: serde_json::Value,
    /// The validated frame digest, assigned by the journal reader.
    #[serde(skip)]
    pub(crate) frame_hash: [u8; 32],
}
fn deserialize_hex_hash<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<[u8; 32], D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_hex(&text).ok_or_else(|| serde::de::Error::custom("invalid hex hash"))
}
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
#[derive(Serialize)]
struct WireV2<'a, T: Serialize> {
    sequence: u64,
    previous_hash: &'a str,
    payload: &'a T,
}
/// Encode the one current journal record format.
fn encode<T: Serialize>(sequence: u64, previous: [u8; 32], payload: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(&WireV2 {
        sequence,
        previous_hash: &hex(&previous),
        payload,
    })
    .map_err(err)
}
/// What a resume may do with an incomplete final frame. Damage anywhere else
/// is refused under every policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailPolicy {
    /// Refuse to resume and leave the file untouched.
    #[default]
    Strict,
    /// Quarantine the incomplete final frame, then truncate it. That frame was
    /// never acknowledged as durable, so no external effect depended on it.
    RepairTorn,
}
/// An incomplete final frame that was skipped (reader) or removed (writer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TornTail {
    /// File offset of the first dropped byte; equals the repaired length.
    pub offset: u64,
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the dropped bytes.
    pub sha256: String,
    /// Copy of the dropped bytes. None when the source was only read.
    pub quarantine: Option<PathBuf>,
}
/// Admission class against the byte budget (see `Journal::set_reserves`).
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
trait DurableWrite: Write + Send {
    fn durable_sync(&mut self) -> std::io::Result<()>;
}
impl DurableWrite for File {
    fn durable_sync(&mut self) -> std::io::Result<()> {
        self.sync_all()
    }
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path).and_then(|f| f.sync_all()).map_err(err)
}
fn check_capacity(max_record: usize) -> Result<()> {
    if max_record == 0 || max_record > u32::MAX as usize {
        return Err("invalid journal capacity".into());
    }
    Ok(())
}
/// Decide whether a short final frame is a prefix of the record this chain
/// would have written next. `partial` is everything after the length prefix.
fn check_torn(partial: &[u8], length: usize, sequence: u64, previous: [u8; 32]) -> Result<()> {
    // Field order is fixed by the format, so the head of the next frame is known.
    let mut expected = encode(sequence, previous, &serde_json::Value::Null)?;
    expected.truncate(expected.len() - b"null}".len());
    let body = &partial[..partial.len().min(length)];
    let shared = body.len().min(expected.len());
    if body[..shared] != expected[..shared] {
        return Err("journal chain failure in incomplete final frame".into());
    }
    if body.len() == length {
        // Only the checksum is cut short.
        let checksum = &partial[length..];
        if Sha256::digest(body)[..checksum.len()] != *checksum {
            return Err("journal checksum failure".into());
        }
        let record: Record = serde_json::from_slice(body).map_err(err)?;
        if record.sequence != sequence || record.previous_hash != previous {
            return Err("journal chain failure".into());
        }
        return Ok(());
    }
    // A cut payload must be unfinished JSON. A complete value here means the
    // length prefix is damaged and durable frames may follow it.
    let mut values =
        serde_json::Deserializer::from_slice(body).into_iter::<serde::de::IgnoredAny>();
    match values.next() {
        None => Ok(()),
        // A cut number or escape is reported as a syntax error at the last byte.
        Some(Err(error))
            if error.is_eof() || (error.line() == 1 && error.column() >= body.len()) =>
        {
            Ok(())
        }
        _ => Err("journal length prefix disagrees with record".into()),
    }
}
enum Step<T> {
    Record(T),
    End,
    Torn,
}
/// Continuation segments: magic, first sequence, previous hash.
const SEGMENT_MAGIC: &[u8; 8] = b"BMMWALS1";
const SEGMENT_HEADER: u64 = 48;
/// Segment `index` of the journal at `path`. Segment 0 is `path` itself.
pub fn segment_path(path: &Path, index: u64) -> PathBuf {
    if index == 0 {
        return path.to_path_buf();
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".seg{index:06}"));
    path.with_file_name(name)
}
/// Retained segments in chain order: segment 0 always, then a contiguous run
/// of continuation segments. Archived segments leave a gap after segment 0.
fn segments(path: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let name = path
        .file_name()
        .ok_or("journal path has no file name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.seg");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory(path)).map_err(err)? {
        let entry = entry.map_err(err)?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some(digits) = file.strip_prefix(&prefix)
            && digits.len() >= 6
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let index: u64 = digits.parse().map_err(err)?;
            if index > 0 {
                found.push(index);
            }
        }
    }
    found.sort_unstable();
    if found.windows(2).any(|w| w[1] != w[0] + 1) {
        return Err("journal segment missing inside the retained chain".into());
    }
    let mut all = vec![(0, path.to_path_buf())];
    all.extend(found.into_iter().map(|i| (i, segment_path(path, i))));
    Ok(all)
}
/// Continuation segments not in place before the first retained one: the
/// records a full replay would need from `archive/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gap {
    /// Segment indices 1.. up to the first retained continuation segment.
    pub needed: Vec<u64>,
    /// Of those, the ones in `archive/` under their own name.
    pub archived: Vec<u64>,
    /// Of those, the ones in `archive/` only in another form (a compressed
    /// or suffixed file whose name starts with the segment's).
    pub transformed: Vec<u64>,
}
impl Gap {
    pub fn missing(&self) -> Vec<u64> {
        self.needed
            .iter()
            .copied()
            .filter(|i| !self.archived.contains(i) && !self.transformed.contains(i))
            .collect()
    }
    /// One line naming the segments a full replay needs and where they are.
    pub fn describe(&self, path: &Path) -> String {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let range = |set: &[u64]| match (set.first(), set.last()) {
            (Some(a), Some(b)) if a == b => format!("{name}.seg{a:06}"),
            (Some(a), Some(b)) => format!("{name}.seg{a:06}..seg{b:06} ({} segments)", set.len()),
            _ => "none".into(),
        };
        format!(
            "a full replay needs {} back in place next to the journal; in archive/: {}; \
             in archive/ only compressed or renamed (restore first): {}; missing: {}",
            range(&self.needed),
            range(&self.archived),
            range(&self.transformed),
            range(&self.missing()),
        )
    }
}
/// The continuation segments of the journal at `path` that are not in
/// place before its first retained one; None when the chain is complete
/// from record 1.
pub fn gap(path: &Path) -> Result<Option<Gap>> {
    let retained = segments(path)?;
    let first = match retained.get(1) {
        Some((index, _)) if *index > 1 => *index,
        _ => return Ok(None),
    };
    let name = path
        .file_name()
        .ok_or("journal path has no file name")?
        .to_string_lossy()
        .into_owned();
    let archive = directory(path).join("archive");
    let mut gap = Gap {
        needed: (1..first).collect(),
        archived: Vec::new(),
        transformed: Vec::new(),
    };
    let entries: Vec<String> = match std::fs::read_dir(&archive) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(err(error)),
    };
    for index in 1..first {
        let exact = format!("{name}.seg{index:06}");
        let dotted = format!("{exact}.");
        if entries.contains(&exact) {
            gap.archived.push(index);
        } else if entries.iter().any(|e| e.starts_with(&dotted)) {
            gap.transformed.push(index);
        }
    }
    Ok(Some(gap))
}
/// A retained segment before the active one.
#[derive(Debug, Clone)]
struct Sealed {
    index: u64,
    path: PathBuf,
    bytes: u64,
    /// Sequence of its first record (or of the next one, when empty).
    first: u64,
}
/// Upper bounds on the archived segments of one journal in `archive/`.
/// None: unbounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ArchiveLimit {
    pub maximum_bytes: Option<u64>,
    pub maximum_segments: Option<usize>,
}
/// An archived segment deleted by `prune_archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pruned {
    pub index: u64,
    pub path: PathBuf,
    pub bytes: u64,
}

/// Independently stored Core WAL prefix, verified through the first retained
/// frame that extends it. Segment zero is copied for the source identity.
#[derive(Debug, Serialize)]
pub struct AuditHandoff {
    pub archived_segments: u64,
    pub through_sequence: u64,
    pub through_chain_sha256: String,
    pub first_retained_sequence: u64,
    pub released_local_segments: u64,
}

/// Copy the original archived prefix to an independent directory. The Core
/// writer fence keeps the files and the retained successor fixed throughout.
pub(crate) fn handoff_audit_prefix(
    path: &Path,
    max_record: usize,
    destination: &Path,
    release_local_copies: bool,
    verify_scope: impl FnOnce() -> Result<()>,
    verify_recovery: impl FnOnce(u64) -> Result<()>,
) -> Result<AuditHandoff> {
    let source_archive = directory(path).join("archive");
    let destination = std::fs::canonicalize(destination).map_err(err)?;
    if !destination.is_dir()
        || destination == std::fs::canonicalize(directory(path)).map_err(err)?
    {
        return Err("Core audit destination must be a separate directory".into());
    }
    let writer_fence = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(err)?;
    writer_fence.try_lock().map_err(err)?;
    verify_scope()?;
    let reader = Journal::reader(path, max_record)?;
    let first_retained = reader
        .scan
        .segments
        .get(1)
        .map(|(index, _)| *index)
        .filter(|&index| index > 1)
        .ok_or("Core WAL has no archived prefix")?;
    if std::fs::canonicalize(&source_archive).is_ok_and(|local| destination == local) {
        return Err("Core audit destination is the local archive directory".into());
    }
    let canonical = |index| {
        let file = segment_path(path, index);
        file.file_name()
            .map(|name| destination.join(name))
            .ok_or("invalid Core WAL segment name")
    };
    copy_audit_segment(path, &canonical(0)?)?;
    let mut local_copies = Vec::new();
    for index in 1..first_retained {
        let target = canonical(index)?;
        let local = source_archive.join(target.file_name().ok_or("invalid archive segment name")?);
        match std::fs::symlink_metadata(&local) {
            Ok(metadata) if metadata.is_file() => {
                copy_audit_segment(&local, &target)?;
                local_copies.push(local);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_file()) {
                    return Err(format!("original Core WAL segment {index} is unavailable"));
                }
                File::open(&target)
                    .and_then(|file| file.sync_all())
                    .map_err(err)?;
            }
            result => {
                return Err(format!(
                    "invalid local Core audit segment {index}: {result:?}"
                ));
            }
        }
    }
    sync_directory(&destination)?;

    let mut reader = Journal::with_original_archive_prefix(path, reader, Some(&destination))?;
    let (first_retained_sequence, hash) = reader.authenticate_archive_boundary(first_retained)?;
    let through_sequence = first_retained_sequence - 1;
    let mut released_local_segments = 0;
    if release_local_copies {
        if !local_copies.is_empty() {
            verify_recovery(through_sequence)?;
        }
        for local in local_copies {
            std::fs::remove_file(local).map_err(err)?;
            released_local_segments += 1;
        }
        // A retry also makes removals from an interrupted attempt durable.
        if source_archive.is_dir() {
            sync_directory(&source_archive)?;
        }
    }
    Ok(AuditHandoff {
        archived_segments: first_retained - 1,
        through_sequence,
        through_chain_sha256: hex(&hash),
        first_retained_sequence,
        released_local_segments,
    })
}

fn copy_audit_segment(source: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_file() && same_content(source, target)? => {
            return File::open(target)
                .and_then(|file| file.sync_all())
                .map_err(err);
        }
        Ok(_) => return Err(format!("Core audit copy differs at {}", target.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(err(error)),
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(err)?
        .as_nanos();
    let name = target
        .file_name()
        .ok_or("invalid Core audit destination name")?;
    let temporary = directory(target).join(format!(
        ".{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        nonce,
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(err)?;
    let copied = (|| {
        std::io::copy(&mut File::open(source).map_err(err)?, &mut file).map_err(err)?;
        file.sync_all().map_err(err)?;
        std::fs::hard_link(&temporary, target).map_err(err)
    })();
    let removed = std::fs::remove_file(&temporary).map_err(err);
    copied.and(removed)
}
/// Delete the oldest archived segments of the journal at `path` until both
/// bounds of `limit` hold, then make the deletion durable. Archived segments
/// are outside the chain a resume reads (a checkpoint covers them), so this
/// removes history only, never state.
pub fn prune_archive(path: &Path, limit: ArchiveLimit) -> Result<Vec<Pruned>> {
    if limit.maximum_bytes.is_none() && limit.maximum_segments.is_none() {
        return Ok(Vec::new());
    }
    let archive = directory(path).join("archive");
    let name = path
        .file_name()
        .ok_or("journal path has no file name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.seg");
    let entries = match std::fs::read_dir(&archive) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(err(error)),
    };
    // Every file of one segment counts together: the segment itself, its
    // compressed form (`.seg000003.zst`, from the compression hook) and a
    // copy kept beside another chain's (`.seg000003.conflict1`).
    let mut found: BTreeMap<u64, Vec<(PathBuf, u64)>> = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(err)?;
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = file.strip_prefix(&prefix) else {
            continue;
        };
        let digits = rest.split_once('.').map_or(rest, |(d, _)| d);
        if digits.len() >= 6
            && digits.bytes().all(|b| b.is_ascii_digit())
            && !rest.ends_with(".tmp")
            && entry.file_type().map_err(err)?.is_file()
        {
            let bytes = entry.metadata().map_err(err)?.len();
            found
                .entry(digits.parse().map_err(err)?)
                .or_default()
                .push((entry.path(), bytes));
        }
    }
    let mut total: u64 = found.values().flatten().map(|f| f.1).sum();
    let mut count = found.len();
    let mut pruned = Vec::new();
    for (index, files) in found {
        let over = limit.maximum_bytes.is_some_and(|m| total > m)
            || limit.maximum_segments.is_some_and(|m| count > m);
        if !over {
            break;
        }
        for (path, bytes) in files {
            std::fs::remove_file(&path).map_err(err)?;
            total -= bytes;
            pruned.push(Pruned { index, path, bytes });
        }
        count -= 1;
    }
    if !pruned.is_empty() {
        sync_directory(&archive)?;
    }
    Ok(pruned)
}
/// What starts one journal file read on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Segment 0 of the journal (`BMMWAL01`/`BMMWAL02`), not a continuation
    /// segment (`BMMWALS1`).
    pub first_file: bool,
    /// Sequence of the file's first record, and the frame hash it chains to.
    pub first_sequence: u64,
    pub previous_hash: [u8; 32],
}
/// Read-only validator of one journal file, segment 0 or any continuation
/// segment, wherever it lies (in place or in `archive/`). Checksums and the
/// chain inside the file are verified; linking files to each other is the
/// caller's job (`FileHeader` against the previous file's `head`). A strict
/// prefix of a final frame ends iteration and is reported by `torn`.
pub struct FileReader {
    file: std::io::BufReader<File>,
    header: FileHeader,
    max_record: usize,
    offset: u64,
    end: u64,
    next: u64,
    hash: [u8; 32],
    torn: Option<(u64, u64)>,
    done: bool,
}
impl FileReader {
    /// `format` is the journal's (from its segment 0); a continuation
    /// segment does not name it. It is used only to vet an incomplete final
    /// frame.
    pub fn open(path: &Path, max_record: usize) -> Result<Self> {
        check_capacity(max_record)?;
        let mut file = File::open(path).map_err(err)?;
        let end = file.metadata().map_err(err)?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        let (header, offset) = if &magic == MAGIC_V2 || &magic == SEGMENT_MAGIC {
            if end < SEGMENT_HEADER {
                return Err("journal header missing".into());
            }
            let mut rest = [0; (SEGMENT_HEADER - 8) as usize];
            file.read_exact(&mut rest).map_err(err)?;
            let first_file = &magic == MAGIC_V2;
            (
                FileHeader {
                    first_file,
                    first_sequence: u64::from_le_bytes(rest[..8].try_into().map_err(err)?),
                    previous_hash: rest[8..].try_into().map_err(err)?,
                },
                SEGMENT_HEADER,
            )
        } else {
            return Err("journal schema mismatch".into());
        };
        Ok(Self {
            file: std::io::BufReader::with_capacity(1 << 20, file),
            header,
            max_record,
            offset,
            end,
            next: header.first_sequence,
            hash: header.previous_hash,
            torn: None,
            done: false,
        })
    }
    pub fn header(&self) -> FileHeader {
        self.header
    }
    /// Next sequence and last frame hash after the records read so far.
    pub fn head(&self) -> (u64, [u8; 32]) {
        (self.next, self.hash)
    }
    /// Offset and length of an incomplete final frame, once iteration ended.
    pub fn torn(&self) -> Option<(u64, u64)> {
        self.torn
    }
    /// File length when opened.
    pub fn bytes(&self) -> u64 {
        self.end
    }
    fn step(&mut self) -> Result<Option<Record>> {
        let remaining = self.end - self.offset;
        if remaining == 0 {
            return Ok(None);
        }
        if remaining < 4 {
            self.torn = Some((self.offset, remaining));
            return Ok(None);
        }
        let mut len = [0; 4];
        self.file.read_exact(&mut len).map_err(err)?;
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > self.max_record {
            return Err("journal record bound".into());
        }
        let frame = n as u64 + FRAMING;
        if remaining < frame {
            let mut partial = vec![0; (remaining - 4) as usize];
            self.file.read_exact(&mut partial).map_err(err)?;
            check_torn(&partial, n, self.next, self.hash)?;
            self.torn = Some((self.offset, remaining));
            return Ok(None);
        }
        let mut bytes = vec![0; n];
        self.file.read_exact(&mut bytes).map_err(err)?;
        let mut hash = [0; 32];
        self.file.read_exact(&mut hash).map_err(err)?;
        if hash != <[u8; 32]>::from(Sha256::digest(&bytes)) {
            return Err(format!(
                "journal checksum failure at offset {}",
                self.offset
            ));
        }
        let mut record: Record = serde_json::from_slice(&bytes).map_err(err)?;
        if record.sequence != self.next || record.previous_hash != self.hash {
            return Err(format!("journal chain failure at offset {}", self.offset));
        }
        self.next = self.next.checked_add(1).ok_or("sequence overflow")?;
        self.hash = hash;
        self.offset += frame;
        record.frame_hash = hash;
        Ok(Some(record))
    }
}
impl Iterator for FileReader {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let step = self.step();
        if !matches!(step, Ok(Some(_))) {
            self.done = true;
        }
        step.transpose()
    }
}
/// Sequential validator over the retained segments, each with a length
/// snapshot taken when it is opened.
struct Scan {
    /// First sequence of the open segment.
    first: u64,
    segments: Vec<(u64, PathBuf)>,
    /// Position in `segments` of the open file.
    current: usize,
    writable: bool,
    /// Original-history readers may follow a retained segment moved by archival.
    live_archive: Option<PathBuf>,
    file: File,
    max_record: usize,
    frame_bytes: Vec<u8>,
    /// End of the last validated frame in the open segment.
    offset: u64,
    frame_start: Option<u64>,
    end: u64,
    /// Validated sizes of the segments before the open one.
    sealed: Vec<Sealed>,
    next: u64,
    hash: [u8; 32],
    /// Segment 0 handle holding the writer lock.
    anchor: Option<File>,
}
impl Scan {
    fn open(path: &Path, max_record: usize, writable: bool) -> Result<Self> {
        let segments = segments(path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(writable);
        let mut file = options.open(path).map_err(err)?;
        let anchor = if writable {
            // The writer fence is always taken on segment 0, which is never
            // archived, before anything is read.
            file.try_lock().map_err(err)?;
            Some(file.try_clone().map_err(err)?)
        } else {
            None
        };
        let end = file.metadata().map_err(err)?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        let (next, hash) = if &magic == MAGIC_V2 {
            if end < SEGMENT_HEADER {
                return Err("journal header missing".into());
            }
            let mut header = [0; (SEGMENT_HEADER - 8) as usize];
            file.read_exact(&mut header).map_err(err)?;
            // A damaged start or hash fails the chain check of the first frame.
            let start = u64::from_le_bytes(header[..8].try_into().map_err(err)?);
            (start, header[8..].try_into().map_err(err)?)
        } else {
            return Err("journal schema mismatch".into());
        };
        Ok(Self {
            first: next,
            segments,
            current: 0,
            writable,
            live_archive: None,
            file,
            max_record,
            frame_bytes: Vec::new(),
            offset: SEGMENT_HEADER,
            frame_start: None,
            end,
            sealed: Vec::new(),
            next,
            hash,
            anchor,
        })
    }
    fn seek_to_cut(
        &mut self,
        pos: ReadPosition,
        cut: (u64, [u8; 32]),
        authenticate: bool,
    ) -> Result<bool> {
        let Ok(index) = self
            .segments
            .binary_search_by_key(&pos.segment, |entry| entry.0)
        else {
            return Ok(false);
        };
        let path = &self.segments[index].1;
        let mut options = OpenOptions::new();
        options.read(true).write(self.writable);
        let mut file = options.open(path).map_err(err)?;
        let end = file.metadata().map_err(err)?.len();
        if pos.offset < SEGMENT_HEADER + FRAMING || pos.offset > end {
            return Err("invalid checkpoint WAL offset".into());
        }
        let mut header = [0; SEGMENT_HEADER as usize];
        file.read_exact(&mut header).map_err(err)?;
        let magic = if pos.segment == 0 {
            MAGIC_V2
        } else {
            SEGMENT_MAGIC
        };
        let first = u64::from_le_bytes(header[8..16].try_into().map_err(err)?);
        if &header[..8] != magic || first == 0 || first > cut.0 {
            return Err("checkpoint WAL segment header mismatch".into());
        }
        let frame_start = match (authenticate, pos.frame_start) {
            (false, start) => {
                // Incremental replay already owns the predecessor state and
                // authenticates the next frame against this expected cut.
                file.seek(SeekFrom::Start(pos.offset - 32)).map_err(err)?;
                let mut hash = [0; 32];
                file.read_exact(&mut hash).map_err(err)?;
                if hash != cut.1 {
                    return Err("checkpoint WAL offset does not match committed hash".into());
                }
                start
            }
            (true, Some(start)) => {
                let size = pos
                    .offset
                    .checked_sub(start)
                    .and_then(|size| size.checked_sub(FRAMING))
                    .filter(|&size| size > 0 && size <= self.max_record as u64)
                    .ok_or("invalid checkpoint WAL frame length")?;
                if start < SEGMENT_HEADER || (start == SEGMENT_HEADER) != (cut.0 == first) {
                    return Err("invalid checkpoint WAL frame start".into());
                }
                file.seek(SeekFrom::Start(start)).map_err(err)?;
                let mut len = [0; 4];
                file.read_exact(&mut len).map_err(err)?;
                if u64::from(u32::from_le_bytes(len)) != size {
                    return Err("checkpoint WAL frame length differs from its bookmark".into());
                }
                let mut bytes = vec![0; size as usize];
                file.read_exact(&mut bytes).map_err(err)?;
                let mut stored_hash = [0; 32];
                file.read_exact(&mut stored_hash).map_err(err)?;
                let hash: [u8; 32] = Sha256::digest(&bytes).into();
                if hash != cut.1 || stored_hash != cut.1 {
                    return Err("checkpoint WAL frame does not match committed hash".into());
                }
                let frame: FrameLink = serde_json::from_slice(&bytes).map_err(err)?;
                if frame.sequence != cut.0 {
                    return Err("checkpoint WAL frame sequence differs from its bookmark".into());
                }
                if start == SEGMENT_HEADER && frame.previous_hash != header[16..48] {
                    return Err("checkpoint WAL frame does not extend its segment header".into());
                }
                Some(start)
            }
            (true, None) => return Err("checkpoint WAL bookmark lacks the frame start".into()),
        };
        if self.writable {
            let mut sealed = Vec::with_capacity(index);
            let mut previous_first = None;
            for (segment, path) in &self.segments[..index] {
                let mut prefix = File::open(path).map_err(err)?;
                let bytes = prefix.metadata().map_err(err)?.len();
                let mut header = [0; SEGMENT_HEADER as usize];
                prefix.read_exact(&mut header).map_err(err)?;
                let magic = if *segment == 0 {
                    MAGIC_V2
                } else {
                    SEGMENT_MAGIC
                };
                let start = u64::from_le_bytes(header[8..16].try_into().map_err(err)?);
                if &header[..8] != magic
                    || start == 0
                    || start >= first
                    || previous_first.is_some_and(|previous| start <= previous)
                {
                    return Err("checkpoint WAL prefix segment header mismatch".into());
                }
                sealed.push(Sealed {
                    index: *segment,
                    path: path.clone(),
                    bytes,
                    first: start,
                });
                previous_first = Some(start);
            }
            self.sealed = sealed;
        }
        self.current = index;
        self.first = first;
        self.file = file;
        self.end = end;
        self.offset = pos.offset;
        self.frame_start = frame_start;
        self.next = cut.0.checked_add(1).ok_or("journal sequence overflow")?;
        self.hash = cut.1;
        Ok(true)
    }

    fn path(&self) -> &Path {
        &self.segments[self.current].1
    }
    fn last(&self) -> bool {
        self.current + 1 == self.segments.len()
    }
    /// Seal the open segment and open the next one, checking its header
    /// against the chain. After a gap (archived segments) the header starts
    /// the retained chain.
    fn advance(&mut self) -> Result<()> {
        let (index, path) = self.segments[self.current].clone();
        let (next_index, next_path) = self.segments[self.current + 1].clone();
        let mut options = OpenOptions::new();
        options.read(true).write(self.writable);
        let mut file = match options.open(&next_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(archive) = self.live_archive.as_ref() else {
                    return Err(err(error));
                };
                if directory(&next_path) != directory(archive) {
                    return Err(err(error));
                }
                let name = next_path
                    .file_name()
                    .ok_or("journal segment lacks a file name")?;
                let archived = archive.join(name);
                if !std::fs::symlink_metadata(&archived).is_ok_and(|metadata| metadata.is_file()) {
                    return Err(err(error));
                }
                let file = options.open(&archived).map_err(err)?;
                self.segments[self.current + 1].1 = archived;
                file
            }
            Err(error) => return Err(err(error)),
        };
        let end = file.metadata().map_err(err)?.len();
        if end < SEGMENT_HEADER {
            return Err("journal segment header missing".into());
        }
        let mut header = [0; SEGMENT_HEADER as usize];
        file.read_exact(&mut header).map_err(err)?;
        if &header[..8] != SEGMENT_MAGIC {
            return Err("journal segment schema mismatch".into());
        }
        let start = u64::from_le_bytes(header[8..16].try_into().map_err(err)?);
        let previous: [u8; 32] = header[16..48].try_into().map_err(err)?;
        if next_index == index + 1 {
            if start != self.next || previous != self.hash {
                return Err("journal chain failure across segments".into());
            }
        } else if start <= self.next {
            return Err("journal chain failure across archived segments".into());
        }
        self.sealed.push(Sealed {
            index,
            path,
            bytes: self.end,
            first: self.first,
        });
        self.first = start;
        self.current += 1;
        self.file = file;
        self.offset = SEGMENT_HEADER;
        self.frame_start = None;
        self.end = end;
        self.next = start;
        self.hash = previous;
        Ok(())
    }
    fn step(&mut self) -> Result<Step<Record>> {
        let mut step = self.step_with(|bytes| {
            let record: Record = serde_json::from_slice(bytes).map_err(err)?;
            let sequence = record.sequence;
            let previous = record.previous_hash;
            Ok((record, sequence, previous))
        })?;
        if let Step::Record(record) = &mut step {
            record.frame_hash = self.hash;
        }
        Ok(step)
    }
    fn step_with<T>(
        &mut self,
        decode: impl Fn(&[u8]) -> Result<(T, u64, [u8; 32])>,
    ) -> Result<Step<T>> {
        loop {
            match self.step_segment(&decode)? {
                Step::End if !self.last() => self.advance()?,
                Step::Torn if !self.last() => {
                    return Err("journal incomplete frame inside a sealed segment".into());
                }
                step => return Ok(step),
            }
        }
    }
    fn step_segment<T>(
        &mut self,
        decode: impl FnOnce(&[u8]) -> Result<(T, u64, [u8; 32])>,
    ) -> Result<Step<T>> {
        let remaining = self.end - self.offset;
        if remaining == 0 {
            return Ok(Step::End);
        }
        if remaining < 4 {
            return Ok(Step::Torn);
        }
        let mut len = [0; 4];
        self.file.read_exact(&mut len).map_err(err)?;
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > self.max_record {
            return Err("journal record bound".into());
        }
        let frame = n as u64 + FRAMING;
        if remaining < frame {
            let mut partial = vec![0; (remaining - 4) as usize];
            self.file.read_exact(&mut partial).map_err(err)?;
            check_torn(&partial, n, self.next, self.hash)?;
            return Ok(Step::Torn);
        }
        self.frame_bytes.resize(n, 0);
        self.file.read_exact(&mut self.frame_bytes).map_err(err)?;
        let mut hash = [0; 32];
        self.file.read_exact(&mut hash).map_err(err)?;
        let actual: [u8; 32] = Sha256::digest(&self.frame_bytes).into();
        if hash != actual {
            return Err("journal checksum failure".into());
        }
        let (record, sequence, previous) = decode(&self.frame_bytes)?;
        if sequence != self.next || previous != self.hash {
            return Err("journal chain failure".into());
        }
        self.next = self.next.checked_add(1).ok_or("sequence overflow")?;
        self.hash = hash;
        self.frame_start = Some(self.offset);
        self.offset += frame;
        Ok(Step::Record(record))
    }
    fn strict_refusal(&self) -> String {
        format!(
            "journal torn tail: {} incomplete bytes at offset {} of {}; strict tail policy refuses to resume",
            self.end - self.offset,
            self.offset,
            self.path().display()
        )
    }
    /// The bytes after the last valid frame. Bounded by one maximum frame.
    fn torn_tail(&mut self) -> Result<(TornTail, Vec<u8>)> {
        let mut bytes = vec![0; (self.end - self.offset) as usize];
        self.file.seek(SeekFrom::Start(self.offset)).map_err(err)?;
        self.file.read_exact(&mut bytes).map_err(err)?;
        let tail = TornTail {
            offset: self.offset,
            bytes: bytes.len() as u64,
            sha256: hex(&Sha256::digest(&bytes)),
            quarantine: None,
        };
        Ok((tail, bytes))
    }
    /// Copy the torn bytes to `quarantine/` and make that durable before the
    /// last segment is shortened. Safe to repeat after a crash at any step.
    fn repair(&mut self) -> Result<TornTail> {
        let path = self.path().to_path_buf();
        let (mut tail, bytes) = self.torn_tail()?;
        let parent = directory(&path);
        let quarantine = parent.join("quarantine");
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&quarantine) {
            Ok(()) => sync_directory(parent)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(err(error)),
        }
        let name = path.file_name().ok_or("journal path has no file name")?;
        let copy = quarantine.join(format!(
            "{}.{}.{}.torn",
            name.to_string_lossy(),
            tail.offset,
            tail.sha256
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&copy) {
            Ok(mut file) => {
                file.write_all(&bytes).map_err(err)?;
                file.sync_all().map_err(err)?;
            }
            // Left by an earlier attempt that stopped before truncation.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut existing = Vec::new();
                File::open(&copy)
                    .map_err(err)?
                    .take(bytes.len() as u64 + 1)
                    .read_to_end(&mut existing)
                    .map_err(err)?;
                if existing != bytes {
                    return Err("journal quarantine file exists with different content".into());
                }
                File::open(&copy).and_then(|f| f.sync_all()).map_err(err)?;
            }
            Err(error) => return Err(err(error)),
        }
        sync_directory(&quarantine)?;
        self.file.set_len(self.offset).map_err(err)?;
        self.file.sync_all().map_err(err)?;
        sync_directory(parent)?;
        self.file.seek(SeekFrom::Start(self.offset)).map_err(err)?;
        self.end = self.offset;
        tail.quarantine = Some(copy);
        Ok(tail)
    }
}
#[derive(Deserialize)]
struct FrameLink {
    sequence: u64,
    #[serde(deserialize_with = "deserialize_hex_hash")]
    previous_hash: [u8; 32],
    #[serde(rename = "payload")]
    _payload: serde::de::IgnoredAny,
}

/// Streaming validated records with memory bounded by the maximum frame size.
pub struct RecordReader {
    scan: Scan,
    policy: TailPolicy,
    torn: Option<TornTail>,
    done: bool,
}
/// Physical position immediately after a verified frame. The logical cut is
/// stored by the consumer together with its state and authenticated on resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadPosition {
    segment: u64,
    offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame_start: Option<u64>,
}

impl ReadPosition {
    /// A segment transition also warrants persisting a consumer's bookmark.
    pub fn checkpoint_due_after(self, prior: Self, bytes: u64) -> bool {
        self.segment > prior.segment
            || (self.segment == prior.segment && self.offset.saturating_sub(prior.offset) >= bytes)
    }
}

impl RecordReader {
    /// Verify the same chain used to read the archived records up through
    /// the first live segment, even if a requested cut precedes it.
    pub(crate) fn authenticate_archive_boundary(
        &mut self,
        first_retained: u64,
    ) -> Result<(u64, [u8; 32])> {
        loop {
            let prefix = self.head();
            if !self.verify_successor()? {
                return Err("no retained frame authenticates the Core audit prefix".into());
            }
            if self.read_position().segment >= first_retained {
                return Ok(prefix);
            }
        }
    }

    pub(crate) fn has_reached_segment(&self, segment: u64) -> bool {
        self.read_position().segment >= segment
    }

    pub fn read_position(&self) -> ReadPosition {
        ReadPosition {
            segment: self.scan.segments[self.scan.current].0,
            offset: self.scan.offset,
            frame_start: self.scan.frame_start,
        }
    }

    /// Seek using a saved position. The next frame must continue the saved
    /// sequence and hash. If the bookmark segment was archived, the caller
    /// may still establish the chain through the first retained successor.
    pub(crate) fn seek_after(&mut self, pos: ReadPosition, cut: (u64, [u8; 32])) -> Result<bool> {
        self.scan.seek_to_cut(pos, cut, false)
    }

    /// Authenticate the next contiguous frame without allocating its event payload.
    /// Callers use this for proof of lineage, when no state transition is needed.
    pub fn verify_successor(&mut self) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let expected = self.scan.next;
        let outcome = self.scan.step_with(|bytes| {
            let record: FrameLink = serde_json::from_slice(bytes).map_err(err)?;
            Ok((record.sequence, record.sequence, record.previous_hash))
        });
        if matches!(&outcome, Ok(Step::Record(sequence)) if *sequence == expected) {
            return Ok(true);
        }
        self.done = true;
        match outcome {
            Ok(Step::End) => Ok(false),
            Ok(Step::Torn) => Err(self.scan.strict_refusal()),
            Ok(Step::Record(_)) => Err("journal successor crosses an archived gap".into()),
            Err(reason) => Err(reason),
        }
    }

    /// The incomplete final frame skipped under `TailPolicy::RepairTorn`.
    /// Known once iteration has finished; the source file is never modified.
    pub fn torn(&self) -> Option<&TornTail> {
        self.torn.as_ref()
    }
    /// Chain head after the last validated record: its next sequence and
    /// frame hash.
    pub fn head(&self) -> (u64, [u8; 32]) {
        (self.scan.next, self.scan.hash)
    }
}
impl Iterator for RecordReader {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.scan.step() {
            Ok(Step::Record(record)) => Some(Ok(record)),
            Ok(Step::End) => {
                self.done = true;
                None
            }
            Ok(Step::Torn) => {
                self.done = true;
                if self.policy == TailPolicy::Strict {
                    return Some(Err(self.scan.strict_refusal()));
                }
                match self.scan.torn_tail() {
                    Ok((tail, _)) => {
                        self.torn = Some(tail);
                        None
                    }
                    Err(error) => Some(Err(error)),
                }
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
/// Group-commit bounds for deferred appends (see `Journal::append_deferred`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupCommit {
    /// Commit once this many records are pending.
    pub maximum_records: usize,
    /// Commit once this many frame bytes are pending (bounds memory).
    pub maximum_bytes: usize,
    /// Commit once the oldest pending record is this old.
    pub maximum_age: Duration,
}
impl Default for GroupCommit {
    fn default() -> Self {
        Self {
            maximum_records: 1024,
            maximum_bytes: 4 << 20,
            maximum_age: Duration::from_millis(5),
        }
    }
}
/// Runs before every fsync of the journal it is installed on; see
/// `Journal::set_barrier`.
pub type Barrier = Box<dyn FnMut() -> Result<()> + Send>;
pub struct Journal {
    file: Option<Box<dyn DurableWrite>>,
    flush: Option<FlushInFlight>,
    reader_group: bool,
    /// Logical chain head, including pending (not yet durable) records.
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    poisoned: bool,
    /// Logical size, including pending frames; every budget check uses it.
    bytes_written: u64,
    /// Bytes staged by this writer, never reduced by archiving.
    appended: u64,
    maximum_bytes: Option<u64>,
    /// Distances below `maximum_bytes`; `reserved_bytes <= soft_bytes`.
    soft_bytes: u64,
    reserved_bytes: u64,
    /// Complete frames accepted by `append_deferred` and not yet written.
    pending: Vec<u8>,
    pending_records: usize,
    pending_since: Option<Instant>,
    group: GroupCommit,
    barrier: Option<Barrier>,
    /// Commits that wrote and fsynced a pending batch, since open.
    fsyncs: u64,
    /// Chain head, total size and active segment size at the last fsync.
    durable: (u64, [u8; 32], u64, u64),
    /// Segment 0; empty when no rotation is configured.
    path: PathBuf,
    /// Segment 0 handle holding the writer lock while later segments are active.
    _anchor: Option<File>,
    segment_bytes: Option<u64>,
    active: u64,
    /// Logical size of the active segment, including pending frames.
    active_bytes: u64,
    last_frame_start: Option<u64>,
    /// First sequence of the active segment.
    active_first: u64,
    /// Retained segments before the active one.
    sealed: VecDeque<Sealed>,
    /// Bytes kept beside the journal on its behalf (checkpoints), counted
    /// against the byte budget with the segments.
    companion_bytes: u64,
    /// Archive outcomes other than a plain move, until taken.
    archive_notes: Vec<ArchiveNote>,
}

type JournalCut = (u64, [u8; 32], u64, u64);
type FlushResult = (Box<dyn DurableWrite>, Result<()>);

struct FlushInFlight {
    task: std::thread::JoinHandle<FlushResult>,
    cut: JournalCut,
    records: usize,
}
/// A sealed segment whose name was already taken in `archive/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveNote {
    pub index: u64,
    /// The file already in `archive/` under the segment's name.
    pub existing: PathBuf,
    /// Where the segment went: None when it was byte-identical to `existing`
    /// (already archived; the in-place copy was deleted), else the suffixed
    /// name it was archived under.
    pub stored: Option<PathBuf>,
}
/// Whether two files have the same bytes.
fn same_content(a: &Path, b: &Path) -> Result<bool> {
    let (mut a, mut b) = (File::open(a).map_err(err)?, File::open(b).map_err(err)?);
    if a.metadata().map_err(err)?.len() != b.metadata().map_err(err)?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = read_full(&mut a, &mut x)?;
        let m = read_full(&mut b, &mut y)?;
        if n != m || x[..n] != y[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}
fn read_full(file: &mut File, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]).map_err(err)? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}
/// Remove the temporary segment headers an interrupted rotation of the
/// journal at `path` left behind. Only its writer rotates, and the caller
/// holds the writer lock.
fn remove_stale_segment_temporaries(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .ok_or("journal path has no file name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.seg");
    let mut removed = false;
    for entry in std::fs::read_dir(directory(path)).map_err(err)? {
        let entry = entry.map_err(err)?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some(digits) = file
            .strip_prefix(&prefix)
            .and_then(|f| f.strip_suffix(".tmp"))
            && digits.len() >= 6
            && digits.bytes().all(|b| b.is_ascii_digit())
            && entry.file_type().map_err(err)?.is_file()
        {
            std::fs::remove_file(entry.path()).map_err(err)?;
            removed = true;
        }
    }
    if removed {
        sync_directory(directory(path))?;
    }
    Ok(())
}
/// Where a new journal's chain starts.
struct Start {
    next: u64,
    hash: [u8; 32],
}
impl Journal {
    pub(crate) fn maximum_record_bytes(&self) -> usize {
        self.max_record
    }
    fn segmented_writer(
        file: Box<dyn DurableWrite>,
        Start { next, hash }: Start,
        max_record: usize,
        path: PathBuf,
        anchor: Option<File>,
        (active, active_bytes, active_first, last_frame_start): (u64, u64, u64, Option<u64>),
        sealed: Vec<Sealed>,
    ) -> Self {
        let bytes = sealed.iter().map(|s| s.bytes).sum::<u64>() + active_bytes;
        Self {
            file: Some(file),
            flush: None,
            reader_group: false,
            next,
            hash,
            max_record,
            poisoned: false,
            bytes_written: bytes,
            appended: 0,
            maximum_bytes: None,
            soft_bytes: 0,
            reserved_bytes: 0,
            pending: Vec::new(),
            pending_records: 0,
            pending_since: None,
            group: GroupCommit::default(),
            fsyncs: 0,
            barrier: None,
            durable: (next, hash, bytes, active_bytes),
            path,
            _anchor: anchor,
            segment_bytes: None,
            active,
            active_bytes,
            last_frame_start,
            active_first,
            sealed: sealed.into(),
            companion_bytes: 0,
            archive_notes: Vec::new(),
        }
    }
    /// A new V2 journal whose chain starts at sequence 1.
    pub fn create(path: &Path, max_record: usize) -> Result<Self> {
        Self::create_at(path, max_record, 1, [0; 32])
    }
    /// A new V2 journal whose first record will be `next`, chained to
    /// `previous`: the continuation of a chain covered by a checkpoint.
    pub fn create_at(
        path: &Path,
        max_record: usize,
        next: u64,
        previous: [u8; 32],
    ) -> Result<Self> {
        check_capacity(max_record)?;
        if next == 0 {
            return Err("journal chain cannot start at sequence zero".into());
        }
        let mut options = OpenOptions::new();
        options.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if segments(path)?.len() > 1 {
            return Err("journal segments already exist".into());
        }
        let mut file = options.open(path).map_err(err)?;
        file.try_lock().map_err(err)?;
        let mut header = Vec::with_capacity(SEGMENT_HEADER as usize);
        header.extend_from_slice(MAGIC_V2);
        header.extend_from_slice(&next.to_le_bytes());
        header.extend_from_slice(&previous);
        file.write_all(&header).map_err(err)?;
        file.sync_all().map_err(err)?;
        sync_directory(directory(path))?;
        let anchor = file.try_clone().map_err(err)?;
        Ok(Self::segmented_writer(
            Box::new(file),
            Start {
                next,
                hash: previous,
            },
            max_record,
            path.to_path_buf(),
            Some(anchor),
            (0, SEGMENT_HEADER, next, None),
            Vec::new(),
        ))
    }
    /// Logical chain head: the next sequence and the hash of the last record
    /// accepted (pending ones included).
    pub fn head(&self) -> (u64, [u8; 32]) {
        (self.next, self.hash)
    }
    /// The current writer's most recent committed frame in the active segment.
    pub(crate) fn committed_position(&self) -> Result<ReadPosition> {
        let frame_start = self
            .last_frame_start
            .filter(|_| {
                self.durable.0 == self.next
                    && self.durable.1 == self.hash
                    && self.durable.3 == self.active_bytes
            })
            .ok_or("journal head lacks a committed frame bookmark")?;
        Ok(ReadPosition {
            segment: self.active,
            offset: self.active_bytes,
            frame_start: Some(frame_start),
        })
    }
    /// Share only this writer's retained log with the instance's reader group.
    /// Open each ordinary segment itself before changing its mode.
    #[cfg(unix)]
    pub fn allow_reader_group(&mut self) -> Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        for (_, path) in segments(&self.path)? {
            let segment = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(err)?;
            if !segment.metadata().map_err(err)?.is_file() {
                return Err("journal segment is not regular".into());
            }
            segment
                .set_permissions(std::fs::Permissions::from_mode(0o640))
                .map_err(err)?;
        }
        self.reader_group = true;
        Ok(())
    }
    /// Bytes this writer has staged; archiving does not reduce it.
    pub fn appended_bytes(&self) -> u64 {
        self.appended
    }
    /// Bytes kept beside the journal on its behalf (checkpoint files), also
    /// counted against the byte budget. Set by the owner after each change.
    pub fn set_companion_bytes(&mut self, bytes: u64) {
        self.companion_bytes = bytes;
    }
    /// Everything the byte budget counts.
    pub(crate) fn used(&self) -> u64 {
        self.bytes_written.saturating_add(self.companion_bytes)
    }
    /// Archive outcomes other than a plain move since the last call.
    pub fn take_archive_notes(&mut self) -> Vec<ArchiveNote> {
        std::mem::take(&mut self.archive_notes)
    }
    /// Rotate to a new segment file before a record would grow the active one
    /// past `limit`. None (default) keeps one file. Each segment starts with a
    /// header naming its first sequence and previous hash, so the chain is
    /// verified across segments and from the first retained one.
    pub fn set_segment_bytes(&mut self, limit: Option<u64>) -> Result<()> {
        if let Some(limit) = limit {
            if self.path.as_os_str().is_empty() {
                return Err("journal without a path cannot rotate".into());
            }
            // A record larger than the limit gets a segment of its own.
            if limit <= SEGMENT_HEADER + FRAMING {
                return Err("journal segment size below one record".into());
            }
        }
        self.segment_bytes = limit;
        Ok(())
    }
    /// First sequence of the first continuation segment still in place:
    /// every archived record comes before it.
    pub fn first_retained_sequence(&self) -> u64 {
        self.sealed
            .iter()
            .find(|s| s.index > 0)
            .map_or(self.active_first, |s| s.first)
    }
    /// Sealed segments retained in the chain, segment 0 included.
    pub fn sealed_segments(&self) -> usize {
        self.sealed.len()
    }
    /// Retention: move sealed continuation segments, except the newest
    /// `keep`, to `archive/` next to the journal. Segment 0 (the writer lock
    /// and identity header) is never moved. Sealed segments were fsynced when
    /// they were sealed. Archived bytes leave the byte budget; the archive is
    /// the operator's to ship or delete. Resume and readers start the chain
    /// again at the first retained continuation segment.
    pub fn archive_sealed(&mut self, keep: usize) -> Result<Vec<PathBuf>> {
        let movable = self.sealed.len()
            - usize::from(
                self.sealed
                    .front()
                    .is_some_and(|segment| segment.index == 0),
            );
        self.archive_oldest(movable.saturating_sub(keep))
    }
    /// Move to `archive/` every sealed continuation segment whose records all
    /// have sequences up to `sequence`, oldest first: the part of the chain a
    /// durable checkpoint at `sequence` covers. Segment 0 stays.
    pub fn archive_through(&mut self, sequence: u64) -> Result<Vec<PathBuf>> {
        let mut count = 0;
        for (position, segment) in self.sealed.iter().enumerate() {
            let next_first = self
                .sealed
                .get(position + 1)
                .map_or(self.active_first, |s| s.first);
            if segment.index == 0 {
                continue;
            }
            // The segment ends just before the next one starts.
            if next_first.saturating_sub(1) > sequence {
                break;
            }
            count += 1;
        }
        self.archive_oldest(count)
    }
    /// Move the `count` oldest sealed continuation segments to `archive/`.
    fn archive_oldest(&mut self, count: usize) -> Result<Vec<PathBuf>> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let position = usize::from(
            self.sealed
                .front()
                .is_some_and(|segment| segment.index == 0),
        );
        let count = count.min(self.sealed.len().saturating_sub(position));
        if count == 0 {
            return Ok(Vec::new());
        }
        let parent = directory(&self.path).to_path_buf();
        let archive = parent.join("archive");
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&archive) {
            Ok(()) => sync_directory(&parent)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(err(error)),
        }
        let mut moved = Vec::new();
        // Oldest first, so a crash leaves a contiguous retained run.
        for _ in 0..count {
            let Sealed {
                index, path, bytes, ..
            } = self.sealed[position].clone();
            let name = archive.join(path.file_name().ok_or("segment without a name")?);
            let target = if name.symlink_metadata().is_err() {
                std::fs::rename(&path, &name).map_err(err)?;
                name
            } else if same_content(&path, &name)? {
                // Already archived (an interrupted earlier move, or an
                // operator's copy): the in-place copy is redundant.
                std::fs::remove_file(&path).map_err(err)?;
                self.archive_notes.push(ArchiveNote {
                    index,
                    existing: name.clone(),
                    stored: None,
                });
                name
            } else {
                // Another chain's segment (a WAL rebuilt beside an old
                // archive): keep both, never overwrite.
                let mut n = 0u32;
                let stored = loop {
                    n = n.checked_add(1).ok_or("too many archive name conflicts")?;
                    let mut candidate = name.clone().into_os_string();
                    candidate.push(format!(".conflict{n}"));
                    let candidate = PathBuf::from(candidate);
                    if candidate.symlink_metadata().is_err() {
                        break candidate;
                    }
                };
                std::fs::rename(&path, &stored).map_err(err)?;
                self.archive_notes.push(ArchiveNote {
                    index,
                    existing: name,
                    stored: Some(stored.clone()),
                });
                stored
            };
            sync_directory(&archive)?;
            sync_directory(&parent)?;
            let _ = self.sealed.remove(position);
            self.bytes_written -= bytes;
            self.durable.2 -= bytes;
            if let Some(flush) = &mut self.flush {
                flush.cut.2 -= bytes;
            }
            moved.push(target);
        }
        Ok(moved)
    }
    /// Seal the active segment (all pending frames durable in it) and open
    /// the next one. Its header is made durable under a temporary name and
    /// renamed, so a retained segment always has a complete header.
    fn rotate(&mut self) -> Result<()> {
        self.commit()?;
        self.poisoned = true;
        let index = self.active.checked_add(1).ok_or("segment index overflow")?;
        let path = segment_path(&self.path, index);
        let mut temporary = path.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let mut header = Vec::with_capacity(SEGMENT_HEADER as usize);
        header.extend_from_slice(SEGMENT_MAGIC);
        header.extend_from_slice(&self.next.to_le_bytes());
        header.extend_from_slice(&self.hash);
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(err)?;
        #[cfg(unix)]
        if self.reader_group {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o640))
                .map_err(err)?;
        }
        file.write_all(&header).map_err(err)?;
        file.sync_all().map_err(err)?;
        std::fs::rename(&temporary, &path).map_err(err)?;
        sync_directory(directory(&path))?;
        let previous = segment_path(&self.path, self.active);
        self.sealed.push_back(Sealed {
            index: self.active,
            path: previous,
            bytes: self.active_bytes,
            first: self.active_first,
        });
        self.file = Some(Box::new(file));
        self.active = index;
        self.active_first = self.next;
        self.active_bytes = SEGMENT_HEADER;
        self.last_frame_start = None;
        self.bytes_written += SEGMENT_HEADER;
        self.durable = (self.next, self.hash, self.bytes_written, self.active_bytes);
        self.poisoned = false;
        Ok(())
    }
    /// Commits that wrote and fsynced a pending batch since this writer
    /// was opened (a measurement; header and rotation syncs not counted).
    pub fn fsyncs(&self) -> u64 {
        self.fsyncs
    }
    fn rotation_due(&self, frame: u64) -> bool {
        self.segment_bytes.is_some_and(|limit| {
            self.active_bytes > SEGMENT_HEADER && self.active_bytes + frame > limit
        })
    }
    /// Bound the complete file, including header and record framing. Existing
    /// history is never truncated to meet a new limit.
    pub fn set_maximum_bytes(&mut self, limit: u64) -> Result<()> {
        if limit < self.used() {
            return Err("journal already exceeds byte budget".into());
        }
        if limit < self.soft_bytes {
            return Err("journal byte budget below its reserves".into());
        }
        self.maximum_bytes = Some(limit);
        Ok(())
    }
    /// Split the byte budget. Beyond `maximum - soft` Risk records are refused;
    /// the final `reserved` bytes admit Safety records only. Both default to
    /// zero, which keeps one hard limit for every class.
    pub fn set_reserves(&mut self, soft: u64, reserved: u64) -> Result<()> {
        let limit = self
            .maximum_bytes
            .ok_or("journal reserves require a byte budget")?;
        if reserved > soft || soft > limit {
            return Err("invalid journal reserves".into());
        }
        self.soft_bytes = soft;
        self.reserved_bytes = reserved;
        Ok(())
    }
    /// True once the file has grown past the soft watermark. The owner should
    /// stop adding risk and start its exit while the reserve lasts.
    pub fn past_soft_watermark(&self) -> bool {
        self.maximum_bytes
            .is_some_and(|limit| self.used() > limit - self.soft_bytes)
    }
    /// True once a maximum-size Risk record could be refused by the soft
    /// watermark. Latching a halt here means no Risk record is ever refused
    /// for budget before the halt is durable. False without reserves.
    pub fn risk_headroom_exhausted(&self) -> bool {
        self.maximum_bytes.is_some_and(|limit| {
            self.soft_bytes > 0
                && self
                    .used()
                    .saturating_add(self.max_record as u64)
                    .saturating_add(FRAMING)
                    .saturating_add(if self.segment_bytes.is_some() {
                        SEGMENT_HEADER
                    } else {
                        0
                    })
                    > limit - self.soft_bytes
        })
    }
    /// True once a maximum-size Routine record could be refused by the
    /// safety reserve. The owner should stop feeding routine (public market)
    /// records before they start failing. False without reserves.
    pub fn routine_headroom_exhausted(&self) -> bool {
        self.maximum_bytes.is_some_and(|limit| {
            self.reserved_bytes > 0
                && self
                    .used()
                    .saturating_add(self.max_record as u64)
                    .saturating_add(FRAMING)
                    .saturating_add(if self.segment_bytes.is_some() {
                        SEGMENT_HEADER
                    } else {
                        0
                    })
                    > limit - self.reserved_bytes
        })
    }
    /// Durable append: returns only after this record and every record
    /// appended before it (deferred ones included) are written and fsynced,
    /// with the barrier run first.
    pub fn append<T: Serialize>(&mut self, event: &T) -> Result<u64> {
        self.append_class(event, Class::Routine)
    }
    /// Budget refusals are decided before any byte is written and do not
    /// poison the writer.
    pub fn append_class<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        let sequence = self.stage(event, class)?;
        self.commit()?;
        Ok(sequence)
    }
    /// Group commit: the record joins the chain now and becomes durable with
    /// the next durable append or `commit`, or here once a `GroupCommit`
    /// bound is reached. It must not be the last record before an external
    /// effect: whoever sends after it commits first.
    pub fn append_deferred<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        let sequence = self.stage(event, class)?;
        if self.commit_due() {
            self.commit()?;
        }
        Ok(sequence)
    }
    /// Queue the audit of a cancellation against an already durable order.
    /// Rotation is deferred to the next ordinary append so it cannot wait
    /// on storage before this cancellation's socket permit.
    pub(crate) fn stage_cancel_audit<T: Serialize>(&mut self, event: &T) -> Result<u64> {
        self.stage_record(event, Class::Safety, false)
    }
    pub fn set_group_commit(&mut self, group: GroupCommit) -> Result<()> {
        if group.maximum_records == 0 || group.maximum_bytes == 0 {
            return Err("invalid group commit bounds".into());
        }
        self.group = group;
        Ok(())
    }
    /// Run `barrier` before every fsync of this journal. A barrier failure
    /// poisons the writer and nothing pending is written. Used to make the
    /// raw evidence WAL durable before core records derived from it.
    pub fn set_barrier(&mut self, barrier: Barrier) {
        self.barrier = Some(barrier);
    }
    /// Records accepted but not yet durable.
    pub fn pending_records(&self) -> usize {
        self.pending_records + self.flush.as_ref().map_or(0, |flush| flush.records)
    }
    /// A `GroupCommit` bound is reached.
    pub fn commit_due(&self) -> bool {
        self.pending_records > 0
            && (self.pending_records >= self.group.maximum_records
                || self.pending.len() >= self.group.maximum_bytes
                || self
                    .pending_since
                    .is_some_and(|t| t.elapsed() >= self.group.maximum_age))
    }
    /// Write every pending frame with one `write_all` and one fsync, after the
    /// barrier. A failure poisons the writer and leaves the durable chain head.
    pub fn commit(&mut self) -> Result<()> {
        self.finish_flush(true)?;
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        if self.pending_records == 0 {
            return Ok(());
        }
        self.poisoned = true;
        let result = (|| -> Result<()> {
            if let Some(barrier) = &mut self.barrier {
                barrier()?;
            }
            let file = self.file.as_mut().ok_or("missing journal file")?;
            file.write_all(&self.pending).map_err(err)?;
            file.durable_sync().map_err(err)
        })();
        if let Err(error) = result {
            (self.next, self.hash, self.bytes_written, self.active_bytes) = self.durable;
            self.pending.clear();
            self.pending_records = 0;
            self.pending_since = None;
            return Err(error);
        }
        self.pending.clear();
        self.pending_records = 0;
        self.pending_since = None;
        self.durable = (self.next, self.hash, self.bytes_written, self.active_bytes);
        self.poisoned = false;
        self.fsyncs = self.fsyncs.saturating_add(1);
        Ok(())
    }

    /// Stage an order attempt, then move its ordered byte prefix to the
    /// durability worker. The caller may stage later facts while it runs.
    pub(crate) fn append_async<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        self.finish_flush(false)?;
        if self.flush.is_some() {
            return Err("order admission journal flush is still in progress".into());
        }
        let sequence = self.stage(event, class)?;
        self.flush_pending_async()?;
        Ok(sequence)
    }

    pub(crate) fn flush_pending_async(&mut self) -> Result<()> {
        self.finish_flush(false)?;
        if self.flush.is_some() || self.pending_records == 0 {
            return Ok(());
        }
        // Close the evidence cut before handing off the Core bytes. The
        // worker must never take the ingress evidence journal's mutex.
        if let Some(barrier) = &mut self.barrier
            && let Err(reason) = barrier()
        {
            self.fail_flush();
            return Err(reason);
        }
        let mut file = self.file.take().ok_or("missing journal file")?;
        let bytes = std::mem::take(&mut self.pending);
        let records = std::mem::take(&mut self.pending_records);
        self.pending_since = None;
        let task = std::thread::Builder::new()
            .name("core-wal-flush".into())
            .spawn(move || {
                let result = file.write_all(&bytes).and_then(|_| file.durable_sync()).map_err(err);
                (file, result)
            });
        match task {
            Ok(task) => {
                self.flush = Some(FlushInFlight {
                    task,
                    cut: (self.next, self.hash, self.bytes_written, self.active_bytes),
                    records,
                });
                Ok(())
            }
            Err(reason) => {
                self.fail_flush();
                Err(err(reason))
            }
        }
    }

    pub(crate) fn sequence_durable(&mut self, sequence: u64) -> Result<bool> {
        self.finish_flush(false)?;
        Ok(sequence < self.durable.0)
    }

    pub(crate) fn flush_in_progress(&mut self) -> Result<bool> {
        self.finish_flush(false)?;
        Ok(self.flush.is_some())
    }

    fn finish_flush(&mut self, wait: bool) -> Result<()> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        if !self.flush.as_ref().is_some_and(|flush| wait || flush.task.is_finished()) {
            return Ok(());
        }
        let flush = self.flush.take().ok_or("missing journal flush")?;
        match flush.task.join() {
            Ok((file, result)) => {
                self.file = Some(file);
                if let Err(reason) = result {
                    self.fail_flush();
                    return Err(reason);
                }
            }
            Err(_) => {
                self.fail_flush();
                return Err("journal flush worker panicked".into());
            }
        }
        self.durable = flush.cut;
        self.fsyncs = self.fsyncs.saturating_add(1);
        Ok(())
    }

    fn fail_flush(&mut self) {
        self.poisoned = true;
        (self.next, self.hash, self.bytes_written, self.active_bytes) = self.durable;
        self.pending.clear();
        self.pending_records = 0;
        self.pending_since = None;
    }
    /// Validate, budget and frame one record onto the pending batch.
    fn stage<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        self.stage_record(event, class, true)
    }

    fn stage_record<T: Serialize>(&mut self, event: &T, class: Class, allow_rotation: bool) -> Result<u64> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let payload = serde_json::to_value(event).map_err(err)?;
        let sequence = self.next;
        let bytes = encode(sequence, self.hash, &payload)?;
        if bytes.len() > self.max_record {
            return Err("record capacity exceeded".into());
        }
        let next = self
            .next
            .checked_add(1)
            .ok_or("journal sequence overflow")?;
        let frame = bytes.len() as u64 + FRAMING;
        let rotate = allow_rotation && self.rotation_due(frame);
        let resulting_bytes = self
            .bytes_written
            .checked_add(frame)
            .and_then(|n| n.checked_add(if rotate { SEGMENT_HEADER } else { 0 }))
            .ok_or("journal byte count overflow")?;
        if let Some(limit) = self.maximum_bytes {
            let resulting_bytes = resulting_bytes.saturating_add(self.companion_bytes);
            if resulting_bytes > limit {
                return Err("journal total byte budget exceeded".into());
            }
            match class {
                Class::Risk if resulting_bytes > limit - self.soft_bytes => {
                    return Err(
                        "journal soft byte budget reached; risk-increasing record refused".into(),
                    );
                }
                Class::Routine if resulting_bytes > limit - self.reserved_bytes => {
                    return Err("journal safety reserve reached; routine record refused".into());
                }
                _ => {}
            }
        }
        if rotate {
            self.rotate()?;
        }
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        // Each frame is contiguous in the batch, so a crash during the one
        // write leaves complete frames and at most a prefix of one more.
        self.pending.reserve(bytes.len() + FRAMING as usize);
        self.pending
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.pending.extend_from_slice(&bytes);
        self.pending.extend_from_slice(&hash);
        self.pending_records += 1;
        self.pending_since.get_or_insert_with(Instant::now);
        self.hash = hash;
        self.appended += resulting_bytes - self.bytes_written;
        self.bytes_written = resulting_bytes;
        self.last_frame_start = Some(self.active_bytes);
        self.active_bytes += frame;
        self.next = next;
        Ok(sequence)
    }
    /// Resume under the writer lock without retaining historical payloads.
    /// A torn tail is quarantined and truncated only after the complete chain
    /// and visitor validate, and only under `TailPolicy::RepairTorn`.
    pub fn resume_with_policy(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        mut visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<(Self, Option<TornTail>)> {
        Self::resume_from_position(path, max_record, policy, None, &mut visit)
    }

    /// Authenticate the checkpoint frame under the writer fence, then recover
    /// only its suffix. Covered segment headers retain disk-budget metadata.
    pub(crate) fn resume_after_position(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
        mut visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<(Self, Option<TornTail>)> {
        Self::resume_from_position(path, max_record, policy, Some((position, cut)), &mut visit)
    }

    fn resume_from_position(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        bookmark: Option<(ReadPosition, (u64, [u8; 32]))>,
        mut visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<(Self, Option<TornTail>)> {
        check_capacity(max_record)?;
        let mut scan = Scan::open(path, max_record, true)?;
        if let Some((position, cut)) = bookmark
            && !scan.seek_to_cut(position, cut, true)?
        {
            return Err("checkpoint WAL bookmark no longer retained".into());
        }
        // Authenticate any checkpoint before cleanup or tail repair.
        remove_stale_segment_temporaries(path)?;
        let torn = loop {
            match scan.step()? {
                Step::Record(record) => visit(&record)?,
                Step::End => break false,
                Step::Torn => break true,
            }
        };
        let repaired = match (torn, policy) {
            (false, _) => None,
            (true, TailPolicy::Strict) => return Err(scan.strict_refusal()),
            (true, TailPolicy::RepairTorn) => Some(scan.repair()?),
        };
        let active = scan.segments[scan.current].0;
        Ok((
            Self::segmented_writer(
                Box::new(scan.file),
                Start {
                    next: scan.next,
                    hash: scan.hash,
                },
                max_record,
                path.to_path_buf(),
                scan.anchor,
                (active, scan.offset, scan.first, scan.frame_start),
                scan.sealed,
            ),
            repaired,
        ))
    }
    pub fn reader(path: &Path, max_record: usize) -> Result<RecordReader> {
        Self::reader_with_policy(path, max_record, TailPolicy::Strict)
    }
    /// Start at a retained bookmark and require subsequent records to extend its hash.
    pub fn reader_after_position(
        path: &Path,
        max_record: usize,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
    ) -> Result<RecordReader> {
        let mut reader = Self::reader(path, max_record)?;
        if !reader.scan.seek_to_cut(position, cut, true)?
            || reader.head()
                != (
                    cut.0.checked_add(1).ok_or("journal sequence overflow")?,
                    cut.1,
                )
        {
            return Err("consumer bookmark no longer retained".into());
        }
        Ok(reader)
    }

    /// Authenticate a durable consumer bookmark before using it for archival.
    pub fn verify_read_position(
        path: &Path,
        max_record: usize,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
    ) -> Result<()> {
        let mut reader = Self::reader_after_position(path, max_record, position, cut)?;
        // Archival also needs a retained successor that extends this frame.
        if !reader.verify_successor()? {
            return Err("awaiting committed successor for archival".into());
        }
        Ok(())
    }
    /// Recover initial learning evidence only from the uninterrupted live WAL.
    /// Once archival starts, the learning checkpoint supplies the start cut.
    pub(crate) fn learning_genesis_reader(path: &Path, max_record: usize) -> Result<RecordReader> {
        let reader = Self::reader(path, max_record)?;
        if reader.head() != (1, [0; 32])
            || reader
                .scan
                .segments
                .get(1)
                .is_some_and(|(first, _)| *first > 1)
        {
            return Err(
                "learning recovery requires a current checkpoint after Core WAL archival".into(),
            );
        }
        Ok(reader)
    }

    pub(crate) fn original_history_reader(
        path: &Path,
        max_record: usize,
        audit_archive: Option<&Path>,
    ) -> Result<(RecordReader, Option<u64>)> {
        let reader = Self::reader(path, max_record)?;
        let boundary = reader
            .scan
            .segments
            .get(1)
            .map(|(index, _)| *index)
            .filter(|index| *index > 1);
        let mut reader = Self::with_original_archive_prefix(path, reader, audit_archive)?;
        reader.scan.live_archive = Some(directory(path).join("archive"));
        Ok((reader, boundary))
    }

    /// Use only the original sealed segments. Scan verifies each boundary
    /// against its predecessor, including the return to the active directory.
    fn with_original_archive_prefix(
        path: &Path,
        mut reader: RecordReader,
        audit_archive: Option<&Path>,
    ) -> Result<RecordReader> {
        if reader.head() != (1, [0; 32]) {
            return Err("original history requires the canonical WAL genesis".into());
        }
        if let Some((first, _)) = reader.scan.segments.get(1)
            && *first > 1
        {
            let archive = audit_archive
                .map(Path::to_path_buf)
                .unwrap_or_else(|| directory(path).join("archive"));
            if audit_archive.is_some() {
                let genesis = archive.join(path.file_name().ok_or("invalid Core WAL name")?);
                if !std::fs::symlink_metadata(&genesis).is_ok_and(|metadata| metadata.is_file())
                    || !same_content(path, &genesis)?
                {
                    return Err(
                        "independent Core audit segment zero differs from the retained original"
                            .into(),
                    );
                }
            }
            let mut prefix = Vec::new();
            for index in 1..*first {
                let original = segment_path(path, index);
                let file = archive.join(original.file_name().ok_or("invalid segment name")?);
                if !std::fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()) {
                    return Err(format!(
                        "original WAL segment {index} is missing or unavailable in the archive"
                    ));
                }
                prefix.push((index, file));
            }
            reader.scan.segments.splice(1..1, prefix);
        }
        Ok(reader)
    }
    /// Read-only. Under `RepairTorn` an incomplete final frame ends iteration
    /// and is reported by `RecordReader::torn`; the file is left as it is.
    pub fn reader_with_policy(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
    ) -> Result<RecordReader> {
        check_capacity(max_record)?;
        Ok(RecordReader {
            scan: Scan::open(path, max_record, false)?,
            policy,
            torn: None,
            done: false,
        })
    }
}
/// Best effort: records already accepted reach the disk when the writer goes
/// away without a final commit. Nothing external ever depended on them.
impl Drop for Journal {
    fn drop(&mut self) {
        if !self.poisoned && self.pending_records() > 0 {
            let _ = self.commit();
        }
    }
}
