//! Versioned, hash-chained write-ahead journal. A failed append poisons the writer.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};
use trading_types::Result;
const MAGIC: &[u8; 8] = b"BMMWAL01";
#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub sequence: u64,
    pub previous_hash: [u8; 32],
    pub payload: serde_json::Value,
}
trait DurableWrite: Write + Send {
    fn durable_sync(&mut self) -> std::io::Result<()>;
}
impl DurableWrite for File {
    fn durable_sync(&mut self) -> std::io::Result<()> {
        self.sync_all()
    }
}
/// Streaming validated records: memory is bounded by max_record, not log age.
pub struct RecordReader {
    file: File,
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    done: bool,
}
impl Iterator for RecordReader {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match read_record(&mut self.file, self.max_record, self.next, self.hash) {
            Ok(Some((record, hash))) => {
                let Some(next) = self.next.checked_add(1) else {
                    self.done = true;
                    return Some(Err("sequence overflow".into()));
                };
                self.next = next;
                self.hash = hash;
                Some(Ok(record))
            }
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
fn read_record(
    file: &mut File,
    max_record: usize,
    sequence: u64,
    previous: [u8; 32],
) -> Result<Option<(Record, [u8; 32])>> {
    let mut len = [0; 4];
    if file.read(&mut len[..1]).map_err(err)? == 0 {
        return Ok(None);
    }
    file.read_exact(&mut len[1..]).map_err(err)?;
    let n = u32::from_le_bytes(len) as usize;
    if n == 0 || n > max_record {
        return Err("journal record bound".into());
    }
    let mut bytes = vec![0; n];
    file.read_exact(&mut bytes).map_err(err)?;
    let mut hash = [0; 32];
    file.read_exact(&mut hash).map_err(err)?;
    let actual: [u8; 32] = Sha256::digest(&bytes).into();
    if hash != actual {
        return Err("journal checksum failure".into());
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(err)?;
    if record.sequence != sequence || record.previous_hash != previous {
        return Err("journal chain failure".into());
    }
    Ok(Some((record, hash)))
}
pub struct Journal {
    file: Box<dyn DurableWrite>,
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    poisoned: bool,
    bytes_written: u64,
    maximum_bytes: Option<u64>,
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
impl Journal {
    pub fn create(path: &Path, max_record: usize) -> Result<Self> {
        if max_record == 0 || max_record > u32::MAX as usize {
            return Err("invalid journal capacity".into());
        }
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
        if let Some(parent) = path.parent() {
            File::open(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })
            .and_then(|f| f.sync_all())
            .map_err(err)?;
        }
        Ok(Self {
            file: Box::new(file),
            next: 1,
            hash: [0; 32],
            max_record,
            poisoned: false,
            bytes_written: 8,
            maximum_bytes: None,
        })
    }
    /// Bound the complete file, including header and record framing. Existing
    /// history is never truncated to meet a new limit.
    pub fn set_maximum_bytes(&mut self, limit: u64) -> Result<()> {
        if limit < self.bytes_written {
            return Err("journal already exceeds byte budget".into());
        }
        self.maximum_bytes = Some(limit);
        Ok(())
    }
    pub fn append<T: Serialize>(&mut self, event: &T) -> Result<u64> {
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
            .and_then(|n| n.checked_add(36))
            .ok_or("journal byte count overflow")?;
        if self
            .maximum_bytes
            .is_some_and(|limit| resulting_bytes > limit)
        {
            return Err("journal total byte budget exceeded".into());
        }
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        self.poisoned = true;
        self.file
            .write_all(&(bytes.len() as u32).to_le_bytes())
            .map_err(err)?;
        self.file.write_all(&bytes).map_err(err)?;
        self.file.write_all(&hash).map_err(err)?;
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
        mut visit: impl FnMut(&Record) -> Result<()>,
    ) -> Result<Self> {
        if max_record == 0 || max_record > u32::MAX as usize {
            return Err("invalid journal capacity".into());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(err)?;
        file.try_lock().map_err(err)?;
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        if &magic != MAGIC {
            return Err("journal schema mismatch".into());
        }
        let mut next = 1u64;
        let mut hash = [0; 32];
        while let Some((record, current)) = read_record(&mut file, max_record, next, hash)? {
            visit(&record)?;
            next = next.checked_add(1).ok_or("sequence overflow")?;
            hash = current;
        }
        let bytes_written = file.metadata().map_err(err)?.len();
        Ok(Self {
            file: Box::new(file),
            next,
            hash,
            max_record,
            poisoned: false,
            bytes_written,
            maximum_bytes: None,
        })
    }
    pub fn resume_streaming(path: &Path, max_record: usize) -> Result<Self> {
        Self::resume_with(path, max_record, |_| Ok(()))
    }
    pub fn reader(path: &Path, max_record: usize) -> Result<RecordReader> {
        if max_record == 0 || max_record > u32::MAX as usize {
            return Err("invalid journal capacity".into());
        }
        let mut file = File::open(path).map_err(err)?;
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(err)?;
        if &magic != MAGIC {
            return Err("journal schema mismatch".into());
        }
        Ok(RecordReader {
            file,
            next: 1,
            hash: [0; 32],
            max_record,
            done: false,
        })
    }
    pub fn read(path: &Path, max_record: usize) -> Result<Vec<Record>> {
        Self::reader(path, max_record)?.collect()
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
            };
            assert!(journal.append(&event).is_err(), "cut={cut}");
            assert!(journal.poisoned);
            assert_eq!(journal.next, 1);
            assert_eq!(journal.hash, [0; 32]);
            assert!(journal.append(&event).unwrap_err().contains("poisoned"));
        }
    }
}
