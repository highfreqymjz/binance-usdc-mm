//! Kernel state checkpoints of a core journal.
//!
//! A checkpoint is the complete `engine::State` after journal record
//! `sequence`, bound to that record's frame hash (`chain_hash`, the
//! `previous_hash` of record `sequence + 1`). It lives next to the journal as
//! `<journal>.ckpt<sequence, 20 digits>`:
//!
//! `BMMCKP01 | u32 LE header length | header JSON | state JSON | SHA-256 of all before`
//!
//! The header names the state's byte length and SHA-256. A checkpoint is
//! written under a temporary name, fsynced, renamed and its directory
//! fsynced, so a retained checkpoint name always has complete content. A
//! checkpoint is only ever used after every check passes: file checksum,
//! header, state hash, a state that serializes back to exactly the stored
//! bytes, and (by the engine) a journal whose chain continues from
//! `chain_hash`.
use crate::{
    Result,
    engine::State,
    journal::{hex, parse_hex},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"BMMCKP01";
const VERSION: u32 = 1;
/// Larger checkpoint files are refused before they are read.
pub const MAXIMUM_BYTES: u64 = 1 << 30;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub version: u32,
    /// Last journal record the state includes.
    pub sequence: u64,
    /// Frame hash of that record, lowercase hex.
    pub chain_hash: String,
    /// `State::sequence` of the stored state.
    pub state_sequence: u64,
    pub state_bytes: u64,
    pub state_sha256: String,
    /// `RequestBudget::ready` of `state.requests` and `state.config.requests`.
    /// The field is never deserialized (a configuration cannot claim
    /// readiness), so the checkpoint carries it beside the state.
    pub requests_ready: [bool; 2],
}

/// A verified checkpoint.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub header: Header,
    pub state: State,
    pub path: PathBuf,
}
impl Checkpoint {
    pub fn chain_hash(&self) -> Result<[u8; 32]> {
        parse_hex(&self.header.chain_hash).ok_or_else(|| "checkpoint chain hash invalid".into())
    }
}

fn ready(state: &State) -> [bool; 2] {
    [
        state.requests.budget.ready,
        state.config.requests.budget.ready,
    ]
}

/// SHA-256 over the state's serialization and the readiness it does not
/// deserialize: equal digests mean equal kernel states.
pub fn digest(state: &State) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(state).map_err(err)?);
    hasher.update(ready(state).map(u8::from));
    Ok(hex(&hasher.finalize()))
}

/// Checkpoint of `journal` at `sequence`.
pub fn path(journal: &Path, sequence: u64) -> PathBuf {
    let mut name = journal.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".ckpt{sequence:020}"));
    journal.with_file_name(name)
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

/// Checkpoints of `journal` by name, newest first. Temporary files are not
/// checkpoints.
pub fn list(journal: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let name = journal
        .file_name()
        .ok_or("journal path has no file name")?
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.ckpt");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory(journal)).map_err(err)? {
        let file = entry
            .map_err(err)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if let Some(digits) = file.strip_prefix(&prefix)
            && digits.len() == 20
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let sequence: u64 = digits.parse().map_err(err)?;
            found.push((sequence, path(journal, sequence)));
        }
    }
    found.sort_unstable_by_key(|f| std::cmp::Reverse(f.0));
    Ok(found)
}

/// Serialize `state` as the checkpoint after record `sequence` with frame
/// hash `chain_hash`. Refused unless the bytes decode back to the same state.
pub fn encode(state: &State, sequence: u64, chain_hash: [u8; 32]) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(state).map_err(err)?;
    let header = Header {
        version: VERSION,
        sequence,
        chain_hash: hex(&chain_hash),
        state_sequence: state.sequence,
        state_bytes: body.len() as u64,
        state_sha256: hex(&Sha256::digest(&body)),
        requests_ready: ready(state),
    };
    let head = serde_json::to_vec(&header).map_err(err)?;
    let mut bytes = Vec::with_capacity(body.len() + head.len() + 44);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&u32::try_from(head.len()).map_err(err)?.to_le_bytes());
    bytes.extend_from_slice(&head);
    bytes.extend_from_slice(&body);
    let checksum = Sha256::digest(&bytes);
    bytes.extend_from_slice(&checksum);
    // Never write what cannot be read back as this exact state.
    let (_, decoded) = decode(&bytes)?;
    if digest(&decoded)? != digest(state)? {
        return Err("kernel state does not survive a checkpoint round trip".into());
    }
    Ok(bytes)
}

/// Verify and parse checkpoint bytes.
pub fn decode(bytes: &[u8]) -> Result<(Header, State)> {
    if bytes.len() < 44 || &bytes[..8] != MAGIC {
        return Err("checkpoint schema mismatch".into());
    }
    let (content, checksum) = bytes.split_at(bytes.len() - 32);
    if Sha256::digest(content)[..] != *checksum {
        return Err("checkpoint checksum failure".into());
    }
    let length = u32::from_le_bytes(content[8..12].try_into().map_err(err)?) as usize;
    let head = content
        .get(12..12 + length)
        .ok_or("checkpoint header length out of bounds")?;
    let header: Header = serde_json::from_slice(head).map_err(err)?;
    let body = &content[12 + length..];
    if header.version != VERSION
        || header.state_bytes != body.len() as u64
        || parse_hex(&header.chain_hash).is_none()
        || header.state_sha256 != hex(&Sha256::digest(body))
    {
        return Err("checkpoint header disagrees with its state".into());
    }
    let mut state: State = serde_json::from_slice(body).map_err(err)?;
    [
        state.requests.budget.ready,
        state.config.requests.budget.ready,
    ] = header.requests_ready;
    // Anything the state does not deserialize faithfully shows up here.
    if serde_json::to_vec(&state).map_err(err)? != body || state.sequence != header.state_sequence {
        return Err("checkpoint state does not reproduce its stored bytes".into());
    }
    Ok((header, state))
}

/// Read and verify the checkpoint at `path`, whose name must agree with it.
pub fn load(path: &Path) -> Result<Checkpoint> {
    let length = std::fs::metadata(path).map_err(err)?.len();
    if length > MAXIMUM_BYTES {
        return Err("checkpoint exceeds its size bound".into());
    }
    let bytes = std::fs::read(path).map_err(err)?;
    let (header, state) = decode(&bytes)?;
    let named = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once(".ckpt"))
        .and_then(|(_, digits)| digits.parse::<u64>().ok());
    if named != Some(header.sequence) {
        return Err("checkpoint name disagrees with its sequence".into());
    }
    Ok(Checkpoint {
        header,
        state,
        path: path.to_path_buf(),
    })
}

/// Durability steps of `write_with`, each reported after it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Temporary file created, empty.
    Created,
    /// Half of the bytes written to the temporary file.
    Partial,
    /// Every byte written, not yet fsynced.
    Written,
    /// Temporary file fsynced.
    Synced,
    /// Renamed to its checkpoint name.
    Renamed,
    /// Directory fsynced: the checkpoint is durable.
    DirectorySynced,
    /// Older checkpoints removed (engine).
    Pruned,
    /// Covered journal segments archived (engine).
    Archived,
}

/// Write `bytes` as the checkpoint of `journal` at `sequence`. `step` runs
/// after each step; an error from it stops the write there, as a crash
/// would. A stale temporary file from an earlier attempt is replaced.
pub fn write_with(
    journal: &Path,
    sequence: u64,
    bytes: &[u8],
    step: &mut dyn FnMut(Step) -> Result<()>,
) -> Result<PathBuf> {
    let target = path(journal, sequence);
    let mut temporary = target.clone().into_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(err)?;
    step(Step::Created)?;
    let half = bytes.len() / 2;
    file.write_all(&bytes[..half]).map_err(err)?;
    step(Step::Partial)?;
    file.write_all(&bytes[half..]).map_err(err)?;
    step(Step::Written)?;
    file.sync_all().map_err(err)?;
    step(Step::Synced)?;
    std::fs::rename(&temporary, &target).map_err(err)?;
    step(Step::Renamed)?;
    sync_directory(directory(&target))?;
    step(Step::DirectorySynced)?;
    Ok(target)
}

/// Remove checkpoint files, then make the removal durable.
pub fn remove(paths: &[PathBuf]) -> Result<()> {
    let mut directories = Vec::new();
    for path in paths {
        std::fs::remove_file(path).map_err(err)?;
        let parent = directory(path).to_path_buf();
        if !directories.contains(&parent) {
            directories.push(parent);
        }
    }
    for parent in directories {
        sync_directory(&parent)?;
    }
    Ok(())
}
