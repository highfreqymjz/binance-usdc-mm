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
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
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
/// The prefix missing between segment zero and the first retained continuation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gap {
    pub first_retained_segment: u64,
}
impl Gap {
    pub fn describe(&self, path: &Path) -> String {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let last = self.first_retained_segment - 1;
        if last == 1 {
            format!("full replay requires {name}.seg000001")
        } else {
            format!("full replay requires {name}.seg000001..seg{last:06}")
        }
    }
}
/// The continuation segments of the journal at `path` that are not in
/// place before its first retained one; None when the chain is complete
/// from record 1.
pub fn gap(path: &Path) -> Result<Option<Gap>> {
    let retained = segments(path)?;
    Ok(retained.get(1).and_then(|&(index, _)| {
        (index > 1).then_some(Gap { first_retained_segment: index })
    }))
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
/// What starts one journal file read on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Segment 0 of the journal (`BMMWAL02`), not a continuation
    /// segment (`BMMWALS1`).
    pub first_file: bool,
    /// Sequence of the file's first record, and the frame hash it chains to.
    pub first_sequence: u64,
    pub previous_hash: [u8; 32],
}
/// Read-only validator of one journal file, segment 0 or any continuation
/// segment. Checksums and the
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
    /// Open descriptor for the current retained segment.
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
        Self::open_segments(segments(path)?, max_record, writable)
    }

    fn open_segments(
        segments: Vec<(u64, PathBuf)>,
        max_record: usize,
        writable: bool,
    ) -> Result<Self> {
        let (index, path) = segments.first().ok_or("journal scan has no segments")?;
        let mut options = OpenOptions::new();
        options.read(true).write(writable);
        let mut file = options.open(path).map_err(err)?;
        let anchor = if writable {
            // The writer fence is always taken on segment 0, which is never
            // reclaimed, before anything is read.
            file.try_lock().map_err(err)?;
            Some(file.try_clone().map_err(err)?)
        } else {
            None
        };
        let end = file.metadata().map_err(err)?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        let expected_magic = if *index == 0 { MAGIC_V2 } else { SEGMENT_MAGIC };
        let (next, hash) = if &magic == expected_magic {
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
        let start = pos.frame_start.ok_or("checkpoint WAL bookmark lacks the frame start")?;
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
        self.frame_start = Some(start);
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
    /// against the chain. After a gap (reclaimed segments) the header starts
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
            return Err("journal chain failure across reclaimed segments".into());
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
        self.step_with(|bytes, frame_hash| {
            let mut record: Record = serde_json::from_slice(bytes).map_err(err)?;
            record.frame_hash = frame_hash;
            let sequence = record.sequence;
            let previous = record.previous_hash;
            Ok((record, sequence, previous))
        })
    }
    fn step_with<T>(
        &mut self,
        decode: impl Fn(&[u8], [u8; 32]) -> Result<(T, u64, [u8; 32])>,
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
        decode: impl FnOnce(&[u8], [u8; 32]) -> Result<(T, u64, [u8; 32])>,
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
        let (record, sequence, previous) = decode(&self.frame_bytes, hash)?;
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
    /// Read and hash a frame while skipping allocation of its event payload.
    pub(crate) fn next_cut(&mut self) -> Option<Result<(u64, [u8; 32])>> {
        self.read_step(|scan| scan.step_with(|bytes, hash| {
            let link: FrameLink = serde_json::from_slice(bytes).map_err(err)?;
            Ok(((link.sequence, hash), link.sequence, link.previous_hash))
        }))
    }

    pub(crate) fn verified_frame_body(&self) -> &[u8] {
        &self.scan.frame_bytes
    }

    pub(crate) fn frame_payload_bytes(&self) -> usize {
        self.scan.frame_bytes.len()
    }


    pub fn read_position(&self) -> ReadPosition {
        ReadPosition {
            segment: self.scan.segments[self.scan.current].0,
            offset: self.scan.offset,
            frame_start: self.scan.frame_start,
        }
    }

    /// Authenticate the next contiguous frame without allocating its event payload.
    /// Callers use this for proof of lineage, when no state transition is needed.
    pub fn verify_successor(&mut self) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let expected = self.scan.next;
        let outcome = self.scan.step_with(|bytes, _| {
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
            Ok(Step::Record(_)) => Err("journal successor crosses a reclaimed gap".into()),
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
        self.read_step(Scan::step)
    }
}

impl RecordReader {
    /// Cached metadata is accepted only after the frame digest is recomputed.
    /// Sequence and predecessor are then checked by the ordinary scanner.
    pub(crate) fn next_cached<T>(
        &mut self,
        lookup: impl Fn([u8; 32]) -> Option<(u64, [u8; 32], T)>,
    ) -> Option<Result<(Record, Option<T>)>> {
        self.read_step(|scan| scan.step_with(|bytes, frame_hash| {
            if let Some((sequence, previous_hash, cached)) = lookup(frame_hash) {
                let record = Record { sequence, previous_hash, frame_hash, payload: serde_json::Value::Null };
                return Ok(((record, Some(cached)), sequence, previous_hash));
            }
            let mut record: Record = serde_json::from_slice(bytes).map_err(err)?;
            record.frame_hash = frame_hash;
            let (sequence, previous_hash) = (record.sequence, record.previous_hash);
            Ok(((record, None), sequence, previous_hash))
        }))
    }

    fn read_step<T>(&mut self, step: impl FnOnce(&mut Scan) -> Result<Step<T>>) -> Option<Result<T>> {
        if self.done {
            return None;
        }
        match step(&mut self.scan) {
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
pub struct Journal {
    /// The active segment, until the durability worker takes it over
    /// (`Journal::flusher`); from then on the worker alone writes it.
    file: Option<Box<dyn DurableWrite>>,
    flusher: Option<Flusher>,
    /// Called by the durability worker after each fsync it completes.
    durable_waker: Option<DurableWaker>,
    /// Logical chain head, including pending (not yet durable) records.
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    poisoned: bool,
    /// Logical size, including pending frames; every budget check uses it.
    bytes_written: u64,
    /// Bytes staged by this writer, never reduced by reclamation.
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
}

type JournalCut = (u64, [u8; 32], u64, u64);
/// A record payload already encoded as JSON text by the journal's owner
/// (the Core's wire form of an event). It must be one complete JSON value;
/// the journal places it in the record as it is.
pub struct EncodedJson(pub String);
/// Outside the journal (which places the text as it is) the payload
/// serializes as the JSON value it encodes.
impl Serialize for EncodedJson {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serde_json::from_str::<&serde_json::value::RawValue>(&self.0)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}
/// Wakes the journal's owner when a submitted range has become durable.
pub type DurableWaker = Arc<dyn Fn() + Send + Sync>;

/// What the owner hands the durability worker, in chain order.
enum FlushJob {
    /// A contiguous range of complete frames, continuing the last one.
    Write(Vec<u8>),
    /// The active segment was rotated (every earlier range is durable):
    /// later ranges belong to this file.
    Replace(Box<dyn DurableWrite>),
}
#[derive(Default)]
struct FlushProgress {
    /// Ranges written and fsynced, in the order they were submitted.
    completed: u64,
    fsyncs: u64,
    failed: Option<String>,
    waker: Option<DurableWaker>,
}
/// The durability worker: one long-lived thread that owns the active
/// segment. It writes the submitted ranges in the order they were staged
/// and covers every range already queued with one fsync, so a range
/// submitted while an fsync runs (an order attempt behind a flush of public
/// evidence) is written the moment that fsync returns, without a turn of
/// the owner's thread in between. Nothing is reordered and nothing is
/// reported durable before the fsync that covers it has returned.
struct Flusher {
    jobs: Option<mpsc::Sender<FlushJob>>,
    progress: Arc<(Mutex<FlushProgress>, Condvar)>,
    task: Option<std::thread::JoinHandle<()>>,
    /// Chain cut and record count of each submitted range not yet seen
    /// durable by the owner, oldest first.
    inflight: VecDeque<(JournalCut, usize)>,
    /// Ranges the owner has already taken into `Journal::durable`.
    acknowledged: u64,
    /// Fsyncs of the worker the owner has already counted.
    counted_fsyncs: u64,
}
impl Flusher {
    fn start(mut file: Box<dyn DurableWrite>, waker: Option<DurableWaker>) -> Result<Self> {
        let (jobs, inbox) = mpsc::channel::<FlushJob>();
        let progress = Arc::new((
            Mutex::new(FlushProgress { waker, ..FlushProgress::default() }),
            Condvar::new(),
        ));
        let shared = Arc::clone(&progress);
        let task = std::thread::Builder::new()
            .name("core-wal-flush".into())
            .spawn(move || {
                // However the worker ends (its queue closed, a failed
                // write, a panic), nothing more becomes durable through
                // it: say so to whoever waits.
                struct Stopped(Arc<(Mutex<FlushProgress>, Condvar)>);
                impl Drop for Stopped {
                    fn drop(&mut self) {
                        let waker = {
                            let mut progress = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
                            progress.failed.get_or_insert_with(|| "journal flush worker stopped".into());
                            progress.waker.clone()
                        };
                        self.0.1.notify_all();
                        if let Some(waker) = &waker {
                            waker();
                        }
                    }
                }
                let _stopped = Stopped(Arc::clone(&shared));
                let publish = |ranges: u64, result: std::io::Result<()>| {
                    let failed = result.is_err();
                    let waker = {
                        let mut progress = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                        match result {
                            Ok(()) => {
                                progress.completed += ranges;
                                progress.fsyncs += 1;
                            }
                            Err(reason) => progress.failed = Some(err(reason)),
                        }
                        progress.waker.clone()
                    };
                    shared.1.notify_all();
                    if let Some(waker) = &waker {
                        waker();
                    }
                    !failed
                };
                let mut next = inbox.recv().ok();
                while let Some(job) = next.take() {
                    match job {
                        FlushJob::Replace(replacement) => file = replacement,
                        FlushJob::Write(bytes) => {
                            // Every range queued behind this one joins its
                            // fsync; a rotation ends the group.
                            let mut ranges = 1;
                            let mut result = file.write_all(&bytes);
                            while result.is_ok() {
                                match inbox.try_recv() {
                                    Ok(FlushJob::Write(bytes)) => {
                                        ranges += 1;
                                        result = file.write_all(&bytes);
                                    }
                                    Ok(replace) => {
                                        next = Some(replace);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            let result = result.and_then(|()| file.durable_sync());
                            // After a failure nothing later may be written:
                            // the chain on disk ends at the last fsync.
                            if !publish(ranges, result) {
                                return;
                            }
                        }
                    }
                    if next.is_none() {
                        next = inbox.recv().ok();
                    }
                }
            })
            .map_err(err)?;
        Ok(Self {
            jobs: Some(jobs),
            progress,
            task: Some(task),
            inflight: VecDeque::new(),
            acknowledged: 0,
            counted_fsyncs: 0,
        })
    }
}
/// The worker ends when its queue closes; the segment file is closed (and
/// its lock released) before the journal is gone.
impl Drop for Flusher {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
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
            flusher: None,
            durable_waker: None,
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
        }
    }
    /// Publish a complete single-segment takeover WAL without replacing an
    /// existing emergency ledger. The source file is already durable and locked.
    pub(crate) fn publish_takeover(&mut self, destination: &Path) -> Result<()> {
        if self.active != 0 || !self.pending.is_empty() || self.head() != self.durable_head()
            || directory(&self.path) != directory(destination) || segments(destination)?.len() != 1
        {
            return Err("invalid takeover journal publication".into());
        }
        std::fs::hard_link(&self.path, destination).map_err(err)?;
        sync_directory(directory(destination))?;
        std::fs::remove_file(&self.path).map_err(err)?;
        self.path = destination.to_path_buf();
        sync_directory(directory(destination))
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
    /// Chain head after the latest completed fsync.
    pub fn durable_head(&self) -> (u64, [u8; 32]) {
        (self.durable.0, self.durable.1)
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
    /// Bytes this writer has staged; reclamation does not reduce it.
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
    pub(crate) fn retained_wal_bytes(&self) -> u64 {
        self.durable.2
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
    /// every reclaimed record comes before it.
    pub fn first_retained_sequence(&self) -> u64 {
        self.sealed
            .iter()
            .find(|s| s.index > 0)
            .map_or(self.active_first, |s| s.first)
    }
    /// Select the start of a contiguous retained range from writer metadata.
    /// Its frames still need to be authenticated against the durable head.
    pub(crate) fn verification_segments(&self, first: u64, through: u64) -> Result<(u64, u64)> {
        if first > through || through >= self.durable.0 {
            return Err("publication verification range exceeds the durable WAL".into());
        }
        let (first_index, first_sequence) = self.sealed.iter().find(|segment| segment.index != 0)
            .map_or((self.active, self.active_first), |segment| (segment.index, segment.first));
        if first_index > 1 && first < first_sequence {
            return Err("publication cut precedes a reclaimed WAL segment".into());
        }
        let segment_at = |sequence| {
            if sequence >= self.active_first {
                Some(self.active)
            } else {
                self.sealed.iter().rev().find(|segment| segment.first <= sequence)
                    .map(|segment| segment.index)
            }
        };
        let start = segment_at(first).ok_or("publication cut predates this WAL")?;
        let end = segment_at(through).ok_or("publication anchor predates this WAL")?;
        Ok((start, end))
    }
    /// Sealed segments retained in the chain, segment 0 included.
    pub fn sealed_segments(&self) -> usize {
        self.sealed.len()
    }
    /// Delete sealed continuation segments covered by the caller's verified
    /// recovery and consumer watermarks. Segment 0 and the active segment stay.
    pub fn reclaim_through(&mut self, sequence: u64) -> Result<Vec<PathBuf>> {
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
        self.reclaim_oldest(count)
    }
    /// Delete oldest first so an interruption leaves a contiguous suffix.
    fn reclaim_oldest(&mut self, count: usize) -> Result<Vec<PathBuf>> {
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
        let mut removed = Vec::new();
        for _ in 0..count {
            let Sealed { path, bytes, .. } = self.sealed[position].clone();
            std::fs::remove_file(&path).map_err(err)?;
            // Account immediately after unlink, including when directory
            // fsync fails or a later unlink fails partway through the batch.
            let _ = self.sealed.remove(position);
            self.bytes_written -= bytes;
            self.durable.2 -= bytes;
            if let Some(flusher) = &mut self.flusher {
                for (cut, _) in &mut flusher.inflight {
                    cut.2 -= bytes;
                }
            }
            if let Err(reason) = sync_directory(directory(&self.path)) {
                self.poisoned = true;
                return Err(reason);
            }
            removed.push(path);
        }
        Ok(removed)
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
        self.sealed.push_back(Sealed {
            index: self.active,
            path: previous,
            bytes: self.active_bytes,
            first: self.active_first,
        });
        // `commit` above left nothing in flight: the worker, when there is
        // one, switches files before any later range.
        match &self.flusher {
            Some(flusher) => flusher
                .jobs
                .as_ref()
                .ok_or("journal flush worker stopped")?
                .send(FlushJob::Replace(Box::new(file)))
                .map_err(|_| "journal flush worker stopped")?,
            None => self.file = Some(Box::new(file)),
        }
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
    /// Bound the journal by `configured` and by what its file system can still
    /// hold now: the budget is the journal's own bytes plus the space free
    /// beside it. Risk stops one eighth before that bound, and the last
    /// sixteenth is kept for cancel, reduce, reconciliation and halt records.
    pub fn fit_to_disk(&mut self, configured: u64) -> Result<()> {
        let free = available_bytes(directory(&self.path))?;
        let limit = configured.min(self.used().saturating_add(free)).max(self.used());
        self.maximum_bytes = Some(limit);
        self.soft_bytes = limit / 8;
        self.reserved_bytes = limit / 16;
        Ok(())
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
    /// appended before it (deferred ones included) are written and fsynced.
    pub fn append<T: Serialize + 'static>(&mut self, event: &T) -> Result<u64> {
        self.append_class(event, Class::Routine)
    }
    /// Budget refusals are decided before any byte is written and do not
    /// poison the writer.
    pub fn append_class<T: Serialize + 'static>(&mut self, event: &T, class: Class) -> Result<u64> {
        let sequence = self.stage(event, class)?;
        self.commit()?;
        Ok(sequence)
    }
    /// Group commit: the record joins the chain now and becomes durable with
    /// the next durable append or `commit`, or here once a `GroupCommit`
    /// bound is reached. It must not be the last record before an external
    /// effect on its own: a risk-increasing send stages its `Attempt` after
    /// it and waits for that attempt's fsync, which covers this record.
    pub fn append_deferred<T: Serialize + 'static>(&mut self, event: &T, class: Class) -> Result<u64> {
        let sequence = self.stage(event, class)?;
        // The age and record bounds are served by the owner's flush of each
        // turn (`flush_pending_async`; the daemon calls it once per loop
        // turn). Synced here, every public record arriving while a flush
        // ran joined that flush and then paid its own fsync on the event
        // thread (the 5 ms age bound is reached on every record during a
        // 70–150 ms Tokyo fsync). Only the byte bound, which limits what a
        // crash can lose and the memory held, waits for storage.
        if self.pending_records > 0 && self.pending.len() >= self.group.maximum_bytes {
            self.commit()?;
        }
        Ok(sequence)
    }
    /// Queue the audit of a cancellation against an already durable order.
    /// Rotation is deferred to the next ordinary append so it cannot wait
    /// on storage before this cancellation's socket permit.
    pub(crate) fn stage_cancel_audit<T: Serialize + 'static>(&mut self, event: &T) -> Result<u64> {
        self.stage_record(event, Class::Safety, false)
    }
    pub fn set_group_commit(&mut self, group: GroupCommit) -> Result<()> {
        if group.maximum_records == 0 || group.maximum_bytes == 0 {
            return Err("invalid group commit bounds".into());
        }
        self.group = group;
        Ok(())
    }
    /// Records accepted but not yet durable.
    pub fn pending_records(&self) -> usize {
        self.pending_records
            + self.flusher.as_ref().map_or(0, |flusher| {
                flusher.inflight.iter().map(|(_, records)| records).sum()
            })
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
    /// Make every accepted record durable before returning: one `write_all`
    /// and one fsync here, or, once the durability worker owns the segment,
    /// a wait for the fsync that covers the last staged record. A failure
    /// poisons the writer and leaves the durable chain head.
    pub fn commit(&mut self) -> Result<()> {
        self.finish_flush(false)?;
        if self.flusher.is_some() {
            self.submit_pending()?;
            return self.finish_flush(true);
        }
        if self.pending_records == 0 {
            return Ok(());
        }
        self.poisoned = true;
        let result = (|| -> Result<()> {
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

    /// Stage a record and hand it, with every record staged before it, to
    /// the durability worker at once: an order attempt, or a fact the owner
    /// does not wait for (`Engine::recorded_behind`). Nothing waits for
    /// storage here: a flush already running is not waited for on this
    /// thread, and the worker writes this range as soon as that fsync
    /// returns. The caller may stage later records while it runs; whoever
    /// needs this one durable (the sender of the attempt) learns of it from
    /// `sequence_durable`.
    pub(crate) fn append_async<T: Serialize + 'static>(&mut self, event: &T, class: Class) -> Result<u64> {
        self.finish_flush(false)?;
        let sequence = self.stage(event, class)?;
        self.submit_pending()?;
        Ok(sequence)
    }

    /// Stage a record that precedes no external effect of its own (a
    /// decision, a control install, a model switch). It leaves with the
    /// owner's next flush (`flush_pending_async`, once per daemon loop
    /// turn) or the next durable append; nothing waits for storage here.
    /// Unlike `append_async` no caller waits on this record's durability
    /// against a deadline; a send that follows it stages its own attempt
    /// with `append_async`, whose range covers every record before it.
    pub(crate) fn append_background<T: Serialize + 'static>(&mut self, event: &T, class: Class) -> Result<u64> {
        self.stage(event, class)
    }

    /// Start the flush of what is pending unless one is already in flight:
    /// records nobody waits for are flushed one range at a time, so the
    /// worker goes idle between them and an order attempt is behind at
    /// most the one fsync that was running when it was staged.
    pub(crate) fn flush_pending_async(&mut self) -> Result<()> {
        self.finish_flush(false)?;
        if self.flush_inflight() {
            return Ok(());
        }
        self.submit_pending()
    }

    /// Call `waker` after every fsync of the durability worker, so the
    /// owner's thread can act on a durable order attempt at once instead of
    /// at its next timed turn.
    pub(crate) fn set_durable_waker(&mut self, waker: DurableWaker) {
        if let Some(flusher) = &self.flusher {
            flusher.progress.0.lock().unwrap_or_else(|e| e.into_inner()).waker = Some(waker.clone());
        }
        self.durable_waker = Some(waker);
    }

    fn flush_inflight(&self) -> bool {
        self.flusher.as_ref().is_some_and(|flusher| !flusher.inflight.is_empty())
    }

    /// Hand the pending frames to the durability worker as the next range
    /// of the chain. The worker is started on first use and owns the active
    /// segment from then on.
    fn submit_pending(&mut self) -> Result<()> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        if self.pending_records == 0 {
            return Ok(());
        }
        if self.flusher.is_none() {
            let file = self.file.take().ok_or("missing journal file")?;
            match Flusher::start(file, self.durable_waker.clone()) {
                Ok(flusher) => self.flusher = Some(flusher),
                Err(reason) => {
                    self.fail_flush();
                    return Err(reason);
                }
            }
        }
        let bytes = std::mem::take(&mut self.pending);
        let records = std::mem::take(&mut self.pending_records);
        self.pending_since = None;
        let cut = (self.next, self.hash, self.bytes_written, self.active_bytes);
        let flusher = self.flusher.as_mut().ok_or("missing journal flush worker")?;
        let sent = flusher.jobs.as_ref().is_some_and(|jobs| jobs.send(FlushJob::Write(bytes)).is_ok());
        if !sent {
            self.fail_flush();
            return Err("journal flush worker stopped".into());
        }
        flusher.inflight.push_back((cut, records));
        Ok(())
    }

    pub(crate) fn sequence_durable(&mut self, sequence: u64) -> Result<bool> {
        self.finish_flush(false)?;
        Ok(sequence < self.durable.0)
    }

    pub(crate) fn flush_in_progress(&mut self) -> Result<bool> {
        self.finish_flush(false)?;
        Ok(self.flush_inflight())
    }

    /// Take what the durability worker has made durable into the durable
    /// head; with `wait`, first wait until every submitted range is.
    fn finish_flush(&mut self, wait: bool) -> Result<()> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let Some(flusher) = &mut self.flusher else {
            return Ok(());
        };
        if flusher.inflight.is_empty() {
            return Ok(());
        }
        let submitted = flusher.acknowledged + flusher.inflight.len() as u64;
        let (completed, fsyncs, failed) = {
            let mut progress = flusher.progress.0.lock().unwrap_or_else(|e| e.into_inner());
            // The worker reports every fsync and its own end.
            while wait && progress.completed < submitted && progress.failed.is_none() {
                progress = flusher.progress.1.wait(progress).unwrap_or_else(|e| e.into_inner());
            }
            (progress.completed, progress.fsyncs, progress.failed.clone())
        };
        while flusher.acknowledged < completed {
            let Some((cut, _)) = flusher.inflight.pop_front() else { break };
            self.durable = cut;
            flusher.acknowledged += 1;
        }
        self.fsyncs = self.fsyncs.saturating_add(fsyncs - flusher.counted_fsyncs);
        flusher.counted_fsyncs = fsyncs;
        if let Some(reason) = failed {
            self.fail_flush();
            return Err(reason);
        }
        Ok(())
    }

    fn fail_flush(&mut self) {
        self.poisoned = true;
        (self.next, self.hash, self.bytes_written, self.active_bytes) = self.durable;
        self.pending.clear();
        self.pending_records = 0;
        self.pending_since = None;
        if let Some(flusher) = &mut self.flusher {
            flusher.inflight.clear();
        }
    }
    /// Stage the original JSON bytes of a reader-verified frame. Re-encoding
    /// its payload can change the digest even when it represents the same event.
    pub(crate) fn append_verified_frame(&mut self, record: &Record, body: &[u8]) -> Result<()> {
        let hash: [u8; 32] = Sha256::digest(body).into();
        if (record.sequence, record.previous_hash) != self.head() || record.frame_hash != hash {
            return Err("takeover frame does not continue the destination chain".into());
        }
        self.stage_frame(body, hash, Class::Routine, false)?;
        if self.commit_due() {
            self.commit()?;
        }
        Ok(())
    }

    fn stage<T: Serialize + 'static>(&mut self, event: &T, class: Class) -> Result<u64> {
        self.stage_record(event, class, true)
    }

    fn stage_record<T: Serialize + 'static>(&mut self, event: &T, class: Class, allow_rotation: bool) -> Result<u64> {
        // The record is the JSON value of the event. A payload that already
        // is one (the Core's wire form) is encoded as it is, not copied. One
        // already encoded as JSON text (`engine::Encoded`, produced off the
        // event thread) is placed in the record as it is: only the chain
        // position is encoded here.
        let any = event as &dyn std::any::Any;
        let bytes = if let Some(EncodedJson(payload)) = any.downcast_ref::<EncodedJson>() {
            // The record `encode` writes for this payload, assembled around
            // its text: the payload is neither parsed nor copied through a
            // JSON value.
            let mut bytes = Vec::with_capacity(payload.len() + 128);
            write!(bytes, r#"{{"sequence":{},"previous_hash":"{}","payload":"#, self.next, hex(&self.hash))
                .map_err(err)?;
            bytes.extend_from_slice(payload.as_bytes());
            bytes.push(b'}');
            bytes
        } else if let Some(encoded) = any.downcast_ref::<Box<serde_json::value::RawValue>>() {
            encode(self.next, self.hash, encoded)?
        } else {
            let converted;
            let payload = match any.downcast_ref::<serde_json::Value>() {
                Some(value) => value,
                None => {
                    converted = serde_json::to_value(event).map_err(err)?;
                    &converted
                }
            };
            encode(self.next, self.hash, payload)?
        };
        let hash = Sha256::digest(&bytes).into();
        self.stage_frame(&bytes, hash, class, allow_rotation)
    }

    fn stage_frame(&mut self, bytes: &[u8], hash: [u8; 32], class: Class, allow_rotation: bool) -> Result<u64> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let sequence = self.next;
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
        // Each frame is contiguous in the batch, so a crash during the one
        // write leaves complete frames and at most a prefix of one more.
        self.pending.reserve(bytes.len() + FRAMING as usize);
        self.pending
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.pending.extend_from_slice(bytes);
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
            && !scan.seek_to_cut(position, cut)?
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
    /// Read the contiguous range named by the writer. The writer must protect
    /// that range against reclamation until the reader closes it.
    pub(crate) fn reader_for_verification(
        path: &Path,
        max_record: usize,
        segments: (u64, u64),
    ) -> Result<RecordReader> {
        check_capacity(max_record)?;
        let files = (segments.0..=segments.1)
            .map(|index| (index, segment_path(path, index)))
            .collect();
        Ok(RecordReader {
            scan: Scan::open_segments(files, max_record, false)?,
            policy: TailPolicy::Strict,
            torn: None,
            done: false,
        })
    }
    /// Start at a retained bookmark and require subsequent records to extend its hash.
    pub fn reader_after_position(
        path: &Path,
        max_record: usize,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
    ) -> Result<RecordReader> {
        Self::reader_after_position_with_policy(path, max_record, TailPolicy::Strict, position, cut)
    }

    pub(crate) fn reader_after_position_with_policy(
        path: &Path,
        max_record: usize,
        policy: TailPolicy,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
    ) -> Result<RecordReader> {
        let mut reader = Self::reader_with_policy(path, max_record, policy)?;
        // A bookmark names a physical offset. The same chain in another
        // physical layout (an emergency ledger promoted to the primary WAL
        // by a handback) no longer matches it: then authenticate the cut by
        // the chain itself, reading from the first retained frame to it.
        if !matches!(reader.scan.seek_to_cut(position, cut), Ok(true)) {
            reader = Self::reader_with_policy(path, max_record, policy)?;
            while reader.head().0 <= cut.0 {
                match reader.next_cut() {
                    Some(Ok(_)) => {}
                    Some(Err(reason)) => return Err(reason),
                    None => break,
                }
            }
        }
        if reader.head()
                != (
                    cut.0.checked_add(1).ok_or("journal sequence overflow")?,
                    cut.1,
                )
        {
            return Err("consumer bookmark no longer retained".into());
        }
        Ok(reader)
    }

    /// Authenticate a durable consumer bookmark before using it for reclamation.
    pub fn verify_read_position(
        path: &Path,
        max_record: usize,
        position: ReadPosition,
        cut: (u64, [u8; 32]),
        durable_through: u64,
    ) -> Result<()> {
        // A complete frame can be visible to a reader before the writer's fsync.
        if cut.0 >= durable_through {
            return Err("awaiting committed successor for reclamation".into());
        }
        let mut reader = Self::reader_after_position(path, max_record, position, cut)?;
        // Reclamation also needs the retained successor to extend this frame.
        if !reader.verify_successor()? {
            return Err("committed successor for reclamation is missing".into());
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_reclamation_failure_preserves_writer_accounting() -> Result<()> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(err)?;
        let root = std::env::temp_dir().join(format!(
            "mm-wal-reclaim-{}-{}", std::process::id(), nonce.as_nanos()
        ));
        std::fs::create_dir(&root).map_err(err)?;
        let result = (|| -> Result<()> {
            let path = root.join("core.wal");
            let mut journal = Journal::create(&path, 4096)?;
            journal.append(&"genesis")?;
            journal.rotate()?;
            journal.append(&"first covered segment")?;
            journal.rotate()?;
            let covered = journal.append(&"second covered segment")?;
            journal.rotate()?;
            journal.append_async(&"retained asynchronous successor", Class::Risk)?;
            let initial_bytes = journal.bytes_written;
            let first_bytes = std::fs::metadata(segment_path(&path, 1)).map_err(err)?.len();
            let second = segment_path(&path, 2);
            let saved = second.with_extension("saved");
            std::fs::rename(&second, &saved).map_err(err)?;
            std::fs::create_dir(&second).map_err(err)?;
            assert!(journal.reclaim_through(covered).is_err());
            assert!(!segment_path(&path, 1).exists());
            assert_eq!(journal.bytes_written, initial_bytes - first_bytes);
            assert_eq!(journal.sealed.len(), 2);
            assert_eq!(journal.sealed[1].index, 2);
            journal.finish_flush(true)?;
            assert_eq!(journal.durable.2, initial_bytes - first_bytes);
            std::fs::remove_dir(&second).map_err(err)?;
            std::fs::rename(&saved, &second).map_err(err)?;
            let second_bytes = std::fs::metadata(&second).map_err(err)?.len();
            assert_eq!(journal.reclaim_through(covered)?, [second]);
            assert_eq!(journal.bytes_written, initial_bytes - first_bytes - second_bytes);
            assert_eq!(journal.durable.2, journal.bytes_written);
            assert!(journal.reclaim_through(covered)?.is_empty());
            assert!(path.exists());
            assert!(segment_path(&path, 3).exists());
            assert!(!root.join("archive").exists());
            journal.append(&"writer continues after retry")?;
            Ok(())
        })();
        let cleaned = std::fs::remove_dir_all(&root).map_err(err);
        result.and(cleaned)
    }

    #[test]
    fn retained_segment_end_bookmark_resumes_without_older_segments() -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(err)?;
        let root = std::env::temp_dir().join(format!(
            "mm-wal-retention-{}-{}",
            std::process::id(),
            now.as_nanos()
        ));
        std::fs::create_dir(&root).map_err(err)?;
        let result = (|| -> Result<()> {
            let path = root.join("core.wal");
            let maximum = 4096;
            let mut journal = Journal::create(&path, maximum)?;
            journal.append(&"genesis")?;
            journal.rotate()?;
            journal.append(&"covered")?;
            journal.rotate()?;
            let sequence = journal.append(&"checkpoint and learner anchor")?;
            let position = journal.committed_position()?;
            let cut = (sequence, journal.head().1);
            journal.rotate()?;
            let successor = journal.append(&"unconsumed successor")?;

            let retired = journal.reclaim_through(sequence - 1)?;
            assert_eq!(retired.len(), 1);
            assert!(!retired[0].exists());
            assert!(!root.join("archive").exists());
            assert!(!segment_path(&path, 1).exists());
            assert_eq!(gap(&path)?.map(|gap| gap.first_retained_segment), Some(2));
            assert!(segment_path(&path, position.segment).exists());
            drop(journal);

            Journal::verify_read_position(&path, maximum, position, cut, successor)?;
            let mut reader = Journal::reader_after_position(&path, maximum, position, cut)?;
            assert_eq!(reader.next().transpose()?.map(|row| row.sequence), Some(successor));
            assert!(reader.next().is_none());

            let mut replayed = Vec::new();
            let (mut writer, torn) = Journal::resume_after_position(
                &path, maximum, TailPolicy::Strict, position, cut, |row| {
                    replayed.push(row.sequence);
                    Ok(())
                },
            )?;
            assert!(torn.is_none());
            assert_eq!(replayed, [successor]);
            assert_eq!(writer.append(&"resumed writer")?, successor + 1);
            Ok(())
        })();
        let cleaned = std::fs::remove_dir_all(&root).map_err(err);
        result.and(cleaned)
    }
}
