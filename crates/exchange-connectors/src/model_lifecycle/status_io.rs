use crate::Result;
use std::{fs::{self, OpenOptions}, io::{self, Write}, os::unix::fs::OpenOptionsExt, path::Path};

pub(crate) struct LimitedWriter<W> {
    writer: W,
    remaining: u64,
}

impl<W> LimitedWriter<W> {
    pub(crate) fn new(writer: W, remaining: u64) -> Self {
        Self { writer, remaining }
    }
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other("output exceeds byte capacity"));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Single publisher per destination. Discard only the stale staging name,
/// never truncate the inode it references (it may alias permanent data).
pub(super) fn create_partial(path: &Path) -> Result<fs::File> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    OpenOptions::new().write(true).create_new(true).mode(0o640)
        .open(path).map_err(|e| format!("{}: {e}", path.display()))
}
