//! Bounded, atomic checkpoints for Learner state and retained own-order evidence.
use crate::Result;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const ALGORITHM: &str = env!("MM_LEARNING_ID");

// Limits apply to the serialized stream, independently of the service RSS limit.
const MAX_COMPRESSED: u64 = 256 << 20;
// A full-lifecycle window of ~110k records is over 512 MiB of plain JSON
// (Tokyo, 2026-11-24); the stream is never held whole.
const MAX_PLAIN: u64 = 2 << 30;
const STREAM_BUFFER: usize = 1 << 16;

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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    algorithm: String,
    binding: String,
}

pub(super) fn read_state<T: serde::de::DeserializeOwned>(
    directory: &Path,
    name: &str,
    binding: &str,
) -> Result<Option<T>> {
    let path = directory.join(name);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_COMPRESSED {
        return Err("learner checkpoint is not a bounded regular file".into());
    }
    let mut decoder = GzDecoder::new(BufReader::new(file.take(MAX_COMPRESSED))).take(MAX_PLAIN + 1);
    let mut stream = BufReader::with_capacity(STREAM_BUFFER, &mut decoder);
    let mut line = String::new();
    stream.by_ref().take(4096).read_line(&mut line).map_err(|e| e.to_string())?;
    if !line.ends_with('\n') {
        return Err("invalid learning header".into());
    }
    let header: Header = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    if header.binding != binding {
        return Err("own evidence checkpoint deployment mismatch".into());
    }
    if header.algorithm != ALGORITHM {
        return Err("learning checkpoint algorithm mismatch".into());
    }
    let progress = serde_json::from_reader(stream)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if decoder.limit() == 0 {
        return Err("decoded learner checkpoint exceeds capacity".into());
    }
    Ok(Some(progress))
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

pub(super) fn publish_state<T: Serialize>(
    directory: &Path,
    name: &str,
    binding: &str,
    progress: &T,
) -> Result<()> {
    // A non-finite number would be written as `null` and the checkpoint
    // could not be read back: the previous checkpoint is kept instead.
    mm_core::finite::check(progress)?;
    let tmp = directory.join(format!("{name}.partial"));
    let file = create_partial(&tmp)?;
    let sink = LimitedWriter::new(BufWriter::new(file), MAX_COMPRESSED);
    // serde_json emits one write per token, and every write into the encoder
    // re-runs the compressor on its output buffer; hand it whole blocks.
    let mut encoder = BufWriter::with_capacity(
        STREAM_BUFFER,
        LimitedWriter::new(GzEncoder::new(sink, Compression::fast()), MAX_PLAIN),
    );
    serde_json::to_writer(&mut encoder, &Header {
        algorithm: ALGORITHM.into(),
        binding: binding.into(),
    }).map_err(|e| e.to_string())?;
    encoder.write_all(b"\n").map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut encoder, progress).map_err(|e| e.to_string())?;
    let encoder = encoder.into_inner().map_err(|e| e.to_string())?;
    let mut writer = encoder.writer.finish().map_err(|e| e.to_string())?.writer;
    writer
        .flush()
        .and_then(|_| writer.get_ref().sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(tmp, directory.join(name)).map_err(|e| e.to_string())?;
    super::sync_directory(directory)
}
