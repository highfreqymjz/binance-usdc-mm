//! Private, rebuildable file backing for immutable history. The durable copy is in the WAL and checkpoint.
use crate::Result;
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) const STORAGE_ERROR: &str = "history file storage: ";

pub(crate) fn storage_error(error: impl std::fmt::Display) -> String {
    format!("{STORAGE_ERROR}{error}")
}

#[derive(Debug)]
pub(crate) struct Segment {
    pub(crate) file: File,
    appended: Mutex<u64>,
}

impl Segment {
    pub(crate) fn new() -> Result<Arc<Self>> {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::var_os("MM_HISTORY_SPOOL_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        loop {
            let name = format!(
                "mm-history-{}-{}",
                std::process::id(),
                NONCE.fetch_add(1, Ordering::Relaxed)
            );
            let path = directory.join(name);
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
            {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                result => result.map_err(storage_error)?,
            };
            std::fs::remove_file(path).map_err(storage_error)?;
            return Ok(Arc::new(Self {
                file,
                appended: Mutex::new(0),
            }));
        }
    }

    pub(crate) fn append_record(&self, bytes: &[u8]) -> Result<u64> {
        let mut appended = self
            .appended
            .lock()
            .map_err(|_| "history file lock poisoned")?;
        let offset = *appended;
        let next = offset
            .checked_add(bytes.len() as u64)
            .ok_or("history file offset overflow")?;
        self.file
            .write_all_at(bytes, offset)
            .map_err(storage_error)?;
        *appended = next;
        Ok(offset)
    }

    pub(crate) fn append(&self, offset: u64, bytes: &[u8]) -> Result<Option<u64>> {
        let mut appended = self
            .appended
            .lock()
            .map_err(|_| "booking archive lock poisoned")?;
        if *appended != offset {
            return Ok(None);
        }
        let payload = offset
            .checked_add(4)
            .ok_or("booking archive offset overflow")?;
        let next = payload
            .checked_add(bytes.len() as u64)
            .ok_or("booking archive size overflow")?;
        self.file
            .write_all_at(&(bytes.len() as u32).to_le_bytes(), offset)
            .and_then(|()| self.file.write_all_at(bytes, payload))
            .map_err(storage_error)?;
        *appended = next;
        Ok(Some(next))
    }
}
