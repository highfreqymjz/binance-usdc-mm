//! Durable own-order learning evidence (final design §9.2, §15.4): the
//! kernel's learning records (`mm_core::learning`) appended to
//! `<state dir>/learning/evidence-<start ns>.ndjson`, synced after every
//! turn that wrote any, rotated by size and never deleted here: this store
//! outlives the 60 s debug ring and the recovery WAL. At its total cap it
//! stops writing and reports it (no silent overwrite of evidence).
use crate::Result;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
};
pub const MAXIMUM_FILE_BYTES: u64 = 64 << 20;
pub const MAXIMUM_TOTAL_BYTES: u64 = 16 << 30;
pub struct Store {
    directory: PathBuf,
    started_ns: u64,
    part: u32,
    file: Option<File>,
    file_bytes: u64,
    total_bytes: u64,
    /// Records refused at the cap (or by a write error).
    pub dropped: u64,
}
impl Store {
    pub fn open(directory: PathBuf, started_ns: u64) -> Result<Self> {
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let total_bytes = std::fs::read_dir(&directory)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok()?.metadata().ok())
            .map(|m| m.len())
            .sum();
        Ok(Self {
            directory,
            started_ns,
            part: 0,
            file: None,
            file_bytes: 0,
            total_bytes,
            dropped: 0,
        })
    }
    fn rotate(&mut self) -> Result<()> {
        self.part += 1;
        let path = self.directory.join(format!(
            "evidence-{}-{:04}.ndjson",
            self.started_ns, self.part
        ));
        self.file = Some(
            OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        );
        self.file_bytes = 0;
        Ok(())
    }
    /// Appends `records` and syncs them; returns how many were written.
    pub fn append(&mut self, records: &[serde_json::Value]) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let mut written = 0;
        for record in records {
            let mut line = serde_json::to_vec(record).map_err(|e| e.to_string())?;
            line.push(b'\n');
            let n = line.len() as u64;
            if self.total_bytes + n > MAXIMUM_TOTAL_BYTES {
                self.dropped += (records.len() - written) as u64;
                break;
            }
            if self.file.is_none() || self.file_bytes + n > MAXIMUM_FILE_BYTES {
                self.rotate()?;
            }
            let file = self.file.as_mut().ok_or("learning store not open")?;
            file.write_all(&line).map_err(|e| e.to_string())?;
            self.file_bytes += n;
            self.total_bytes += n;
            written += 1;
        }
        if let Some(file) = &self.file {
            file.sync_data().map_err(|e| e.to_string())?;
        }
        Ok(written)
    }
}
