//! Durable own-order learning evidence, independent of the rolling debug log.
//! Evidence is the truth; its pending index is a checksummed checkpoint with
//! an exact file watermark. Recovery scans only the current bounded segment
//! and subsequent segments. I/O failures never silently reset pending labels.
use crate::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
pub const MAXIMUM_FILE_BYTES: u64 = 64 << 20;
pub const MAXIMUM_TOTAL_BYTES: u64 = 16 << 30;
const MAXIMUM_INDEX_BYTES: u64 = 64 << 20;
const MAXIMUM_PENDING_TRADES: usize = 65_536;
const MAXIMUM_FILES: usize = 65_536;
const INDEX_FILE: &str = "pending_index.json";
// Atomic replacement reserves space for both old and new indexes.
const MAXIMUM_EVIDENCE_BYTES: u64 = MAXIMUM_TOTAL_BYTES - 2 * MAXIMUM_INDEX_BYTES;
/// The archive remains readable after retiring the Prepared forecast. These
/// historical records are never interpreted as post-Attempt evidence.
pub(crate) fn is_archived_prepared_forecast(record: &serde_json::Value) -> bool {
    matches!(
        record["kind"].as_str(),
        Some("selected_action_prediction_frozen" | "selected_action_prediction_unavailable")
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreWatermark {
    pub sequence: u64,
    pub chain_hash: String,
}
impl CoreWatermark {
    fn validate(&self) -> Result<()> {
        if self.sequence == 0
            || self.chain_hash.len() != 64
            || !self.chain_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid learning Core WAL watermark".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CoreBatch {
    kind: String,
    schema: u32,
    #[serde(deserialize_with = "present_option")]
    from: Option<CoreWatermark>,
    through: CoreWatermark,
    records: Vec<serde_json::Value>,
    sha256: String,
}
impl CoreBatch {
    fn checksum(&self) -> Result<String> {
        Ok(digest(
            &serde_json::to_vec(&(&self.from, &self.through, &self.records))
                .map_err(|e| e.to_string())?,
        ))
    }
    fn validate(&self) -> Result<()> {
        if self.sha256 != self.checksum()? {
            return Err("learning Core batch checksum mismatch".into());
        }
        self.validate_shape()
    }
    /// Everything `validate` checks except the checksum: for a batch whose
    /// checksum this process has just computed from the same fields.
    fn validate_shape(&self) -> Result<()> {
        self.through.validate()?;
        if let Some(from) = &self.from {
            from.validate()?;
            if self.through.sequence < from.sequence
                || (self.through.sequence == from.sequence
                    && (self.through != *from || !self.records.is_empty()))
            {
                return Err(
                    "learning Core batch regresses or changes an unchanged WAL head".into(),
                );
            }
        }
        if self.kind != "core_batch"
            || self.schema != 1
            || self.records.iter().any(|r| {
                !matches!(
                    r["kind"].as_str(),
                    Some(
                        "decision"
                            | "assessment"
                            | "command"
                            | "order"
                            | "cash"
                            | "fill"
                            | "fill_fee"
                            | "markout"
                            | "markout_unavailable"
                            | "learning_gap"
                            | "prediction_model"
                            | "prediction_frozen"
                            | "prediction_scored"
                            | "prediction_unscored"
                            | "prediction_invalidated"
                    )
                ) && !is_archived_prepared_forecast(r)
            })
        {
            return Err("invalid learning Core batch checksum or schema".into());
        }
        let mut previous = self.from.as_ref().map_or(0, |head| head.sequence);
        for record in &self.records {
            if record["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("prediction_"))
                || is_archived_prepared_forecast(record)
            {
                // The canonical WAL sequence of the record's event, not the
                // Core state sequence in `seq` (several steps per WAL record).
                let seq = record["wal_seq"]
                    .as_u64()
                    .ok_or("prediction record lacks its canonical WAL sequence")?;
                if seq == 0
                    || seq > self.through.sequence
                    || seq < previous
                    || self.from.as_ref().is_some_and(|head| seq <= head.sequence)
                {
                    return Err("prediction record lies outside its committed Core interval".into());
                }
                previous = seq;
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PendingIndex {
    pub trades: BTreeMap<u64, PendingTrade>,
    #[serde(deserialize_with = "present_option")]
    cursor: Option<Cursor>,
    #[serde(deserialize_with = "present_option")]
    core_watermark: Option<CoreWatermark>,
    #[serde(deserialize_with = "present_option")]
    last_batch_sha256: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingTrade {
    pub order_id: u64,
    pub side: i64,
    pub price: i64,
    pub filled_ns: u64,
    pub remaining: Vec<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    file: String,
    bytes: u64,
    prefix_sha256: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    schema: u32,
    index: PendingIndex,
    sha256: String,
}
fn present_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn number(record: &serde_json::Value, name: &str) -> Result<u64> {
    record[name]
        .as_u64()
        .ok_or_else(|| format!("learning record missing or invalid {name}"))
}
impl PendingIndex {
    fn load(directory: &Path) -> Result<Option<Self>> {
        let path = directory.join(INDEX_FILE);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if file.metadata().map_err(|e| e.to_string())?.len() > MAXIMUM_INDEX_BYTES {
            return Err("learning pending index exceeds capacity".into());
        }
        let c: Checkpoint = serde_json::from_reader(file).map_err(|e| {
            format!(
                "{}: unsupported or invalid learning checkpoint: {e}",
                path.display()
            )
        })?;
        if c.schema != 2
            || digest(&serde_json::to_vec(&c.index).map_err(|e| e.to_string())?) != c.sha256
        {
            return Err("unsupported learning index schema or checksum mismatch".into());
        }
        c.index.validate()?;
        Ok(Some(c.index))
    }
    fn validate(&self) -> Result<()> {
        if let Some(watermark) = &self.core_watermark {
            watermark.validate()?;
            if self
                .last_batch_sha256
                .as_ref()
                .is_none_or(|h| h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err("learning index lacks a valid Core batch identity".into());
            }
        }
        if self.core_watermark.is_none()
            && (self.cursor.is_some()
                || self.last_batch_sha256.is_some()
                || !self.trades.is_empty())
        {
            return Err("learning index lacks canonical Core coverage".into());
        }
        if self.trades.len() > MAXIMUM_PENDING_TRADES {
            return Err("learning pending-trade capacity exceeded".into());
        }
        for t in self.trades.values() {
            if !matches!(t.side, -1 | 1)
                || t.price <= 0
                || t.remaining.is_empty()
                || t.remaining.windows(2).any(|w| w[0] >= w[1])
                || t.remaining
                    .iter()
                    .any(|h| !mm_core::learning::MARKOUT_HORIZONS_S.contains(h))
            {
                return Err("invalid pending learning trade".into());
            }
        }
        Ok(())
    }
    fn save(&self, directory: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(&Checkpoint {
            schema: 2,
            index: self.clone(),
            sha256: digest(&serde_json::to_vec(self).map_err(|e| e.to_string())?),
        })
        .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAXIMUM_INDEX_BYTES {
            return Err("learning index exceeds byte capacity".into());
        }
        let tmp = directory.join("pending_index.json.tmp");
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, directory.join(INDEX_FILE)).map_err(|e| e.to_string())?;
        File::open(directory)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())
    }
    fn apply(&mut self, record: &serde_json::Value) -> Result<()> {
        let batch: CoreBatch = serde_json::from_value(record.clone()).map_err(|e| {
            format!("unsupported learning evidence; canonical Core batch required: {e}")
        })?;
        batch.validate()?;
        self.apply_batch(&batch)
    }
    /// Apply a batch already validated (or built and checksummed here).
    fn apply_batch(&mut self, batch: &CoreBatch) -> Result<()> {
        if self.core_watermark.as_ref() == Some(&batch.through)
            && self.last_batch_sha256.as_ref() == Some(&batch.sha256)
        {
            return Ok(());
        }
        if batch.from != self.core_watermark {
            return Err("learning Core batch does not extend its durable watermark".into());
        }
        self.core_watermark = Some(batch.through.clone());
        self.last_batch_sha256 = Some(batch.sha256.clone());
        for record in &batch.records {
            self.apply_record(record)?;
        }
        Ok(())
    }
    fn apply_record(&mut self, record: &serde_json::Value) -> Result<()> {
        match record["kind"].as_str() {
            Some("fill") => {
                let trade = &record["trade"];
                let id = number(trade, "id")?;
                let incoming = PendingTrade {
                    order_id: number(record, "order_id")?,
                    side: trade["side"].as_i64().ok_or("learning fill side missing")?,
                    price: trade["price"]
                        .as_i64()
                        .ok_or("learning fill price missing")?,
                    filled_ns: number(record, "receive_ns")?,
                    remaining: mm_core::learning::MARKOUT_HORIZONS_S.to_vec(),
                };
                if !matches!(incoming.side, -1 | 1) || incoming.price <= 0 {
                    return Err("invalid learning fill side or price".into());
                }
                if let Some(previous) = self.trades.get(&id) {
                    if previous.order_id != incoming.order_id
                        || previous.side != incoming.side
                        || previous.price != incoming.price
                    {
                        return Err("conflicting learning fill identity".into());
                    }
                    return Ok(()); // Repeated confirmations do not restart maturity.
                }
                if self.trades.len() >= MAXIMUM_PENDING_TRADES {
                    return Err("learning pending-trade capacity exceeded".into());
                }
                self.trades.insert(id, incoming);
            }
            Some("markout") | Some("markout_unavailable") => {
                let id = number(record, "trade_id")?;
                let horizon = number(record, "horizon_s")?;
                if !mm_core::learning::MARKOUT_HORIZONS_S.contains(&horizon) {
                    return Err("invalid learning markout horizon".into());
                }
                if let Some(trade) = self.trades.get_mut(&id) {
                    trade.remaining.retain(|h| *h != horizon);
                    if trade.remaining.is_empty() {
                        self.trades.remove(&id);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn pending(&self) -> Vec<mm_core::learning::PendingMarkout> {
        self.trades
            .iter()
            .map(|(id, p)| mm_core::learning::PendingMarkout {
                order_id: p.order_id,
                trade_id: *id,
                side: p.side,
                price: p.price,
                filled_ns: p.filled_ns,
                remaining: p.remaining.clone(),
            })
            .collect()
    }
}
fn file_key(path: &Path) -> Result<(u64, u32)> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("invalid learning filename")?;
    let tail = name
        .strip_prefix("evidence-")
        .ok_or("unexpected learning evidence filename")?;
    let (start, part) = tail
        .rsplit_once('-')
        .ok_or("invalid learning evidence filename")?;
    Ok((
        start.parse().map_err(|_| "invalid learning start time")?,
        part.parse().map_err(|_| "invalid learning part")?,
    ))
}
pub(crate) fn files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "ndjson") {
            if !path.is_file() {
                return Err("learning evidence is not a regular file".into());
            }
            entries.push((file_key(&path)?, path));
            if entries.len() > MAXIMUM_FILES {
                return Err("learning evidence file capacity exceeded".into());
            }
        }
    }
    entries.sort_by_key(|(key, _)| *key);
    Ok(entries.into_iter().map(|(_, path)| path).collect())
}
fn recover(directory: &Path, paths: &[PathBuf]) -> Result<PendingIndex> {
    let mut index = PendingIndex::load(directory)?.unwrap_or_default();
    let checkpoint = index.cursor.clone();
    let start = match &checkpoint {
        Some(c) => paths
            .iter()
            .position(|p| p.file_name().and_then(|s| s.to_str()) == Some(c.file.as_str()))
            .ok_or("learning index references missing evidence")?,
        None => 0,
    };
    for (i, path) in paths.iter().enumerate().skip(start) {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        if len > MAXIMUM_FILE_BYTES {
            return Err("learning evidence segment exceeds capacity".into());
        }
        let mut hash = Sha256::new();
        let mut offset = 0;
        if i == start
            && let Some(c) = &checkpoint
        {
            if c.bytes > len {
                return Err("learning evidence shorter than committed index".into());
            }
            let mut prefix = std::io::Read::by_ref(&mut file).take(c.bytes);
            let mut buffer = [0u8; 8192];
            loop {
                let n = prefix.read(&mut buffer).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if format!("{:x}", hash.clone().finalize()) != c.prefix_sha256 {
                return Err("learning evidence/index checksum mismatch".into());
            }
            offset = c.bytes;
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                return Err(format!(
                    "{}: torn learning evidence tail; preserve and reconcile from Core WAL",
                    path.display()
                ));
            }
            let record = serde_json::from_slice(&line)
                .map_err(|e| format!("{}: invalid learning evidence: {e}", path.display()))?;
            index.apply(&record)?;
            hash.update(&line);
            offset += n as u64;
        }
        if offset == 0 {
            // rotate() can create a segment before its first batch is written.
            // An empty file advances neither the cursor nor Core coverage.
            continue;
        }
        index.cursor = Some(Cursor {
            file: path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("invalid learning filename")?
                .into(),
            bytes: offset,
            prefix_sha256: format!("{:x}", hash.finalize()),
        });
    }
    index.validate()?;
    Ok(index)
}
#[cfg(any(feature = "offline-tools", test))]
/// Validate complete batch lineage while exposing its semantic records to
/// read-only reports. A repeated identical batch contributes no second copy.
#[derive(Default)]
pub(crate) struct BatchReader {
    watermark: Option<CoreWatermark>,
    last_sha256: Option<String>,
}
#[cfg(any(feature = "offline-tools", test))]
impl BatchReader {
    pub(crate) fn records(&mut self, record: serde_json::Value) -> Result<Vec<serde_json::Value>> {
        let batch: CoreBatch = serde_json::from_value(record).map_err(|e| e.to_string())?;
        batch.validate()?;
        if self.watermark.as_ref() == Some(&batch.through)
            && self.last_sha256.as_ref() == Some(&batch.sha256)
        {
            return Ok(Vec::new());
        }
        if self.watermark != batch.from {
            return Err("learning report Core batch lineage is unverified".into());
        }
        self.watermark = Some(batch.through);
        self.last_sha256 = Some(batch.sha256);
        Ok(batch.records)
    }
}
#[cfg(any(feature = "offline-tools", test))]
/// Bounded, read-only traversal of the retained learning archive. Each file is
/// read only through its observed length; batch identity/lineage is checked
/// before any semantic record is exposed. No pending index is trusted as data.
pub(crate) struct RecordReader {
    paths: std::vec::IntoIter<PathBuf>,
    file_count: usize,
    current: Option<(PathBuf, BufReader<std::io::Take<File>>)>,
    records: std::vec::IntoIter<serde_json::Value>,
    batches: BatchReader,
    hash: Sha256,
    total_bytes: u64,
}
#[cfg(any(feature = "offline-tools", test))]
impl RecordReader {
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        let paths = files(directory)?;
        Ok(Self {
            file_count: paths.len(),
            paths: paths.into_iter(),
            current: None,
            records: Vec::new().into_iter(),
            batches: BatchReader::default(),
            hash: Sha256::new(),
            total_bytes: 0,
        })
    }
    pub(crate) fn file_count(&self) -> usize {
        self.file_count
    }
    pub(crate) fn watermark(&self) -> Option<&CoreWatermark> {
        self.batches.watermark.as_ref()
    }
    pub(crate) fn sha256(&self) -> String {
        format!("{:x}", self.hash.clone().finalize())
    }
    pub(crate) fn next_record(&mut self) -> Result<Option<serde_json::Value>> {
        loop {
            if let Some(record) = self.records.next() {
                return Ok(Some(record));
            }
            if self.current.is_none() {
                let Some(path) = self.paths.next() else {
                    return Ok(None);
                };
                let file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                let bytes = metadata.len();
                self.total_bytes = self
                    .total_bytes
                    .checked_add(bytes)
                    .ok_or("learning archive size overflow")?;
                if !metadata.is_file()
                    || bytes > MAXIMUM_FILE_BYTES
                    || self.total_bytes > MAXIMUM_TOTAL_BYTES
                {
                    return Err("learning archive file/type/byte capacity exceeded".into());
                }
                self.current = Some((path, BufReader::new(file.take(bytes))));
            }
            let (path, reader) = self.current.as_mut().unwrap();
            let mut line = Vec::new();
            if reader
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?
                == 0
            {
                // A concurrent truncation cannot turn missing committed bytes
                // into a clean end of the retained archive.
                if reader.get_ref().limit() != 0 {
                    return Err(format!(
                        "{}: learning archive shortened while reading",
                        path.display()
                    ));
                }
                self.current = None;
                continue;
            }
            if line.last() != Some(&b'\n') {
                return Err(format!("{}: torn learning evidence tail", path.display()));
            }
            let batch = serde_json::from_slice(&line)
                .map_err(|e| format!("{}: invalid learning evidence: {e}", path.display()))?;
            self.hash.update(&line);
            self.records = self.batches.records(batch)?.into_iter();
        }
    }
}
/// Read-only recovery; old monotonic clocks do not establish restart continuity.
pub fn pending_markouts(directory: &Path) -> Result<Vec<mm_core::learning::PendingMarkout>> {
    match std::fs::metadata(directory) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", directory.display())),
    }
    Ok(recover(directory, &files(directory)?)?.pending())
}
pub struct Store {
    directory: PathBuf,
    started_ns: u64,
    part: u32,
    file: Option<File>,
    file_name: String,
    file_bytes: u64,
    file_hash: Sha256,
    file_count: usize,
    total_bytes: u64,
    pub dropped: u64,
    failed: Option<String>,
    pending: PendingIndex,
}
impl Store {
    pub fn open(directory: PathBuf, started_ns: u64) -> Result<Self> {
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let paths = files(&directory)?;
        let mut total_bytes = 0u64;
        let mut part = 0;
        for path in &paths {
            total_bytes = total_bytes
                .checked_add(std::fs::metadata(path).map_err(|e| e.to_string())?.len())
                .ok_or("learning size overflow")?;
            let (start, file_part) = file_key(path)?;
            if start > started_ns {
                return Err("learning store start precedes persisted evidence".into());
            }
            if start == started_ns {
                part = part.max(file_part);
            }
        }
        if total_bytes > MAXIMUM_EVIDENCE_BYTES {
            return Err("learning evidence capacity exceeded".into());
        }
        let pending = recover(&directory, &paths)?;
        pending.save(&directory)?;
        Ok(Self {
            directory,
            started_ns,
            part,
            file: None,
            file_name: String::new(),
            file_bytes: 0,
            file_hash: Sha256::new(),
            file_count: paths.len(),
            total_bytes,
            dropped: 0,
            failed: None,
            pending,
        })
    }
    fn rotate(&mut self) -> Result<()> {
        if self.file_count >= MAXIMUM_FILES {
            return Err("learning evidence file capacity exceeded".into());
        }
        if let Some(file) = &self.file {
            file.sync_data().map_err(|e| e.to_string())?;
        }
        self.part = self.part.checked_add(1).ok_or("learning part overflow")?;
        self.file_name = format!("evidence-{}-{:04}.ndjson", self.started_ns, self.part);
        let path = self.directory.join(&self.file_name);
        let mut options = OpenOptions::new();
        options.create_new(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        self.file = Some(
            options
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        );
        self.file_bytes = 0;
        self.file_hash = Sha256::new();
        self.file_count += 1;
        Ok(())
    }
    /// Every record commits or failure latches; callers must stop new risk on
    /// Err. A failed partial batch cannot safely be retried in this process.
    /// `typed` is the batch `records[0]` was serialized from, built and
    /// checksummed by the caller: the index applies it directly instead of
    /// parsing and re-hashing its own serialization.
    fn append_typed(
        &mut self,
        records: &[serde_json::Value],
        typed: Option<&CoreBatch>,
    ) -> Result<usize> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        if records.is_empty() {
            return Ok(0);
        }
        match self.append_inner(records, typed) {
            Ok(n) => Ok(n),
            Err(reason) => {
                self.dropped = self.dropped.saturating_add(records.len() as u64);
                self.failed = Some(reason.clone());
                Err(reason)
            }
        }
    }
    fn append_inner(
        &mut self,
        records: &[serde_json::Value],
        typed: Option<&CoreBatch>,
    ) -> Result<usize> {
        let mut pending = self.pending.clone();
        for record in records {
            let mut line = serde_json::to_vec(record).map_err(|e| e.to_string())?;
            line.push(b'\n');
            let n = line.len() as u64;
            if n > MAXIMUM_FILE_BYTES
                || self
                    .total_bytes
                    .checked_add(n)
                    .is_none_or(|v| v > MAXIMUM_EVIDENCE_BYTES)
            {
                return Err("learning evidence byte capacity exceeded".into());
            }
            match typed {
                Some(batch) => pending.apply_batch(batch)?,
                None => pending.apply(record)?,
            }
            if self.file.is_none() || self.file_bytes + n > MAXIMUM_FILE_BYTES {
                self.rotate()?;
            }
            self.file
                .as_mut()
                .ok_or("learning store not open")?
                .write_all(&line)
                .map_err(|e| e.to_string())?;
            self.file_hash.update(&line);
            self.file_bytes += n;
            self.total_bytes += n;
        }
        self.file
            .as_ref()
            .ok_or("learning store not open")?
            .sync_data()
            .map_err(|e| e.to_string())?;
        pending.cursor = Some(Cursor {
            file: self.file_name.clone(),
            bytes: self.file_bytes,
            prefix_sha256: format!("{:x}", self.file_hash.clone().finalize()),
        });
        pending.save(&self.directory)?;
        self.pending = pending;
        Ok(records.len())
    }
    /// Core WAL coverage is established only by fsynced complete batches,
    /// including batches for intervals that produced no learning records.
    pub fn durable_watermark(&self) -> Option<CoreWatermark> {
        self.pending.core_watermark.clone()
    }
    pub fn append_through(
        &mut self,
        records: &[serde_json::Value],
        from: Option<&CoreWatermark>,
        through: &CoreWatermark,
    ) -> Result<usize> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        if records.iter().any(is_archived_prepared_forecast) {
            return Err("retired Prepared forecasts are read-only historical records".into());
        }
        let mut batch = CoreBatch {
            kind: "core_batch".into(),
            schema: 1,
            from: from.cloned(),
            through: through.clone(),
            records: records.to_vec(),
            sha256: String::new(),
        };
        batch.sha256 = batch.checksum()?;
        batch.validate_shape()?;
        if self.pending.core_watermark.as_ref() == Some(through)
            && self.pending.last_batch_sha256.as_ref() == Some(&batch.sha256)
        {
            return Ok(0);
        }
        if self.pending.core_watermark.as_ref() != from {
            return Err("learning batch starts at a different durable Core watermark".into());
        }
        let value = serde_json::to_value(&batch).map_err(|e| e.to_string())?;
        self.append_typed(&[value], Some(&batch))?;
        Ok(records.len())
    }
    pub fn pending(&self) -> Vec<mm_core::learning::PendingMarkout> {
        self.pending.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fill(id: u64) -> serde_json::Value {
        json!({"kind":"fill","receive_ns":10,"order_id":7,"trade":{"symbol":"BTCUSDC","id":id,"side":1,"price":100,"quantity":1,"fee":null,"fee_residual":0}})
    }
    fn watermark(sequence: u64) -> CoreWatermark {
        CoreWatermark {
            sequence,
            chain_hash: format!("{sequence:064x}"),
        }
    }
    fn append(store: &mut Store, records: &[serde_json::Value]) -> Result<usize> {
        let from = store.durable_watermark();
        let next = watermark(from.as_ref().map_or(1, |w| w.sequence + 1));
        store.append_through(records, from.as_ref(), &next)
    }
    fn restart(store: &mut Store) {
        // The same explicit unavailable labels emitted by canonical Restart;
        // they are covered by a NEW Core WAL boundary, never a raw side path.
        let records: Vec<_> = store
            .pending()
            .into_iter()
            .flat_map(|p| {
                p.remaining.into_iter().map(move |h| {
                    json!({
                        "kind":"markout_unavailable", "order_id":p.order_id,
                        "trade_id":p.trade_id,"horizon_s":h,"filled_ns":p.filled_ns,
                        "reason":"restart_without_certified_physical_time_and_market_continuity"
                    })
                })
            })
            .collect();
        append(store, &records).unwrap();
    }
    #[test]
    fn prediction_records_must_be_inside_their_committed_core_interval() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 1).unwrap();
        let record = json!({"kind":"prediction_unscored","seq":2,"wal_seq":2,"reason":"no_prior"});
        assert!(
            store
                .append_through(&[record], None, &watermark(1))
                .is_err()
        );
    }
    #[test]
    fn core_batch_watermarks_cover_empty_intervals_and_retry_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 1).unwrap();
        let first = watermark(1);
        let next = watermark(8);
        assert_eq!(store.append_through(&[], None, &first).unwrap(), 0);
        let records = [fill(1), fill(2)];
        assert_eq!(
            store.append_through(&records, Some(&first), &next).unwrap(),
            2
        );
        let bytes = store.total_bytes;
        assert_eq!(
            store.append_through(&records, Some(&first), &next).unwrap(),
            0
        );
        assert_eq!(store.total_bytes, bytes);
        assert!(
            store
                .append_through(&[fill(3)], Some(&first), &next)
                .is_err()
        );
        assert!(
            store
                .append_through(&[], Some(&first), &watermark(9))
                .is_err()
        );
        restart(&mut store);
        drop(store);
        let store = Store::open(dir.path().into(), 2).unwrap();
        assert_eq!(store.durable_watermark(), Some(watermark(9)));
        assert!(store.pending().is_empty());
    }
    #[test]
    fn current_batches_recover_a_lagged_index_but_old_formats_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 1).unwrap();
        let old = std::fs::read(dir.path().join(INDEX_FILE)).unwrap();
        append(&mut store, &[fill(1)]).unwrap();
        drop(store);
        std::fs::write(dir.path().join(INDEX_FILE), old).unwrap();
        let store = Store::open(dir.path().into(), 2).unwrap();
        assert_eq!(store.durable_watermark(), Some(watermark(1)));
        assert_eq!(store.pending().len(), 1);
        drop(store);
        let current: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(INDEX_FILE)).unwrap()).unwrap();
        let mut unsupported = current.clone();
        unsupported["schema"] = json!(1);
        std::fs::write(
            dir.path().join(INDEX_FILE),
            serde_json::to_vec(&unsupported).unwrap(),
        )
        .unwrap();
        assert!(Store::open(dir.path().into(), 3).is_err());
        let mut unsupported = current;
        unsupported["index"]
            .as_object_mut()
            .unwrap()
            .remove("core_watermark");
        std::fs::write(
            dir.path().join(INDEX_FILE),
            serde_json::to_vec(&unsupported).unwrap(),
        )
        .unwrap();
        assert!(Store::open(dir.path().into(), 3).is_err());
        std::fs::write(dir.path().join(INDEX_FILE), b"{\"trades\":{}}").unwrap();
        assert!(Store::open(dir.path().into(), 3).is_err());

        let raw = tempfile::tempdir().unwrap();
        std::fs::write(
            raw.path().join("evidence-1-0001.ndjson"),
            format!("{}\n", fill(1)),
        )
        .unwrap();
        assert!(Store::open(raw.path().into(), 1).is_err());
        assert!(BatchReader::default().records(fill(1)).is_err());
    }
    #[test]
    fn stale_index_recovery_preserves_canonical_restart_unavailability() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 9).unwrap();
        append(&mut store, &[fill(1)]).unwrap();
        let stale = std::fs::read(dir.path().join(INDEX_FILE)).unwrap();
        append(&mut store, &[fill(2)]).unwrap();
        std::fs::write(dir.path().join(INDEX_FILE), stale).unwrap();
        drop(store);
        let mut store = Store::open(dir.path().into(), 10).unwrap();
        assert_eq!(store.pending().len(), 2);
        restart(&mut store);
        assert!(store.pending().is_empty());
        drop(store);
        assert!(
            Store::open(dir.path().into(), 11)
                .unwrap()
                .pending()
                .is_empty()
        );
    }
    #[test]
    fn corrupt_index_and_torn_evidence_are_errors_not_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 1).unwrap();
        append(&mut store, &[fill(1)]).unwrap();
        drop(store);
        std::fs::write(dir.path().join(INDEX_FILE), b"{").unwrap();
        assert!(Store::open(dir.path().into(), 2).is_err());
        std::fs::remove_file(dir.path().join(INDEX_FILE)).unwrap();
        OpenOptions::new()
            .append(true)
            .open(dir.path().join("evidence-1-0001.ndjson"))
            .unwrap()
            .write_all(b"{")
            .unwrap();
        assert!(Store::open(dir.path().into(), 2).is_err());
    }
    #[test]
    fn missing_index_rebuilds_current_file_order_and_capacity_failure_latches() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().into(), 9).unwrap();
        append(&mut store, &[fill(1)]).unwrap();
        drop(store);
        let mut store = Store::open(dir.path().into(), 10).unwrap();
        append(
            &mut store,
            &[json!({"kind":"markout","trade_id":1,"horizon_s":1})],
        )
        .unwrap();
        drop(store);
        std::fs::remove_file(dir.path().join(INDEX_FILE)).unwrap();
        let mut store = Store::open(dir.path().into(), 11).unwrap();
        assert_eq!(store.pending()[0].remaining, vec![10, 60, 300]);
        store.total_bytes = MAXIMUM_EVIDENCE_BYTES;
        assert!(append(&mut store, &[fill(2)]).is_err());
        assert!(append(&mut store, &[]).is_err());
        assert_eq!(store.pending().len(), 1);
    }
}
