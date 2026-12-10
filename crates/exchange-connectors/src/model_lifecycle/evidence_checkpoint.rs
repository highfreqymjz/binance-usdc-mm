//! Bounded, atomic checkpoints for Learner state and retained own-order evidence.
use crate::Result;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const SCHEMA: u32 = 7;

// Limits apply to the serialized stream, independently of the service RSS limit.
const MAX_COMPRESSED: u64 = 256 << 20;
// A full-lifecycle window of ~110k records is over 512 MiB of plain JSON
// (Tokyo, 2026-11-24); the stream is never held whole.
const MAX_PLAIN: u64 = 2 << 30;
const STREAM_BUFFER: usize = 1 << 16;

pub(super) struct LimitedWriter<W> {
    writer: W,
    remaining: u64,
}

impl<W> LimitedWriter<W> {
    pub(super) fn new(writer: W, remaining: u64) -> Self {
        Self { writer, remaining }
    }
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other("learner output exceeds byte capacity"));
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
struct Snapshot<T> {
    schema: u32,
    binding: String,
    progress: T,
}

pub(super) fn read_state<T: serde::de::DeserializeOwned>(
    directory: &Path,
    name: &str,
    binding: &str,
    version_prefix: &str,
) -> Result<Option<T>> {
    let path = directory.join(name);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for entry in fs::read_dir(directory).map_err(|e| format!("{}: {e}", directory.display()))? {
                let entry = entry.map_err(|e| format!("{}: {e}", directory.display()))?;
                if entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix(version_prefix)
                        .and_then(|name| name.strip_suffix(".json.gz"))
                        .is_some_and(|version| version.parse::<u32>().is_ok())
                }) {
                    return Err(format!(
                        "{} is missing with a versioned checkpoint present at {}; restore the current format before starting",
                        path.display(), entry.path().display(),
                    ));
                }
            }
            return Ok(None);
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_COMPRESSED {
        return Err("learner checkpoint is not a bounded regular file".into());
    }
    let mut decoder = GzDecoder::new(BufReader::new(file.take(MAX_COMPRESSED))).take(MAX_PLAIN + 1);
    // serde_json reads byte by byte; buffer the decoded stream.
    let snapshot: Snapshot<T> =
        serde_json::from_reader(BufReader::with_capacity(STREAM_BUFFER, &mut decoder))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    if decoder.limit() == 0 {
        return Err("decoded learner checkpoint exceeds capacity".into());
    }
    if snapshot.schema != SCHEMA || snapshot.binding != binding {
        return Err("own evidence checkpoint deployment or schema mismatch".into());
    }
    Ok(Some(snapshot.progress))
}

/// A predecessor's checkpoint, read once for `evidence_import`: its
/// schema, binding and progress as JSON (decoded block by block there),
/// and the SHA-256 of its compressed bytes. The same bounds as `read_state`.
pub(super) fn read_foreign(path: &Path) -> Result<(u32, String, serde_json::Value, String)> {
    use sha2::Digest;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_COMPRESSED {
        return Err("predecessor learning checkpoint is not a bounded regular file".into());
    }
    let mut compressed = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_COMPRESSED + 1).read_to_end(&mut compressed).map_err(|e| e.to_string())?;
    if compressed.len() as u64 > MAX_COMPRESSED {
        return Err("predecessor learning checkpoint exceeds capacity".into());
    }
    let digest: [u8; 32] = sha2::Sha256::digest(&compressed).into();
    let sha256 = mm_core::journal::hex(&digest);
    let mut decoder = GzDecoder::new(compressed.as_slice()).take(MAX_PLAIN + 1);
    let snapshot: Snapshot<serde_json::Value> =
        serde_json::from_reader(BufReader::with_capacity(STREAM_BUFFER, &mut decoder))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    if decoder.limit() == 0 {
        return Err("decoded predecessor learning checkpoint exceeds capacity".into());
    }
    Ok((snapshot.schema, snapshot.binding, snapshot.progress, sha256))
}

pub(super) fn publish_state<T: Serialize>(
    directory: &Path,
    name: &str,
    binding: &str,
    progress: &T,
) -> Result<()> {
    let tmp = directory.join(format!("{name}.partial"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let sink = LimitedWriter::new(BufWriter::new(file), MAX_COMPRESSED);
    // serde_json emits one write per token, and every write into the encoder
    // re-runs the compressor on its output buffer; hand it whole blocks.
    let mut encoder = BufWriter::with_capacity(
        STREAM_BUFFER,
        LimitedWriter::new(GzEncoder::new(sink, Compression::fast()), MAX_PLAIN),
    );
    serde_json::to_writer(
        &mut encoder,
        &Snapshot {
            schema: SCHEMA,
            binding: binding.into(),
            progress,
        },
    )
    .map_err(|e| e.to_string())?;
    let encoder = encoder.into_inner().map_err(|e| e.to_string())?;
    let mut writer = encoder.writer.finish().map_err(|e| e.to_string())?.writer;
    writer
        .flush()
        .and_then(|_| writer.get_ref().sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(tmp, directory.join(name)).map_err(|e| e.to_string())?;
    super::sync_directory(directory)
}

/// Remove every stale file for this checkpoint artifact after the current
/// checkpoint has already been restored and authenticated. The current process
/// has no reader for any other version or abandoned write.
pub(super) fn remove_stale_artifacts(
    directory: &Path,
    prefix: &str,
    suffix: &str,
    current_name: &str,
) -> Result<()> {
    current_name
        .strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(suffix))
        .and_then(|version| version.parse::<u32>().ok())
        .ok_or("current checkpoint name is not versioned")?;
    let mut removed = false;
    for entry in fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == current_name || !name.starts_with(prefix) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
        if metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            fs::remove_file(entry.path()).map_err(|error| error.to_string())?;
            removed = true;
        }
    }
    if removed {
        super::sync_directory(directory)?;
    }
    Ok(())
}
