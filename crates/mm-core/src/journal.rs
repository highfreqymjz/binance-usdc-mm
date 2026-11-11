//! Versioned, hash-chained write-ahead journal. A failed append poisons the writer.
//!
//! Frame: `u32 LE length | JSON record | SHA-256(JSON record)`, written with one
//! `write_all`. A crash can still leave a strict prefix of the final frame; the
//! tail is then Torn. Anything else that fails validation is Corrupt.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use trading_types::Result;
const MAGIC: &[u8; 8] = b"BMMWAL01";
/// Length prefix plus checksum.
const FRAMING: u64 = 36;
#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub sequence: u64,
    pub previous_hash: [u8; 32],
    pub payload: serde_json::Value,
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
fn hex(bytes: &[u8]) -> String {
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
    // Field order is fixed by `Record`, so the head of the next frame is known.
    let mut expected = serde_json::to_vec(&Record {
        sequence,
        previous_hash: previous,
        payload: serde_json::Value::Null,
    })
    .map_err(err)?;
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
/// Sequential validator over a length snapshot taken at open.
struct Scan {
    file: File,
    max_record: usize,
    /// End of the last validated frame.
    offset: u64,
    end: u64,
    next: u64,
    hash: [u8; 32],
}
impl Scan {
    fn open(mut file: File, max_record: usize) -> Result<Self> {
        let end = file.metadata().map_err(err)?.len();
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        if &magic != MAGIC {
            return Err("journal schema mismatch".into());
        }
        Ok(Self {
            file,
            max_record,
            offset: 8,
            end,
            next: 1,
            hash: [0; 32],
        })
    }
    fn step(&mut self) -> Result<Step> {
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
            "journal torn tail: {} incomplete bytes at offset {}; strict tail policy refuses to resume",
            self.end - self.offset,
            self.offset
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
    /// journal is shortened. Safe to repeat after a crash at any step.
    fn repair(&mut self, path: &Path) -> Result<TornTail> {
        let (mut tail, bytes) = self.torn_tail()?;
        let parent = directory(path);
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
pub struct Journal {
    file: Box<dyn DurableWrite>,
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    poisoned: bool,
    bytes_written: u64,
    maximum_bytes: Option<u64>,
    /// Distances below `maximum_bytes`; `reserved_bytes <= soft_bytes`.
    soft_bytes: u64,
    reserved_bytes: u64,
}
impl Journal {
    pub fn create(path: &Path, max_record: usize) -> Result<Self> {
        check_capacity(max_record)?;
        let mut options = OpenOptions::new();
        options.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(err)?;
        file.try_lock().map_err(err)?;
        file.write_all(MAGIC).map_err(err)?;
        file.sync_all().map_err(err)?;
        sync_directory(directory(path))?;
        Ok(Self {
            file: Box::new(file),
            next: 1,
            hash: [0; 32],
            max_record,
            poisoned: false,
            bytes_written: 8,
            maximum_bytes: None,
            soft_bytes: 0,
            reserved_bytes: 0,
        })
    }
    /// Bound the complete file, including header and record framing. Existing
    /// history is never truncated to meet a new limit.
    pub fn set_maximum_bytes(&mut self, limit: u64) -> Result<()> {
        if limit < self.bytes_written {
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
            .is_some_and(|limit| self.bytes_written > limit - self.soft_bytes)
    }
    /// True once a maximum-size Risk record could be refused by the soft
    /// watermark. Latching a halt here means no Risk record is ever refused
    /// for budget before the halt is durable. False without reserves.
    pub fn risk_headroom_exhausted(&self) -> bool {
        self.maximum_bytes.is_some_and(|limit| {
            self.soft_bytes > 0
                && self
                    .bytes_written
                    .saturating_add(self.max_record as u64)
                    .saturating_add(FRAMING)
                    > limit - self.soft_bytes
        })
    }
    pub fn append<T: Serialize>(&mut self, event: &T) -> Result<u64> {
        self.append_class(event, Class::Routine)
    }
    /// Budget refusals are decided before any byte is written and do not
    /// poison the writer.
    pub fn append_class<T: Serialize>(&mut self, event: &T, class: Class) -> Result<u64> {
        if self.poisoned {
            return Err("journal writer poisoned".into());
        }
        let payload = serde_json::to_value(event).map_err(err)?;
        let record = Record {
            sequence: self.next,
            previous_hash: self.hash,
            payload,
        };
        let bytes = serde_json::to_vec(&record).map_err(err)?;
        if bytes.len() > self.max_record {
            return Err("record capacity exceeded".into());
        }
        let next = self
            .next
            .checked_add(1)
            .ok_or("journal sequence overflow")?;
        let resulting_bytes = self
            .bytes_written
            .checked_add(bytes.len() as u64)
            .and_then(|n| n.checked_add(FRAMING))
            .ok_or("journal byte count overflow")?;
        if let Some(limit) = self.maximum_bytes {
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
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        // One write per frame: a crash leaves at most a prefix of this frame.
        let mut frame = Vec::with_capacity(bytes.len() + FRAMING as usize);
        frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(&bytes);
        frame.extend_from_slice(&hash);
        self.poisoned = true;
        self.file.write_all(&frame).map_err(err)?;
        self.file.durable_sync().map_err(err)?;
        self.hash = hash;
        self.bytes_written = resulting_bytes;
        self.next = next;
        self.poisoned = false;
        Ok(record.sequence)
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
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(err)?;
        file.try_lock().map_err(err)?;
        let mut scan = Scan::open(file, max_record)?;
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
            (true, TailPolicy::RepairTorn) => Some(scan.repair(path)?),
        };
        Ok((
            Self {
                file: Box::new(scan.file),
                next: scan.next,
                hash: scan.hash,
                max_record,
                poisoned: false,
                bytes_written: scan.offset,
                maximum_bytes: None,
                soft_bytes: 0,
                reserved_bytes: 0,
            },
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
            scan: Scan::open(File::open(path).map_err(err)?, max_record)?,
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
        let mut scan = Scan::open(File::open(path).map_err(err)?, max_record)?;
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
        Journal {
            file: Box::new(FaultSink {
                remaining: usize::MAX,
                fail_sync: true,
            }),
            next: 1,
            hash: [0; 32],
            max_record: 10000,
            poisoned: false,
            bytes_written: 8,
            maximum_bytes: None,
            soft_bytes: 0,
            reserved_bytes: 0,
        }
    }
    #[test]
    fn every_partial_wal_write_and_sync_failure_poison_the_writer() {
        let event = serde_json::json!({"intent":"fixture"});
        let bytes = serde_json::to_vec(&Record {
            sequence: 1,
            previous_hash: [0; 32],
            payload: event.clone(),
        })
        .unwrap();
        let frame_len = 4 + bytes.len() + 32;
        for cut in 0..=frame_len {
            let mut journal = Journal {
                file: Box::new(FaultSink {
                    remaining: cut,
                    fail_sync: cut == frame_len,
                }),
                next: 1,
                hash: [0; 32],
                max_record: 10000,
                poisoned: false,
                bytes_written: 8,
                maximum_bytes: None,
                soft_bytes: 0,
                reserved_bytes: 0,
            };
            assert!(journal.append(&event).is_err(), "cut={cut}");
            assert!(journal.poisoned);
            assert_eq!(journal.next, 1);
            assert_eq!(journal.hash, [0; 32]);
            assert!(journal.append(&event).unwrap_err().contains("poisoned"));
        }
    }
}
