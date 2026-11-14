//! Versioned, hash-chained write-ahead journal. A failed append poisons the writer.
//!
//! Frame: `u32 LE length | JSON record | SHA-256(JSON record)`, written with one
//! `write_all`. A crash can still leave a strict prefix of the final frame; the
//! tail is then Torn. Anything else that fails validation is Corrupt.
//!
//! Two formats, chosen by the magic of segment 0 and kept for the life of
//! the journal. `BMMWAL01` (V1): 8-byte header, chain starts at sequence 1,
//! `previous_hash` is a JSON array of 32 integers. `BMMWAL02` (V2): 48-byte
//! header naming the first sequence and previous hash (a chain may start
//! after a checkpoint), `previous_hash` is 64 lowercase hex digits. V1
//! journals are still read, resumed and appended to in V1.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use trading_types::Result;
const MAGIC: &[u8; 8] = b"BMMWAL01";
const MAGIC_V2: &[u8; 8] = b"BMMWAL02";
/// On-disk record format of one journal (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    V1,
    V2,
}
impl Format {
    /// Bytes before the first frame of segment 0.
    fn head(self) -> u64 {
        match self {
            Format::V1 => 8,
            Format::V2 => SEGMENT_HEADER,
        }
    }
}
/// Length prefix plus checksum.
const FRAMING: u64 = 36;
#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub sequence: u64,
    /// Read from either format; serialized here in V1 form.
    #[serde(deserialize_with = "either_hash")]
    pub previous_hash: [u8; 32],
    pub payload: serde_json::Value,
}
/// V1 integer array or V2 hex string.
fn either_hash<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<[u8; 32], D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        Bytes([u8; 32]),
        Hex(String),
    }
    match Either::deserialize(deserializer)? {
        Either::Bytes(bytes) => Ok(bytes),
        Either::Hex(text) => {
            parse_hex(&text).ok_or_else(|| serde::de::Error::custom("invalid hex hash"))
        }
    }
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
/// The record bytes `format` writes.
fn encode<T: Serialize>(
    format: Format,
    sequence: u64,
    previous: [u8; 32],
    payload: &T,
) -> Result<Vec<u8>> {
    match format {
        Format::V1 => serde_json::to_vec(&Record {
            sequence,
            previous_hash: previous,
            payload: serde_json::to_value(payload).map_err(err)?,
        }),
        Format::V2 => serde_json::to_vec(&WireV2 {
            sequence,
            previous_hash: &hex(&previous),
            payload,
        }),
    }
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
/// Read-only classification of a journal's tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tail {
    Clean,
    /// `bytes` after `offset` are a strict prefix of the next frame.
    Torn {
        offset: u64,
        bytes: u64,
    },
    /// Validation failed in the frame starting at `offset`.
    Corrupt {
        offset: u64,
        reason: String,
    },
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
fn check_torn(
    format: Format,
    partial: &[u8],
    length: usize,
    sequence: u64,
    previous: [u8; 32],
) -> Result<()> {
    // Field order is fixed by the format, so the head of the next frame is known.
    let mut expected = encode(format, sequence, previous, &serde_json::Value::Null)?;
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
enum Step {
    Record(Record),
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
    format: Format,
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
    pub fn open(path: &Path, max_record: usize, format: Option<Format>) -> Result<Self> {
        check_capacity(max_record)?;
        let mut file = File::open(path).map_err(err)?;
        let end = file.metadata().map_err(err)?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        let (format, header, offset) = if &magic == MAGIC {
            (
                Format::V1,
                FileHeader {
                    first_file: true,
                    first_sequence: 1,
                    previous_hash: [0; 32],
                },
                Format::V1.head(),
            )
        } else if &magic == MAGIC_V2 || &magic == SEGMENT_MAGIC {
            if end < SEGMENT_HEADER {
                return Err("journal header missing".into());
            }
            let mut rest = [0; (SEGMENT_HEADER - 8) as usize];
            file.read_exact(&mut rest).map_err(err)?;
            let first_file = &magic == MAGIC_V2;
            (
                if first_file {
                    Format::V2
                } else {
                    format.unwrap_or(Format::V2)
                },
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
            format,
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
    pub fn format(&self) -> Format {
        self.format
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
            check_torn(self.format, &partial, n, self.next, self.hash)?;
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
        let record: Record = serde_json::from_slice(&bytes).map_err(err)?;
        if record.sequence != self.next || record.previous_hash != self.hash {
            return Err(format!("journal chain failure at offset {}", self.offset));
        }
        self.next = self.next.checked_add(1).ok_or("sequence overflow")?;
        self.hash = hash;
        self.offset += frame;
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
    format: Format,
    /// First sequence of the open segment.
    first: u64,
    segments: Vec<(u64, PathBuf)>,
    /// Position in `segments` of the open file.
    current: usize,
    writable: bool,
    file: File,
    max_record: usize,
    /// End of the last validated frame in the open segment.
    offset: u64,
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
        let (format, next, hash) = if &magic == MAGIC {
            (Format::V1, 1, [0; 32])
        } else if &magic == MAGIC_V2 {
            if end < SEGMENT_HEADER {
                return Err("journal header missing".into());
            }
            let mut header = [0; (SEGMENT_HEADER - 8) as usize];
            file.read_exact(&mut header).map_err(err)?;
            // A damaged start or hash fails the chain check of the first frame.
            let start = u64::from_le_bytes(header[..8].try_into().map_err(err)?);
            (Format::V2, start, header[8..].try_into().map_err(err)?)
        } else {
            return Err("journal schema mismatch".into());
        };
        Ok(Self {
            format,
            first: next,
            segments,
            current: 0,
            writable,
            file,
            max_record,
            offset: format.head(),
            end,
            sealed: Vec::new(),
            next,
            hash,
            anchor,
        })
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
        let mut file = options.open(&next_path).map_err(err)?;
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
        self.end = end;
        self.next = start;
        self.hash = previous;
        Ok(())
    }
    fn step(&mut self) -> Result<Step> {
        loop {
            match self.step_segment()? {
                Step::End if !self.last() => self.advance()?,
                Step::Torn if !self.last() => {
                    return Err("journal incomplete frame inside a sealed segment".into());
                }
                step => return Ok(step),
            }
        }
    }
    fn step_segment(&mut self) -> Result<Step> {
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
            check_torn(self.format, &partial, n, self.next, self.hash)?;
            return Ok(Step::Torn);
        }
        let mut bytes = vec![0; n];
        self.file.read_exact(&mut bytes).map_err(err)?;
        let mut hash = [0; 32];
        self.file.read_exact(&mut hash).map_err(err)?;
        let actual: [u8; 32] = Sha256::digest(&bytes).into();
        if hash != actual {
            return Err("journal checksum failure".into());
        }
        let record: Record = serde_json::from_slice(&bytes).map_err(err)?;
        if record.sequence != self.next || record.previous_hash != self.hash {
            return Err("journal chain failure".into());
        }
        self.next = self.next.checked_add(1).ok_or("sequence overflow")?;
        self.hash = hash;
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
/// Streaming validated records: memory is bounded by max_record, not log age.
pub struct RecordReader {
    scan: Scan,
    policy: TailPolicy,
    torn: Option<TornTail>,
    done: bool,
}
impl RecordReader {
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
    pub fn format(&self) -> Format {
        self.scan.format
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
    format: Format,
    file: Box<dyn DurableWrite>,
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
    /// While set, the age bound is not checked at appends (`hold_age`):
    /// the records of one ingress batch share the batch's closing commit.
    age_held: bool,
    barrier: Option<Barrier>,
    /// Commits that wrote and fsynced a pending batch, since open.
    fsyncs: u64,
    /// Chain head, total size and active segment size at the last fsync.
    durable: (u64, [u8; 32], u64, u64),
    /// Segment 0; empty for test sinks, which never rotate.
    path: PathBuf,
    /// Segment 0 handle holding the writer lock while later segments are active.
    _anchor: Option<File>,
    segment_bytes: Option<u64>,
    active: u64,
    /// Logical size of the active segment, including pending frames.
    active_bytes: u64,
    /// First sequence of the active segment.
    active_first: u64,
    /// Retained segments before the active one.
    sealed: Vec<Sealed>,
    /// Bytes kept beside the journal on its behalf (checkpoints), counted
    /// against the byte budget with the segments.
    companion_bytes: u64,
    /// Archive outcomes other than a plain move, until taken.
    archive_notes: Vec<ArchiveNote>,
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
    format: Format,
    next: u64,
    hash: [u8; 32],
}
impl Journal {
    #[cfg(any(test, feature = "fault-injection"))]
    fn writer(
        file: Box<dyn DurableWrite>,
        next: u64,
        hash: [u8; 32],
        bytes: u64,
        max_record: usize,
    ) -> Self {
        Self::segmented_writer(
            file,
            Start {
                format: Format::V2,
                next,
                hash,
            },
            max_record,
            PathBuf::new(),
            None,
            (0, bytes, next),
            Vec::new(),
        )
    }
    fn segmented_writer(
        file: Box<dyn DurableWrite>,
        Start { format, next, hash }: Start,
        max_record: usize,
        path: PathBuf,
        anchor: Option<File>,
        (active, active_bytes, active_first): (u64, u64, u64),
        sealed: Vec<Sealed>,
    ) -> Self {
        let bytes = sealed.iter().map(|s| s.bytes).sum::<u64>() + active_bytes;
        Self {
            format,
            file,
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
            age_held: false,
            fsyncs: 0,
            barrier: None,
            durable: (next, hash, bytes, active_bytes),
            path,
            _anchor: anchor,
            segment_bytes: None,
            active,
            active_bytes,
            active_first,
            sealed,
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
                format: Format::V2,
                next,
                hash: previous,
            },
            max_record,
            path.to_path_buf(),
            Some(anchor),
            (0, SEGMENT_HEADER, next),
            Vec::new(),
        ))
    }
    /// Record format of this journal.
    pub fn format(&self) -> Format {
        self.format
    }
    /// Logical chain head: the next sequence and the hash of the last record
    /// accepted (pending ones included).
    pub fn head(&self) -> (u64, [u8; 32]) {
        (self.next, self.hash)
    }
    /// Bytes this writer has staged; archiving does not reduce it.
    pub fn appended_bytes(&self) -> u64 {
        self.appended
    }
    /// Bytes counted against the budget: retained segments plus pending frames.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
    /// Bytes kept beside the journal on its behalf (checkpoint files), also
    /// counted against the byte budget. Set by the owner after each change.
    pub fn set_companion_bytes(&mut self, bytes: u64) {
        self.companion_bytes = bytes;
    }
    pub fn companion_bytes(&self) -> u64 {
        self.companion_bytes
    }
    /// Everything the byte budget counts.
    fn used(&self) -> u64 {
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
        let movable = self.sealed.iter().filter(|s| s.index > 0).count();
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
        let movable: Vec<_> = self
            .sealed
            .iter()
            .filter(|s| s.index > 0)
            .map(|s| s.index)
            .collect();
        let count = count.min(movable.len());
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
        for index in movable.into_iter().take(count) {
            let position = self
                .sealed
                .iter()
                .position(|s| s.index == index)
                .ok_or("sealed segment missing")?;
            let Sealed { path, bytes, .. } = self.sealed[position].clone();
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
            self.sealed.remove(position);
            self.bytes_written -= bytes;
            self.durable.2 -= bytes;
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
        file.write_all(&header).map_err(err)?;
        file.sync_all().map_err(err)?;
        std::fs::rename(&temporary, &path).map_err(err)?;
        sync_directory(directory(&path))?;
        let previous = segment_path(&self.path, self.active);
        self.sealed.push(Sealed {
            index: self.active,
            path: previous,
            bytes: self.active_bytes,
            first: self.active_first,
        });
        self.file = Box::new(file);
        self.active = index;
        self.active_first = self.next;
        self.active_bytes = SEGMENT_HEADER;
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
        let header = if self.active == 0 {
            self.format.head()
        } else {
            SEGMENT_HEADER
        };
        self.segment_bytes
            .is_some_and(|limit| self.active_bytes > header && self.active_bytes + frame > limit)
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
    /// Age of the oldest record accepted but not yet durable.
    pub fn pending_age(&self) -> Option<Duration> {
        self.pending_since.map(|t| t.elapsed())
    }
    /// Records accepted but not yet durable.
    pub fn pending_records(&self) -> usize {
        self.pending_records
    }
    /// A `GroupCommit` bound is reached.
    pub fn commit_due(&self) -> bool {
        self.pending_records > 0
            && (self.pending_records >= self.group.maximum_records
                || self.pending.len() >= self.group.maximum_bytes
                || self
                    .pending_since
                    .is_some_and(|t| !self.age_held && t.elapsed() >= self.group.maximum_age))
    }
    /// Holds (true) or releases (false) the age bound of group commit. The
    /// record and byte bounds still apply, and a durable append still
    /// commits everything pending first; the caller commits when it
    /// releases the hold (the service: at the end of each ingress batch, so
    /// one batch is one fsync).
    pub fn hold_age(&mut self, held: bool) {
        self.age_held = held;
    }
    /// Write every pending frame with one `write_all` and one fsync, after the
    /// barrier. A failure poisons the writer and leaves the durable chain head.
    pub fn commit(&mut self) -> Result<()> {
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
            self.file.write_all(&self.pending).map_err(err)?;
            self.file.durable_sync().map_err(err)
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
    /// Validate, budget and frame one record onto the pending batch.
    fn stage<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let payload = serde_json::to_value(event).map_err(err)?;
        let sequence = self.next;
        let bytes = encode(self.format, sequence, self.hash, &payload)?;
        if bytes.len() > self.max_record {
            return Err("record capacity exceeded".into());
        }
        let next = self
            .next
            .checked_add(1)
            .ok_or("journal sequence overflow")?;
        let frame = bytes.len() as u64 + FRAMING;
        let rotate = self.rotation_due(frame);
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
        self.active_bytes += frame;
        self.next = next;
        Ok(sequence)
    }
    /// Acquire the execution fence before reading, and keep it for the entire
    /// writer lifetime. An incomplete or corrupt tail is never silently repaired.
    pub fn resume(path: &Path, max_record: usize) -> Result<(Self, Vec<Record>)> {
        let mut records = Vec::new();
        let journal = Self::resume_with(path, max_record, |record| {
            records.push(Record {
                sequence: record.sequence,
                previous_hash: record.previous_hash,
                payload: record.payload.clone(),
            });
            Ok(())
        })?;
        Ok((journal, records))
    }
    /// Resume under the writer lock without retaining historical payloads.
    /// The visitor runs after each record has passed chain/checksum validation;
    /// rejecting a header or record never grants a writable journal.
    pub fn resume_with(
        path: &Path,
        max_record: usize,
        visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<Self> {
        Self::resume_with_policy(path, max_record, TailPolicy::Strict, visit).map(|(j, _)| j)
    }
    /// As `resume_with`, with an explicit decision for an incomplete final
    /// frame. The file is modified only under `RepairTorn`, only after every
    /// complete record validated and the visitor accepted it, and only after
    /// the dropped bytes are durable in `quarantine/` next to the journal.
    pub fn resume_with_policy(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        mut visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<(Self, Option<TornTail>)> {
        check_capacity(max_record)?;
        let mut scan = Scan::open(path, max_record, true)?;
        // Under the writer lock now.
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
                    format: scan.format,
                    next: scan.next,
                    hash: scan.hash,
                },
                max_record,
                path.to_path_buf(),
                scan.anchor,
                (active, scan.offset, scan.first),
                scan.sealed,
            ),
            repaired,
        ))
    }
    pub fn resume_streaming(path: &Path, max_record: usize) -> Result<Self> {
        Self::resume_with(path, max_record, |_| Ok(()))
    }
    pub fn reader(path: &Path, max_record: usize) -> Result<RecordReader> {
        Self::reader_with_policy(path, max_record, TailPolicy::Strict)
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
    pub fn read(path: &Path, max_record: usize) -> Result<Vec<Record>> {
        Self::reader(path, max_record)?.collect()
    }
    /// Classify the tail without locking or modifying the file.
    pub fn inspect_tail(path: &Path, max_record: usize) -> Result<Tail> {
        check_capacity(max_record)?;
        let mut scan = Scan::open(path, max_record, false)?;
        loop {
            match scan.step() {
                Ok(Step::Record(_)) => {}
                Ok(Step::End) => return Ok(Tail::Clean),
                Ok(Step::Torn) => {
                    return Ok(Tail::Torn {
                        offset: scan.offset,
                        bytes: scan.end - scan.offset,
                    });
                }
                Err(reason) => {
                    return Ok(Tail::Corrupt {
                        offset: scan.offset,
                        reason,
                    });
                }
            }
        }
    }
}
/// Best effort: records already accepted reach the disk when the writer goes
/// away without a final commit. Nothing external ever depended on them.
impl Drop for Journal {
    fn drop(&mut self) {
        if !self.poisoned && self.pending_records > 0 {
            let _ = self.commit();
        }
    }
}

#[cfg(test)]
mod group_commit_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Fresh directory under the system temp dir (mm-core has no tempfile).
    pub(super) struct TempDir(PathBuf);
    impl TempDir {
        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    pub(super) fn tempdir() -> TempDir {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mm-core-journal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn on_disk(path: &Path) -> Vec<u64> {
        Journal::read(path, 1 << 20)
            .unwrap()
            .iter()
            .map(|r| r.sequence)
            .collect()
    }

    #[test]
    fn deferred_records_reach_disk_with_the_next_durable_record_after_the_barrier() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, 1 << 20).unwrap();
        journal.append(&"head").unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let seen = order.clone();
        let watched = path.clone();
        journal.set_barrier(Box::new(move || {
            // The barrier runs before the batch is written.
            seen.lock().unwrap().push(on_disk(&watched).len());
            Ok(())
        }));
        for i in 0..10 {
            journal.append_deferred(&i, Class::Routine).unwrap();
        }
        assert_eq!(journal.pending_records(), 10);
        assert_eq!(on_disk(&path), vec![1], "deferred records are not on disk");
        assert!(order.lock().unwrap().is_empty(), "no fsync yet");
        // A durable record cannot be durable before what precedes it.
        assert_eq!(journal.append(&"send").unwrap(), 12);
        assert_eq!(on_disk(&path), (1..=12).collect::<Vec<_>>());
        assert_eq!(*order.lock().unwrap(), vec![1]);
        assert_eq!(journal.pending_records(), 0);
    }

    #[test]
    fn group_bounds_commit_without_a_durable_record() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, 1 << 20).unwrap();
        journal
            .set_group_commit(GroupCommit {
                maximum_records: 4,
                maximum_bytes: 1 << 20,
                maximum_age: Duration::from_secs(3600),
            })
            .unwrap();
        for i in 0..3 {
            journal.append_deferred(&i, Class::Routine).unwrap();
        }
        assert_eq!(on_disk(&path).len(), 0);
        journal.append_deferred(&3, Class::Routine).unwrap();
        assert_eq!(on_disk(&path).len(), 4, "record bound reached");
        journal
            .set_group_commit(GroupCommit {
                maximum_records: 1000,
                maximum_bytes: 1 << 20,
                maximum_age: Duration::from_millis(1),
            })
            .unwrap();
        journal.append_deferred(&4, Class::Routine).unwrap();
        std::thread::sleep(Duration::from_millis(3));
        assert!(journal.commit_due(), "age bound reached");
        journal.commit().unwrap();
        assert_eq!(on_disk(&path).len(), 5);
    }

    #[test]
    fn a_failed_barrier_poisons_and_writes_nothing() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, 1 << 20).unwrap();
        journal.append(&"head").unwrap();
        journal.set_barrier(Box::new(|| Err("evidence fsync failed".into())));
        journal.append_deferred(&1, Class::Routine).unwrap();
        assert!(journal.append(&2).is_err());
        assert!(journal.append(&3).unwrap_err().contains("poisoned"));
        assert!(journal.commit().is_err());
        drop(journal);
        assert_eq!(on_disk(&path), vec![1]);
    }

    #[test]
    fn budgets_count_pending_bytes() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, 1 << 20).unwrap();
        journal.set_maximum_bytes(400).unwrap();
        let mut accepted = 0;
        while journal
            .append_deferred(&"0123456789", Class::Routine)
            .is_ok()
        {
            accepted += 1;
        }
        assert!(accepted > 0);
        journal.commit().unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= 400);
        assert_eq!(on_disk(&path).len(), accepted);
    }

    #[test]
    fn a_dropped_writer_flushes_accepted_records() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, 1 << 20).unwrap();
        journal.append_deferred(&1, Class::Routine).unwrap();
        drop(journal);
        assert_eq!(on_disk(&path), vec![1]);
    }
}

#[cfg(test)]
mod segment_tests {
    use super::group_commit_tests::tempdir;
    use super::*;

    const MAX: usize = 1 << 16;

    fn sequences(path: &Path) -> Vec<u64> {
        Journal::read(path, MAX)
            .unwrap()
            .iter()
            .map(|r| r.sequence)
            .collect()
    }
    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("j.wal"))
            .collect();
        names.sort();
        names
    }
    fn total(dir: &Path) -> u64 {
        files(dir)
            .iter()
            .map(|n| std::fs::metadata(dir.join(n)).unwrap().len())
            .sum()
    }
    fn segmented(path: &Path) -> Journal {
        let mut journal = Journal::create(path, MAX).unwrap();
        journal.set_segment_bytes(Some(400)).unwrap();
        journal
    }

    #[test]
    fn rotation_splits_one_chain_across_segment_files() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        for i in 0..40u64 {
            journal.append(&format!("record {i:04}")).unwrap();
        }
        let names = files(t.path());
        assert!(names.len() > 3, "{names:?}");
        assert_eq!(names[0], "j.wal");
        assert_eq!(names[1], "j.wal.seg000001");
        for name in &names {
            assert!(std::fs::metadata(t.path().join(name)).unwrap().len() <= 400);
        }
        assert_eq!(journal.bytes_written, total(t.path()));
        drop(journal);
        assert_eq!(sequences(&path), (1..=40).collect::<Vec<_>>());
        let (mut journal, torn) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        assert!(torn.is_none());
        assert_eq!(journal.bytes_written, total(t.path()));
        journal.set_segment_bytes(Some(400)).unwrap();
        journal.append(&"after resume").unwrap();
        drop(journal);
        assert_eq!(sequences(&path), (1..=41).collect::<Vec<_>>());
    }

    #[test]
    fn only_the_last_segment_may_have_a_torn_tail() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        for i in 0..40u64 {
            journal.append(&format!("record {i:04}")).unwrap();
        }
        drop(journal);
        let names = files(t.path());
        let last = t.path().join(names.last().unwrap());
        let length = std::fs::metadata(&last).unwrap().len();
        let cut = |file: &Path, to: u64| {
            OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(to)
                .unwrap()
        };
        cut(&last, length - 3);
        assert!(matches!(
            Journal::inspect_tail(&path, MAX).unwrap(),
            Tail::Torn { .. }
        ));
        let refused = Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(()))
            .err()
            .unwrap();
        assert!(refused.contains("torn tail"), "{refused}");
        let (journal, torn) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |_| Ok(())).unwrap();
        let torn = torn.unwrap();
        assert!(
            torn.quarantine
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .contains(names.last().unwrap())
        );
        drop(journal);
        assert_eq!(sequences(&path), (1..=39).collect::<Vec<_>>());
        // A short sealed segment is damage, not a torn tail.
        let sealed = t.path().join(&names[1]);
        let length = std::fs::metadata(&sealed).unwrap().len();
        cut(&sealed, length - 3);
        assert!(matches!(
            Journal::inspect_tail(&path, MAX).unwrap(),
            Tail::Corrupt { .. }
        ));
        assert!(
            Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |_| Ok(())).is_err()
        );
    }

    /// A segment whose name is already taken in `archive/` does not stop
    /// archiving: the same bytes mean it is already archived, other bytes
    /// are kept under a suffixed name. Nothing is overwritten.
    #[test]
    fn archiving_onto_a_taken_name_recognizes_a_copy_and_keeps_a_conflict() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        for i in 0..40 {
            journal.append(&format!("record {i:04}")).unwrap();
        }
        assert!(journal.sealed_segments() >= 3);
        let archive = t.path().join("archive");
        std::fs::create_dir(&archive).unwrap();
        // Segment 1 is already archived (a copy); segment 2's name holds
        // another chain's segment.
        std::fs::copy(segment_path(&path, 1), archive.join("j.wal.seg000001")).unwrap();
        std::fs::write(archive.join("j.wal.seg000002"), b"another chain").unwrap();
        let moved = journal.archive_through(u64::MAX).unwrap();
        assert!(moved.len() >= 2, "{moved:?}");
        let notes = journal.take_archive_notes();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0].index, 1);
        assert_eq!(notes[0].stored, None);
        assert_eq!(notes[1].index, 2);
        let conflict = archive.join("j.wal.seg000002.conflict1");
        assert_eq!(notes[1].stored.as_deref(), Some(conflict.as_path()));
        assert_eq!(
            std::fs::read(archive.join("j.wal.seg000002")).unwrap(),
            b"another chain"
        );
        assert!(conflict.exists());
        assert!(!segment_path(&path, 1).exists() && !segment_path(&path, 2).exists());
        assert_eq!(journal.bytes_written, total(t.path()));
        journal.append(&"after archive").unwrap();
        drop(journal);
        let (mut journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        journal.append(&"after resume").unwrap();
    }

    /// A segment's compressed form and conflict copies count, and go,
    /// together with it.
    #[test]
    fn archive_pruning_counts_every_file_of_a_segment_together() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let archive = t.path().join("archive");
        std::fs::create_dir(&archive).unwrap();
        for (name, bytes) in [
            ("j.wal.seg000001.zst", 10),
            ("j.wal.seg000002", 100),
            ("j.wal.seg000002.conflict1", 100),
            ("j.wal.seg000003.gz", 10),
            ("j.wal.seg000003.gz.tmp", 10),
            ("j.wal.segment", 10),
        ] {
            std::fs::write(archive.join(name), vec![0u8; bytes]).unwrap();
        }
        let pruned = prune_archive(
            &path,
            ArchiveLimit {
                maximum_bytes: None,
                maximum_segments: Some(1),
            },
        )
        .unwrap();
        let gone: Vec<_> = pruned.iter().map(|p| (p.index, p.bytes)).collect();
        assert_eq!(gone, vec![(1, 10), (2, 100), (2, 100)]);
        let mut left = files(&archive);
        left.sort();
        assert_eq!(
            left,
            vec![
                "j.wal.seg000003.gz",
                "j.wal.seg000003.gz.tmp",
                "j.wal.segment"
            ]
        );
    }

    /// Bytes kept beside the journal on its behalf count with its segments.
    #[test]
    fn companion_bytes_count_against_the_budget() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, MAX).unwrap();
        journal.append(&"one").unwrap();
        let used = journal.bytes_written;
        journal.set_companion_bytes(1000);
        assert!(journal.set_maximum_bytes(used + 999).is_err());
        journal.set_maximum_bytes(used + 1000 + 300).unwrap();
        journal.set_reserves(200, 0).unwrap();
        assert!(!journal.past_soft_watermark());
        journal.set_companion_bytes(1101);
        assert!(journal.past_soft_watermark());
        journal.set_companion_bytes(1300);
        assert!(journal.append(&"two").is_err(), "the budget is spent");
        journal.set_companion_bytes(0);
        journal.append(&"two").unwrap();
    }

    /// A rotation interrupted before its rename leaves `<wal>.segNNNNNN.tmp`;
    /// the next writer deletes it.
    #[test]
    fn a_stale_segment_header_is_removed_on_resume() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        journal.append(&"one").unwrap();
        drop(journal);
        let stale = t.path().join("j.wal.seg000009.tmp");
        std::fs::write(&stale, b"BMMWALS1").unwrap();
        let other = t.path().join("k.wal.seg000009.tmp");
        std::fs::write(&other, b"BMMWALS1").unwrap();
        let _ = Journal::read(&path, MAX).unwrap();
        assert!(stale.exists(), "a reader changes nothing");
        let (journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        assert!(!stale.exists());
        assert!(other.exists());
        drop(journal);
    }

    #[test]
    fn archived_segments_leave_the_budget_and_the_chain_resumes() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        journal.set_maximum_bytes(4000).unwrap();
        journal.set_reserves(500, 0).unwrap();
        let mut appended = 0u64;
        while !journal.past_soft_watermark() {
            journal.append(&format!("record {appended:04}")).unwrap();
            appended += 1;
        }
        let before = journal.bytes_written;
        let moved = journal.archive_sealed(1).unwrap();
        assert!(!moved.is_empty());
        assert!(
            moved
                .iter()
                .all(|p| p.starts_with(t.path().join("archive")))
        );
        assert!(
            files(t.path()).contains(&"j.wal".to_string()),
            "head is kept"
        );
        assert_eq!(journal.bytes_written, total(t.path()));
        assert!(journal.bytes_written < before);
        assert!(!journal.past_soft_watermark());
        journal.append(&"after archive").unwrap();
        drop(journal);
        let kept = sequences(&path);
        assert_eq!(*kept.last().unwrap(), appended + 1);
        assert!(
            kept.len() < appended as usize,
            "archived records are not read"
        );
        let (mut journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        assert_eq!(journal.bytes_written, total(t.path()));
        journal.append(&"after resume").unwrap();
        drop(journal);
        assert_eq!(*sequences(&path).last().unwrap(), appended + 2);
    }

    #[test]
    fn segment_headers_count_against_the_budget() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = segmented(&path);
        journal.set_maximum_bytes(2000).unwrap();
        while journal.append(&"0123456789abcdef").is_ok() {}
        drop(journal);
        assert!(total(t.path()) <= 2000);
        assert!(files(t.path()).len() > 2);
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub mod fault_tests {
    use super::*;
    struct FaultSink {
        remaining: usize,
        fail_sync: bool,
    }
    impl Write for FaultSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Err(std::io::Error::other("injected disk full"));
            }
            let count = self.remaining.min(bytes.len());
            self.remaining -= count;
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl DurableWrite for FaultSink {
        fn durable_sync(&mut self) -> std::io::Result<()> {
            if self.fail_sync {
                Err(std::io::Error::other("injected fsync failure"))
            } else {
                Ok(())
            }
        }
    }
    pub fn sync_failure_writer() -> Journal {
        Journal::writer(
            Box::new(FaultSink {
                remaining: usize::MAX,
                fail_sync: true,
            }),
            1,
            [0; 32],
            8,
            10000,
        )
    }
    #[test]
    fn every_partial_wal_write_and_sync_failure_poison_the_writer() {
        let event = serde_json::json!({"intent":"fixture"});
        let bytes = encode(Format::V2, 1, [0; 32], &event).unwrap();
        let frame_len = 4 + bytes.len() + 32;
        for cut in 0..=frame_len {
            let mut journal = Journal::writer(
                Box::new(FaultSink {
                    remaining: cut,
                    fail_sync: cut == frame_len,
                }),
                1,
                [0; 32],
                8,
                10000,
            );
            assert!(journal.append(&event).is_err(), "cut={cut}");
            assert!(journal.poisoned);
            assert_eq!(journal.next, 1);
            assert_eq!(journal.hash, [0; 32]);
            assert!(journal.append(&event).unwrap_err().contains("poisoned"));
        }
    }
}

#[cfg(test)]
pub(crate) mod format_tests {
    use super::group_commit_tests::tempdir;
    use super::*;

    const MAX: usize = 1 << 16;

    /// A journal as the V1 writer laid it out: 8-byte magic, integer-array
    /// `previous_hash`.
    pub(crate) fn write_v1(path: &Path, payloads: &[serde_json::Value]) {
        let mut bytes = MAGIC.to_vec();
        let mut previous = [0u8; 32];
        for (i, payload) in payloads.iter().enumerate() {
            let body = serde_json::to_vec(&Record {
                sequence: i as u64 + 1,
                previous_hash: previous,
                payload: payload.clone(),
            })
            .unwrap();
            assert!(body.starts_with(b"{\"sequence\":") && body.contains(&b'['));
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
            previous = Sha256::digest(&body).into();
            bytes.extend_from_slice(&previous);
        }
        std::fs::write(path, bytes).unwrap();
    }
    fn bodies(path: &Path, head: usize) -> Vec<String> {
        let bytes = std::fs::read(path).unwrap();
        let mut offset = head;
        let mut out = Vec::new();
        while offset < bytes.len() {
            let n = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            out.push(String::from_utf8(bytes[offset + 4..offset + 4 + n].to_vec()).unwrap());
            offset += n + 36;
        }
        out
    }

    #[test]
    fn new_journals_store_the_previous_hash_as_hex() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, MAX).unwrap();
        journal.append(&"a").unwrap();
        journal.append(&"b").unwrap();
        assert_eq!(journal.format(), Format::V2);
        drop(journal);
        assert_eq!(&std::fs::read(&path).unwrap()[..8], MAGIC_V2);
        let rows = bodies(&path, 48);
        assert!(
            rows[0].starts_with(&format!(
                "{{\"sequence\":1,\"previous_hash\":\"{}\"",
                "0".repeat(64)
            )),
            "{}",
            rows[0]
        );
        let first: [u8; 32] = Sha256::digest(rows[0].as_bytes()).into();
        assert!(rows[1].contains(&format!("\"previous_hash\":\"{}\"", hex(&first))));
        assert!(rows.iter().all(|r| !r.contains('[')), "{rows:?}");
        let read = Journal::read(&path, MAX).unwrap();
        assert_eq!(read[1].previous_hash, first);
    }

    #[test]
    fn v1_journals_are_read_resumed_and_extended_in_v1() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        write_v1(
            &path,
            &[serde_json::json!("a"), serde_json::json!({"b": 2})],
        );
        assert_eq!(Journal::read(&path, MAX).unwrap().len(), 2);
        let (mut journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        assert_eq!(journal.format(), Format::V1);
        assert_eq!(journal.head().0, 3);
        journal.append(&"c").unwrap();
        drop(journal);
        let rows = bodies(&path, 8);
        assert_eq!(rows.len(), 3);
        assert!(
            rows[2].starts_with("{\"sequence\":3,\"previous_hash\":["),
            "{}",
            rows[2]
        );
        let read = Journal::read(&path, MAX).unwrap();
        assert_eq!(read[2].payload, serde_json::json!("c"));
        // A torn V1 tail is still a torn tail, not corruption.
        let length = std::fs::metadata(&path).unwrap().len();
        for cut in [
            1,
            20,
            40,
            length - 8 - 2 * 36 - (rows[0].len() + rows[1].len()) as u64 - 1,
        ] {
            let copy = t.path().join(format!("cut{cut}.wal"));
            std::fs::copy(&path, &copy).unwrap();
            OpenOptions::new()
                .write(true)
                .open(&copy)
                .unwrap()
                .set_len(length - cut)
                .unwrap();
            assert!(
                matches!(
                    Journal::inspect_tail(&copy, MAX).unwrap(),
                    Tail::Torn { .. }
                ),
                "cut={cut}"
            );
        }
    }

    #[test]
    fn a_journal_can_start_its_chain_after_a_checkpoint() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let previous = [7u8; 32];
        let mut journal = Journal::create_at(&path, MAX, 101, previous).unwrap();
        assert_eq!(journal.head(), (101, previous));
        assert_eq!(journal.append(&"x").unwrap(), 101);
        drop(journal);
        let read = Journal::read(&path, MAX).unwrap();
        assert_eq!((read[0].sequence, read[0].previous_hash), (101, previous));
        let (mut journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        assert_eq!(journal.append(&"y").unwrap(), 102);
        assert!(Journal::create_at(&t.path().join("zero.wal"), MAX, 0, previous).is_err());
    }

    #[test]
    fn archive_through_moves_only_segments_a_checkpoint_covers() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, MAX).unwrap();
        journal.set_segment_bytes(Some(400)).unwrap();
        for i in 0..40u64 {
            journal.append(&format!("record {i:04}")).unwrap();
        }
        let sealed = journal.sealed.clone();
        assert!(sealed.len() > 4);
        // Segment 2 ends just before segment 3 starts.
        let end_of_two = sealed[3].first - 1;
        assert!(
            journal.archive_through(end_of_two - 1).unwrap().len() == 1,
            "segment 1 only"
        );
        let moved = journal.archive_through(end_of_two).unwrap();
        assert_eq!(moved.len(), 1);
        assert!(moved[0].ends_with("archive/j.wal.seg000002"));
        assert!(journal.archive_through(0).unwrap().is_empty());
        drop(journal);
        let kept: Vec<_> = Journal::read(&path, MAX)
            .unwrap()
            .iter()
            .map(|r| r.sequence)
            .collect();
        // Segment 0 and everything from segment 3 on.
        assert_eq!(kept[0], 1);
        assert!(kept.contains(&sealed[3].first));
        assert!(!kept.contains(&end_of_two));
    }

    #[test]
    fn archive_pruning_deletes_the_oldest_beyond_either_bound() {
        let t = tempdir();
        let path = t.path().join("j.wal");
        let mut journal = Journal::create(&path, MAX).unwrap();
        journal.set_segment_bytes(Some(400)).unwrap();
        for i in 0..60u64 {
            journal.append(&format!("record {i:04}")).unwrap();
        }
        let moved = journal.archive_sealed(0).unwrap();
        assert!(moved.len() > 6, "{}", moved.len());
        // An unrelated journal's archive is never touched.
        std::fs::write(t.path().join("archive/other.wal.seg000001"), b"x").unwrap();
        assert!(
            prune_archive(&path, ArchiveLimit::default())
                .unwrap()
                .is_empty()
        );
        let pruned = prune_archive(
            &path,
            ArchiveLimit {
                maximum_bytes: None,
                maximum_segments: Some(5),
            },
        )
        .unwrap();
        assert_eq!(pruned.len(), moved.len() - 5);
        assert_eq!(pruned[0].index, 1, "oldest first");
        assert!(pruned.windows(2).all(|w| w[0].index < w[1].index));
        let left = |dir: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let names = left(&t.path().join("archive"));
        assert_eq!(names.len(), 6);
        assert!(names.contains(&"other.wal.seg000001".to_string()));
        let pruned = prune_archive(
            &path,
            ArchiveLimit {
                maximum_bytes: Some(900),
                maximum_segments: Some(5),
            },
        )
        .unwrap();
        assert!(!pruned.is_empty());
        let kept: u64 = left(&t.path().join("archive"))
            .iter()
            .filter(|n| n.starts_with("j.wal"))
            .map(|n| {
                std::fs::metadata(t.path().join("archive").join(n))
                    .unwrap()
                    .len()
            })
            .sum();
        assert!(kept <= 900, "{kept}");
        // The retained chain still reads and resumes.
        drop(journal);
        let (mut journal, _) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::Strict, |_| Ok(())).unwrap();
        journal.append(&"after pruning").unwrap();
    }
}

#[cfg(test)]
mod fsync_count_tests {
    use super::*;
    /// `fsyncs` counts the commits that wrote a pending batch: a durable
    /// append is one, deferred appends wait for the next, an empty commit
    /// is none.
    #[test]
    fn fsyncs_count_batch_commits_only() {
        let t = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(&t.path().join("wal"), 1 << 16).unwrap();
        journal
            .set_group_commit(GroupCommit {
                maximum_records: 100,
                maximum_bytes: 1 << 20,
                maximum_age: Duration::from_secs(3600),
            })
            .unwrap();
        assert_eq!(journal.fsyncs(), 0);
        journal.append(&serde_json::json!({"a": 1})).unwrap();
        assert_eq!(journal.fsyncs(), 1);
        for i in 0..3 {
            journal
                .append_deferred(&serde_json::json!({"b": i}), Class::Routine)
                .unwrap();
        }
        assert_eq!(journal.fsyncs(), 1);
        journal.commit().unwrap();
        assert_eq!(journal.fsyncs(), 2);
        journal.commit().unwrap();
        assert_eq!(journal.fsyncs(), 2);
    }

    /// A held age bound: deferred records past the age wait for the
    /// holder's commit (one batch, one fsync); the record bound still
    /// commits, a durable append still commits all before it, and the bound
    /// is back once released.
    #[test]
    fn a_held_age_bound_leaves_the_commit_to_the_holder() {
        let t = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(&t.path().join("wal"), 1 << 16).unwrap();
        journal
            .set_group_commit(GroupCommit {
                maximum_records: 5,
                maximum_bytes: 1 << 20,
                maximum_age: Duration::ZERO,
            })
            .unwrap();
        journal.hold_age(true);
        for i in 0..4 {
            journal
                .append_deferred(&serde_json::json!({"b": i}), Class::Routine)
                .unwrap();
        }
        assert_eq!((journal.fsyncs(), journal.pending_records()), (0, 4));
        // The record bound is not held.
        journal
            .append_deferred(&serde_json::json!({"b": 4}), Class::Routine)
            .unwrap();
        assert_eq!((journal.fsyncs(), journal.pending_records()), (1, 0));
        journal
            .append_deferred(&serde_json::json!({"b": 5}), Class::Routine)
            .unwrap();
        // A durable record commits what is pending with it.
        journal.append(&serde_json::json!({"a": 1})).unwrap();
        assert_eq!((journal.fsyncs(), journal.pending_records()), (2, 0));
        journal
            .append_deferred(&serde_json::json!({"b": 6}), Class::Routine)
            .unwrap();
        assert_eq!(journal.pending_records(), 1);
        journal.hold_age(false);
        assert!(journal.commit_due());
        journal
            .append_deferred(&serde_json::json!({"b": 7}), Class::Routine)
            .unwrap();
        assert_eq!((journal.fsyncs(), journal.pending_records()), (3, 0));
    }
}
