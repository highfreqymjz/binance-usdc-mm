//! Persistent consumer of committed own-execution evidence. The collector and
//! the service-side fit use the same ExportProgress and the same maturity law.
use crate::{
    Result,
    action_evidence::{ExportProgress, advance_from},
    daemon::{ConfigFile, state_dir},
    learning_store::PendingIndex,
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

const SCHEMA: u32 = 1;
const FILE: &str = "own-evidence-v1.json.gz";

// Limits apply to the serialized stream, independently of the service RSS limit.
const MAX_COMPRESSED: u64 = 256 << 20;
// A full-lifecycle window of ~110k records is over 512 MiB of plain JSON
// (Tokyo, 2026-11-24); the stream is never held whole.
const MAX_PLAIN: u64 = 2 << 30;
const STREAM_BUFFER: usize = 1 << 16;

struct LimitedWriter<W> {
    writer: W,
    remaining: u64,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other("learner checkpoint exceeds capacity"));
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

pub(super) fn read(directory: &Path, binding: &str) -> Result<Option<ExportProgress>> {
    read_state(directory, FILE, binding)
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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

fn publish(directory: &Path, binding: &str, progress: &ExportProgress) -> Result<()> {
    publish_state(directory, FILE, binding, progress)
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
    let sink = LimitedWriter {
        writer: BufWriter::new(file),
        remaining: MAX_COMPRESSED,
    };
    // serde_json emits one write per token, and every write into the encoder
    // re-runs the compressor on its output buffer; hand it whole blocks.
    let mut encoder = BufWriter::with_capacity(
        STREAM_BUFFER,
        LimitedWriter {
            writer: GzEncoder::new(sink, Compression::fast()),
            remaining: MAX_PLAIN,
        },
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

/// Follows the LearningStore cut whose Core records and corresponding labels
/// are durable. Opening the writer-side Store would repair its index, so this
/// process loads the checksummed index directly, read-only.
pub fn serve(config: &ConfigFile, poll: Duration) -> Result<()> {
    if poll.is_zero() {
        return Err("learner poll interval must be positive".into());
    }
    config.validate()?;
    let own = config
        .model_lifecycle
        .as_ref()
        .and_then(|p| p.own_orders.as_ref())
        .ok_or("learner requires a configured own-order maturity contract")?;
    let directory = own
        .checkpoint_directory
        .as_ref()
        .ok_or("missing own-order checkpoint directory")?;
    if !directory.is_absolute() {
        return Err("learner state path must be absolute".into());
    }
    fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("own-evidence.lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("learner state already in use: {e}"))?;
    let binding = mm_core::joint::controller::fingerprint(&config.binding)?;
    let contract = super::learner::identity(
        config
            .model_lifecycle
            .as_ref()
            .ok_or("missing learner policy")?,
        &config.binding,
    )?;
    let mut progress = read(directory, &binding)?.unwrap_or_default();
    let index = state_dir(config).join("learning");
    loop {
        if let Some(cut) = PendingIndex::published_cut(&index)? {
            let hash = mm_core::journal::parse_hex(&cut.chain_hash)
                .ok_or("invalid committed chain hash")?;
            if let Some((sequence, previous, _)) = progress.cut() {
                if sequence > cut.sequence || (sequence == cut.sequence && previous != hash) {
                    return Err("published learning cut regressed or changed chain".into());
                }
            }
            if progress.cut() != Some((cut.sequence, hash, own.maturity_ns)) {
                let state = advance_from(
                    &config.core_wal,
                    config.maximum_record_bytes,
                    cut.sequence,
                    hash,
                    own.maturity_ns,
                    own.command_capacity(),
                    &mut progress,
                    |_, _, _, _| Ok(()),
                )?;
                config.binding.check_state(state)?;
                publish(directory, &binding, &progress)?;
                super::learner::acknowledge(directory, &contract, progress.bookmark(), None)?;
            }
        }
        std::thread::sleep(poll);
    }
}
