//! Kernel state checkpoints of a core journal.
//!
//! A checkpoint is the complete `engine::State` after journal record
//! `sequence`, bound to that record's frame hash (`chain_hash`, the
//! `previous_hash` of record `sequence + 1`). It lives next to the journal as
//! `<journal>.ckpt<sequence, 20 digits>`:
//!
//! `BMMCKP01 | u32 LE header length | header JSON | zlib state JSON | SHA-256 of all before`
//!
//! The header requires `engine::STATE_VERSION`, the structure of the state it
//! holds. A foreign schema stops recovery before payload decompression.
//! Never skip a version boundary to select an older state.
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
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"BMMCKP01";
const VERSION: u32 = 3;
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
    /// Required current state schema; no absent-field historical decoding.
    pub state_version: u32,
    /// Frame bookmark for incremental recovery. Seed checkpoints created by
    /// watchdog takeover are anchored by the destination segment header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) wal_position: Option<crate::journal::ReadPosition>,
}
/// Why a checkpoint cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The checksummed file is outside the current format. Do not
    /// quarantine it as damaged or try an older recovery anchor.
    Incompatible(String),
    /// Temporary storage or a checkpoint file could not be accessed.
    Unavailable(String),
    /// Damaged, foreign or inconsistent.
    Invalid(String),
}
fn state_refusal(reason: String) -> Refusal {
    if reason.starts_with(crate::history_file::STORAGE_ERROR) {
        Refusal::Unavailable(reason)
    } else {
        Refusal::Invalid(reason)
    }
}

/// Keep failures reading the backing file distinguishable from malformed
/// compressed data, including through the decompressor and JSON decoder.
struct CheckpointInput<R>(R);

impl<R: Read> Read for CheckpointInput<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes).map_err(|e| io::Error::new(
            e.kind(), crate::history_file::storage_error(e),
        ))
    }
}

struct VerifiedBody<R> {
    source: R,
    hash: Sha256,
    size: u64,
    limit: u64,
}

impl<R: Read> Read for VerifiedBody<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read(bytes)?;
        self.size += count as u64;
        if self.size > self.limit {
            return Err(io::Error::other("checkpoint state exceeds its declared length"));
        }
        self.hash.update(&bytes[..count]);
        Ok(count)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incompatible(reason) | Self::Unavailable(reason) | Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

/// A verified checkpoint.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub(crate) stamp: FileStamp,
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

struct HashedBody<W> {
    sink: W,
    hash: Sha256,
    size: u64,
    limit: u64,
}

impl<W: Write> Write for HashedBody<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.limit - self.size {
            return Err(io::Error::other("checkpoint state exceeds its size bound"));
        }
        let count = self.sink.write(bytes)?;
        self.hash.update(&bytes[..count]);
        self.size += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> { self.sink.flush() }
}

fn serialize_body<W: Write>(state: &State, sink: W, limit: u64) -> Result<HashedBody<W>> {
    crate::finite::check(state)?;
    let mut body = HashedBody { sink, hash: Sha256::new(), size: 0, limit };
    let mut buffered = BufWriter::with_capacity(1 << 16, &mut body);
    serde_json::to_writer(&mut buffered, state).map_err(err)?;
    buffered.flush().map_err(err)?;
    drop(buffered);
    Ok(body)
}

/// SHA-256 over the state's serialization and the readiness it does not
/// deserialize: equal digests mean equal kernel states.
pub fn digest(state: &State) -> Result<String> {
    let mut hasher = serialize_body(state, io::sink(), u64::MAX)?.hash;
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
    let prefix = prefix(journal)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory(journal)).map_err(err)? {
        let file = entry
            .map_err(err)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if let Some(sequence) = named_sequence(&file, &prefix, "") {
            found.push((sequence, path(journal, sequence)));
        }
    }
    found.sort_unstable_by_key(|f| std::cmp::Reverse(f.0));
    Ok(found)
}

/// Serialize `state` as the checkpoint after record `sequence` with frame
/// hash `chain_hash`. Refused unless the bytes decode back to the same state.
pub fn encode(
    state: &State,
    sequence: u64,
    chain_hash: [u8; 32],
    wal_position: Option<crate::journal::ReadPosition>,
) -> Result<Vec<u8>> {
    let encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let body = serialize_body(state, encoder, MAXIMUM_BYTES)?;
    let compressed = body.sink.finish().map_err(err)?;
    let header = Header {
        version: VERSION,
        sequence,
        chain_hash: hex(&chain_hash),
        state_sequence: state.sequence,
        state_bytes: body.size,
        state_sha256: hex(&body.hash.finalize()),
        requests_ready: ready(state),
        state_version: crate::engine::STATE_VERSION,
        wal_position,
    };
    let head = serde_json::to_vec(&header).map_err(err)?;
    let total = compressed.len().checked_add(head.len()).and_then(|v| v.checked_add(44))
        .filter(|v| *v as u64 <= MAXIMUM_BYTES).ok_or("compressed checkpoint exceeds recovery bound")?;
    let mut bytes = compressed;
    let offset = 12 + head.len();
    let payload_len = bytes.len();
    bytes.try_reserve_exact(total - payload_len).map_err(err)?;
    bytes.resize(total - 32, 0);
    bytes.copy_within(..payload_len, offset);
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&u32::try_from(head.len()).map_err(err)?.to_le_bytes());
    bytes[12..offset].copy_from_slice(&head);
    let checksum = Sha256::digest(&bytes);
    bytes.extend_from_slice(&checksum);
    // Verify the compressed representation before it can become a recovery anchor.
    let (_, decoded) = decode_checked(&bytes).map_err(|refusal| refusal.to_string())?;
    if ready(&decoded) != ready(state) {
        return Err("kernel state does not survive a checkpoint round trip".into());
    }
    Ok(bytes)
}

/// Verify and parse checkpoint bytes.
pub fn decode(bytes: &[u8]) -> Result<(Header, State)> {
    decode_checked(bytes).map_err(|refusal| refusal.to_string())
}

/// As `decode`, telling an intact checkpoint of another state structure
/// version apart from a damaged one.
pub fn decode_checked(bytes: &[u8]) -> std::result::Result<(Header, State), Refusal> {
    decode_reader(io::Cursor::new(bytes), bytes.len() as u64)
}

pub(crate) fn verify_retained_file(path: &Path, stamp: FileStamp) -> Result<()> {
    let mut file = open_checkpoint(path)?;
    if FileStamp::from_metadata(file.metadata().map_err(err)?) != stamp {
        return Err("retained checkpoint file changed".into());
    }
    verify_checksum(&mut file, stamp.length).map_err(err)
}

fn verify_checksum(source: &mut impl Read, length: u64) -> std::result::Result<(), Refusal> {
    let invalid = |reason: &str| Refusal::Invalid(reason.into());
    let unavailable = |e: io::Error| Refusal::Unavailable(err(e));
    let content_len = length - 32;
    let mut hash = Sha256::new();
    let mut chunk = [0u8; 32768];
    let mut remaining = content_len;
    while remaining != 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        source.read_exact(&mut chunk[..count]).map_err(unavailable)?;
        hash.update(&chunk[..count]);
        remaining -= count as u64;
    }
    let mut checksum = [0; 32];
    source.read_exact(&mut checksum).map_err(unavailable)?;
    if hash.finalize()[..] != checksum {
        return Err(invalid("checkpoint checksum failure"));
    }
    Ok(())
}

fn decode_reader<R: Read + Seek>(mut source: R, length: u64) -> std::result::Result<(Header, State), Refusal> {
    let invalid = |reason: &str| Refusal::Invalid(reason.into());
    let unavailable = |e: io::Error| Refusal::Unavailable(err(e));
    if !(44..=MAXIMUM_BYTES).contains(&length) {
        return Err(invalid("checkpoint schema mismatch"));
    }
    verify_checksum(&mut source, length)?;
    let content_len = length - 32;
    source.rewind().map_err(unavailable)?;
    let mut prefix = [0u8; 12];
    source.read_exact(&mut prefix).map_err(unavailable)?;
    if &prefix[..8] != MAGIC {
        return Err(Refusal::Incompatible("checkpoint schema mismatch".into()));
    }
    let head_len = u64::from(u32::from_le_bytes(prefix[8..].try_into().unwrap()));
    let offset = 12 + head_len;
    let payload_len = content_len.checked_sub(offset)
        .ok_or_else(|| invalid("checkpoint header length out of bounds"))?;
    let header: Header = serde_json::from_reader(BufReader::new((&mut source).take(head_len)))
        .map_err(|e| if e.is_io() { Refusal::Unavailable(err(e)) } else { Refusal::Incompatible(err(e)) })?;
    if header.version != VERSION || header.state_version != crate::engine::STATE_VERSION {
        return Err(Refusal::Incompatible(format!(
            "checkpoint at {} requires format {} and state {}, found format {} and state {}",
            header.sequence, VERSION, crate::engine::STATE_VERSION, header.version, header.state_version,
        )));
    }
    if header.state_bytes > MAXIMUM_BYTES || parse_hex(&header.chain_hash).is_none() {
        return Err(invalid("checkpoint header exceeds bounds or lacks its chain hash"));
    }
    source.seek(SeekFrom::Start(offset)).map_err(unavailable)?;
    let payload = BufReader::new(CheckpointInput((&mut source).take(payload_len)));
    let mut verified = VerifiedBody {
        source: flate2::bufread::ZlibDecoder::new(payload),
        hash: Sha256::new(),
        size: 0,
        limit: header.state_bytes,
    };
    let buffered = BufReader::with_capacity(1 << 16, &mut verified);
    let decoded = serde_json::from_reader(buffered).map_err(|e| {
        // A checksummed payload with a different field contract must
        // never be skipped in favour of an earlier recovery anchor.
        let data_error = e.is_data();
        let reason = err(e);
        if data_error && !reason.starts_with(crate::history_file::STORAGE_ERROR) {
            Refusal::Incompatible(reason)
        } else {
            state_refusal(reason)
        }
    })?;
    if verified.source.total_in() != payload_len {
        return Err(invalid("incomplete or trailing checkpoint payload"));
    }
    if verified.size != header.state_bytes || header.state_sha256 != hex(&verified.hash.finalize()) {
        return Err(invalid("checkpoint header disagrees with its state"));
    }
    fn body<R: Read + Seek>(source: &mut R, offset: u64, length: u64)
        -> std::result::Result<impl BufRead + '_, Refusal> {
        source.seek(SeekFrom::Start(offset)).map_err(|e| Refusal::Unavailable(err(e)))?;
        let raw = BufReader::new(CheckpointInput(source.take(length)));
        let stream: Box<dyn Read + '_> = Box::new(flate2::bufread::ZlibDecoder::new(raw));
        Ok(BufReader::with_capacity(1 << 16, stream))
    }
    let state = parse_state(&header, decoded, body(&mut source, offset, payload_len)?)?;
    Ok((header, state))
}

/// The state of a checkpoint body whose frame and digests are already
/// verified: parsed, given the readiness the header carries, and required
/// to re-encode to the very bytes it was parsed from.
fn parse_state(header: &Header, mut state: State, body: impl BufRead) -> std::result::Result<State, Refusal> {
    state.ledger.validate_recovered_contract(&state.config.contract).map_err(state_refusal)?;
    state.validate_execution_ownership().map_err(state_refusal)?;
    state.validate_estimator_boundary().map_err(state_refusal)?;
    state.validate_settled_reports().map_err(state_refusal)?;
    let invalid = |reason: &str| Refusal::Invalid(reason.into());
    [
        state.requests.budget.ready,
        std::sync::Arc::make_mut(&mut state.config)
            .requests
            .budget
            .ready,
    ] = header.requests_ready;
    let valid_operating_anchor = |anchor: &crate::engine::OperatingWalAnchor| {
        (2..=header.sequence).contains(&anchor.sequence)
            && parse_hex(&anchor.chain_sha256).is_some()
            && (anchor.sequence != header.sequence || anchor.chain_sha256 == header.chain_hash)
    };
    if state.operating_ledger.closing.as_ref().is_some_and(|closing| closing.position != 0) {
        return Err(invalid("checkpoint operating close is not flat"));
    }
    for cut in state.operating_opening.iter()
        .chain(state.operating_ledger.closing.iter())
    {
        cut.validate(&state.config.contract).map_err(|reason| invalid(&reason))?;
    }
    let opening_anchor = state.operating_opening.as_ref()
        .and_then(|opening| opening.wal_anchor.as_ref());
    if state.operating_opening.is_some() && opening_anchor.is_none_or(|anchor| !valid_operating_anchor(anchor)) {
        return Err(invalid("checkpoint operating opening disagrees with its WAL anchor"));
    }
    let in_operating_range = |sequence: u64| {
        opening_anchor.is_some_and(|anchor| sequence > anchor.sequence)
            && sequence <= header.sequence
    };
    let projection = &state.operating_ledger;
    if let Some(closing) = &projection.closing
        && (closing.wal_anchor.as_ref().is_none_or(|anchor| {
            !valid_operating_anchor(anchor)
                || opening_anchor.is_none_or(|opening| anchor.sequence <= opening.sequence)
        }) || state.operating_opening.as_ref().is_none_or(|opening| {
            closing.completed_ns <= opening.completed_ns
        }))
    {
        return Err(invalid("checkpoint operating close disagrees with its opening or WAL anchor"));
    }
    let in_operating_range = |sequence| {
        in_operating_range(sequence)
            && projection.closing.as_ref().and_then(|cut| cut.wal_anchor.as_ref())
                .is_none_or(|anchor| sequence <= anchor.sequence)
    };
    // The booking archive spans reopens. Validate the disjoint WAL
    // ranges first, then merge them with the ordered batches in one pass.
    let mut previous_end = None;
    for period in &projection.previous {
        let (Some(start), Some(end)) = (&period.opening.wal_anchor, &period.closing.wal_anchor) else {
            return Err(invalid("prior operating period lacks WAL anchors"));
        };
        period.opening.validate(&state.config.contract).map_err(state_refusal)?;
        period.closing.validate(&state.config.contract).map_err(state_refusal)?;
        if !valid_operating_anchor(start) || !valid_operating_anchor(end)
            || start.sequence >= end.sequence || period.closing.position != 0
            || period.opening.completed_ns >= period.closing.completed_ns
            || previous_end.is_some_and(|(seq, time)| start.sequence <= seq || period.opening.completed_ns < time)
            || period.first_unprojected_sequence.is_some_and(|seq| seq <= start.sequence || seq > end.sequence)
        {
            return Err(invalid("invalid prior operating period"));
        }
        previous_end = Some((end.sequence, period.closing.completed_ns));
    }
    if previous_end.is_some_and(|(seq, time)| opening_anchor.is_none_or(|start| start.sequence <= seq)
        || state.operating_opening.as_ref().is_none_or(|cut| cut.completed_ns < time))
    {
        return Err(invalid("operating period overlaps previous close"));
    }
    let mut ranges = projection.previous.iter().map(|period| (
        period.opening.wal_anchor.as_ref().expect("validated anchor").sequence,
        period.closing.wal_anchor.as_ref().expect("validated anchor").sequence,
    )).peekable();
    projection.visit_all_bookings(|sequence, _| {
        while ranges.peek().is_some_and(|&(_, end)| sequence > end) { ranges.next(); }
        if ranges.peek().is_some_and(|&(start, _)| sequence > start) || in_operating_range(sequence) {
            Ok(())
        } else {
            Err("financial booking outside operating range".into())
        }
    }).map_err(state_refusal)?;
    drop(ranges);
    if projection.first_unprojected_sequence.is_some_and(|sequence| !in_operating_range(sequence))
    {
        return Err(invalid("checkpoint financial projection lies outside its operating WAL range"));
    }
    // Anything the state does not deserialize faithfully shows up here.
    struct Compare<R>(R);
    impl<R: BufRead> Write for Compare<R> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let available = self.0.fill_buf()?;
            let count = available.len().min(bytes.len());
            if available[..count] != bytes[..count] || count == 0 && !bytes.is_empty() {
                return Err(io::Error::other("checkpoint canonical state differs"));
            }
            self.0.consume(count);
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let mut comparable = Compare(body);
    let mut buffered = BufWriter::with_capacity(1 << 16, &mut comparable);
    serde_json::to_writer(&mut buffered, &state).map_err(|e| state_refusal(err(e)))?;
    buffered.flush().map_err(|e| state_refusal(err(e)))?;
    drop(buffered);
    if !comparable.0.fill_buf().map_err(|e| state_refusal(err(e)))?.is_empty()
        || state.sequence != header.state_sequence
    {
        return Err(invalid(
            "checkpoint state does not reproduce its stored bytes",
        ));
    }
    state.operating_ledger.compact_recovered_metrics().map_err(state_refusal)?;
    state.archive_recovered_terminal_reports().map_err(state_refusal)?;
    state.release_recovered_send_state();
    Ok(state)
}

fn open_checkpoint(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(err)?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err("checkpoint is not a regular file".into());
    }
    Ok(file)
}

/// Read and verify the checkpoint at `path`, whose name must agree with it.
pub fn load(path: &Path) -> Result<Checkpoint> {
    load_checked(path).map_err(|refusal| format!("{}: {refusal}", path.display()))
}

/// As `load`, telling an incompatible checkpoint apart from a damaged one.
fn load_checked(path: &Path) -> std::result::Result<Checkpoint, Refusal> {
    let invalid = |reason: String| Refusal::Invalid(reason);
    let mut file = open_checkpoint(path).map_err(Refusal::Unavailable)?;
    let stamp = FileStamp::from_metadata(file.metadata().map_err(|e| Refusal::Unavailable(err(e)))?);
    let length = stamp.length;
    if length > MAXIMUM_BYTES {
        return Err(invalid("checkpoint exceeds its size bound".into()));
    }
    let (header, state) = decode_reader(&mut file, length)?;
    if FileStamp::from_metadata(file.metadata().map_err(|e| Refusal::Unavailable(err(e)))?) != stamp {
        return Err(Refusal::Unavailable("checkpoint changed while reading".into()));
    }
    let named = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once(".ckpt"))
        .and_then(|(_, digits)| digits.parse::<u64>().ok());
    if named != Some(header.sequence) {
        return Err(invalid(
            "checkpoint name disagrees with its sequence".into(),
        ));
    }
    Ok(Checkpoint {
        stamp,
        header,
        state,
        path: path.to_path_buf(),
    })
}

fn temporary(target: &Path) -> PathBuf {
    let mut temporary = target.to_path_buf().into_os_string();
    temporary.push(".tmp");
    PathBuf::from(temporary)
}

/// Identifies the verified inode and its contents through the writer handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    device: u64,
    inode: u64,
    length: u64,
    change_seconds: i64,
    change_nanos: i64,
}

impl FileStamp {
    pub(crate) fn from_metadata(metadata: std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(), inode: metadata.ino(), length: metadata.len(),
            change_seconds: metadata.ctime(), change_nanos: metadata.ctime_nsec(),
        }
    }
}

// Between open and try_lock another writer may have published the
// temporary inode. Never truncate a renamed checkpoint or a hard link.
fn owns_temporary(file: &File, path: &Path) -> Result<bool> {
    let locked = file.metadata().map_err(err)?;
    let named = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(err(e)),
    };
    Ok(locked.is_file() && locked.nlink() == 1 && named.is_file()
        && (locked.dev(), locked.ino()) == (named.dev(), named.ino()))
}

/// Write the checkpoint of `journal` at `sequence` durably. Hold the temporary
/// file lock through the rename and directory sync.
pub(crate) fn write_state(journal: &Path, state: &State, sequence: u64, chain_hash: [u8; 32],
    wal_position: Option<crate::journal::ReadPosition>, maximum: Option<u64>) -> Result<(PathBuf, u64, FileStamp, crate::engine::CheckpointArchives)> {
    let limit = maximum.unwrap_or(MAXIMUM_BYTES).min(MAXIMUM_BYTES);
    let target = path(journal, sequence);
    let temporary = temporary(&target);
    let mut options = OpenOptions::new();
    // Truncated only once the lock is held: the file may be another
    // writer's, in progress.
    options.read(true).write(true).create(true).truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(unix)]
    {
        // Group-readable like the WAL segments: a Learner without its own
        // state starts from the newest Core checkpoint.
        options.mode(0o640);
    }
    let mut file = options.open(&temporary).map_err(err)?;
    file.try_lock()
        .map_err(|e| format!("checkpoint temporary file held by another writer: {e}"))?;
    if !owns_temporary(&file, &temporary)? {
        return Err("checkpoint staging file replaced or aliased".into());
    }
    file.set_len(0).map_err(err)?;
    let encoder = flate2::write::ZlibEncoder::new(&mut file, flate2::Compression::fast());
    let encoded = serialize_body(state, encoder, MAXIMUM_BYTES)?;
    let state_bytes = encoded.size;
    let state_sha256 = hex(&encoded.hash.finalize());
    let mut file = encoded.sink.finish().map_err(err)?;
    let compressed_bytes = file.stream_position().map_err(err)?;
    let header = Header {
        version: VERSION, sequence, chain_hash: hex(&chain_hash), state_sequence: state.sequence,
        state_bytes, state_sha256, requests_ready: ready(state),
        state_version: crate::engine::STATE_VERSION, wal_position,
    };
    let head = serde_json::to_vec(&header).map_err(err)?;
    let prefix_bytes = 12u64.checked_add(head.len() as u64).ok_or("checkpoint header size overflow")?;
    let content_bytes = prefix_bytes.checked_add(compressed_bytes)
        .filter(|size| size.checked_add(32).is_some_and(|total| total <= limit))
        .ok_or("checkpoint exceeds its recovery bound")?;

    // The state is serialized once. Shift the compressed body to make room
    // for the header, whose verified length and digest are now known.
    file.set_len(content_bytes).map_err(err)?;
    let mut remaining = compressed_bytes;
    let mut chunk = vec![0u8; 1 << 16];
    while remaining > 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        let source = remaining - count as u64;
        file.seek(SeekFrom::Start(source)).map_err(err)?;
        file.read_exact(&mut chunk[..count]).map_err(err)?;
        file.seek(SeekFrom::Start(prefix_bytes + source)).map_err(err)?;
        file.write_all(&chunk[..count]).map_err(err)?;
        remaining = source;
    }
    file.seek(SeekFrom::Start(0)).map_err(err)?;
    file.write_all(MAGIC).map_err(err)?;
    file.write_all(&u32::try_from(head.len()).map_err(err)?.to_le_bytes()).map_err(err)?;
    file.write_all(&head).map_err(err)?;

    let mut checksum = Sha256::new();
    file.rewind().map_err(err)?;
    let mut remaining = content_bytes;
    while remaining > 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        file.read_exact(&mut chunk[..count]).map_err(err)?;
        checksum.update(&chunk[..count]);
        remaining -= count as u64;
    }
    let length = content_bytes + 32;
    file.seek(SeekFrom::Start(content_bytes)).map_err(err)?;
    let checksum = checksum.finalize();
    file.write_all(&checksum).map_err(err)?;
    file.rewind().map_err(err)?;
    let (_, restored) = decode_reader(&mut file, length).map_err(err)?;
    if ready(&restored) != ready(state) {
        return Err("checkpoint request readiness changed during recovery".into());
    }
    let archives = crate::engine::CheckpointArchives::from_state(restored);
    file.sync_all().map_err(err)?;
    if !owns_temporary(file, &temporary)? {
        return Err("checkpoint staging file changed before publication".into());
    }
    std::fs::rename(&temporary, &target).map_err(err)?;
    sync_directory(directory(&target))?;
    Ok((target, length, FileStamp::from_metadata(file.metadata().map_err(err)?), archives))
}

/// The sequence of a checkpoint file name of `journal` followed by `suffix`
/// (`""`: a checkpoint, `".tmp"`: its temporary file).
fn named_sequence(file: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let digits = file.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn prefix(journal: &Path) -> Result<String> {
    Ok(format!(
        "{}.ckpt",
        journal
            .file_name()
            .ok_or("journal path has no file name")?
            .to_string_lossy()
    ))
}

/// Delete the temporary files a checkpoint write of `journal` left behind
/// when it was interrupted. Only this journal's own temporaries
/// (`<journal>.ckpt<20 digits>.tmp`) are considered, and one whose lock is
/// held (a write in progress, such as an offline writer's) is left alone.
/// The caller holds the journal's writer lock, so no service checkpoint of
/// this journal is in progress either.
pub fn remove_stale_temporaries(journal: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for path in temporaries(journal)? {
        let Ok(handle) = OpenOptions::new().write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) else {
            continue;
        };
        match handle.try_lock() {
            Ok(()) => {
                if owns_temporary(&handle, &path)? {
                    std::fs::remove_file(&path).map_err(err)?;
                    removed.push(path);
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(err(e)),
        }
    }
    if !removed.is_empty() {
        sync_directory(directory(journal))?;
    }
    Ok(removed)
}

/// Temporary checkpoint files of `journal` (`<journal>.ckpt<20 digits>.tmp`).
pub fn temporaries(journal: &Path) -> Result<Vec<PathBuf>> {
    let prefix = prefix(journal)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory(journal)).map_err(err)? {
        let entry = entry.map_err(err)?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if named_sequence(&file, &prefix, ".tmp").is_some()
            && entry.file_type().map_err(err)?.is_file()
        {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Quarantined checkpoints of `journal` and their sizes.
pub fn quarantined(journal: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let prefix = prefix(journal)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory(journal)).map_err(err)? {
        let entry = entry.map_err(err)?;
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some((checkpoint, _)) = file.split_once(".rejected") else {
            continue;
        };
        if named_sequence(checkpoint, &prefix, "").is_some() {
            found.push((entry.path(), entry.metadata().map_err(err)?.len()));
        }
    }
    found.sort();
    Ok(found)
}

/// Bytes the checkpoints of `journal` hold on disk beside it: every
/// checkpoint and quarantined checkpoint, plus the newest one's size again
/// for the temporary file of the next write. Counted against the journal's
/// byte budget (`Journal::set_companion_bytes`).
pub fn companion_bytes(journal: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut newest = None;
    for (_, path) in list(journal)? {
        let bytes = std::fs::metadata(&path).map_err(err)?.len();
        newest.get_or_insert(bytes);
        total = total.saturating_add(bytes);
    }
    for (_, bytes) in quarantined(journal)? {
        total = total.saturating_add(bytes);
    }
    Ok(total.saturating_add(newest.unwrap_or(0)))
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
