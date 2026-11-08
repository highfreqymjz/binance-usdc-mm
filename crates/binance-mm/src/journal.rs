//! Versioned, hash-chained write-ahead journal. A failed append poisons the writer.
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};
const MAGIC: &[u8; 8] = b"BMMWAL01";
#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub sequence: u64,
    pub previous_hash: [u8; 32],
    pub payload: serde_json::Value,
}
pub struct Journal {
    file: File,
    next: u64,
    hash: [u8; 32],
    max_record: usize,
    poisoned: bool,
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
            file,
            next: 1,
            hash: [0; 32],
            max_record,
            poisoned: false,
        })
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
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        self.poisoned = true;
        self.file
            .write_all(&(bytes.len() as u32).to_le_bytes())
            .map_err(err)?;
        self.file.write_all(&bytes).map_err(err)?;
        self.file.write_all(&hash).map_err(err)?;
        self.file.sync_all().map_err(err)?;
        self.hash = hash;
        self.next = next;
        self.poisoned = false;
        Ok(record.sequence)
    }
    pub fn read(path: &Path, max_record: usize) -> Result<Vec<Record>> {
        if max_record == 0 {
            return Err("invalid journal capacity".into());
        }
        let mut f = File::open(path).map_err(err)?;
        let mut magic = [0; 8];
        f.read_exact(&mut magic).map_err(err)?;
        if &magic != MAGIC {
            return Err("journal schema mismatch".into());
        }
        let mut records = vec![];
        let mut previous = [0; 32];
        let mut sequence = 1u64;
        loop {
            let mut len = [0; 4];
            if f.read(&mut len[..1]).map_err(err)? == 0 {
                break;
            }
            f.read_exact(&mut len[1..]).map_err(err)?;
            let n = u32::from_le_bytes(len) as usize;
            if n == 0 || n > max_record {
                return Err("journal record bound".into());
            }
            let mut bytes = vec![0; n];
            f.read_exact(&mut bytes).map_err(err)?;
            let mut hash = [0; 32];
            f.read_exact(&mut hash).map_err(err)?;
            let actual: [u8; 32] = Sha256::digest(&bytes).into();
            if hash != actual {
                return Err("journal checksum failure".into());
            }
            let record: Record = serde_json::from_slice(&bytes).map_err(err)?;
            if record.sequence != sequence || record.previous_hash != previous {
                return Err("journal chain failure".into());
            }
            previous = hash;
            sequence = sequence.checked_add(1).ok_or("sequence overflow")?;
            records.push(record);
        }
        Ok(records)
    }
}
