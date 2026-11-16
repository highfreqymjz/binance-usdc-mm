//! Durable own-order learning evidence (final design §9.2, §15.4): the
//! kernel's learning records (`mm_core::learning`) appended to
//! `<state dir>/learning/evidence-<start ns>.ndjson`, synced after every
//! turn that wrote any, rotated by size and never deleted here: this store
//! outlives the 60 s debug ring and the recovery WAL. At its total cap it
//! stops writing and reports it (no silent overwrite of evidence).
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
};
pub const MAXIMUM_FILE_BYTES: u64 = 64 << 20;
/// Index of fill trades whose markout horizons are not yet mature, written
/// beside the evidence files so a restart need not re-scan every history file
/// (final design §9.2, §9.9).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PendingIndex {
    pub trades: BTreeMap<u64, PendingTrade>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingTrade {
    pub order_id: u64,
    pub side: i64,
    pub price: i64,
    pub filled_ns: u64,
    pub remaining: Vec<u64>,
}
impl PendingIndex {
    const FILE_NAME: &'static str = "pending_index.json";
    fn load(directory: &std::path::Path) -> Result<Self> {
        let path = directory.join(Self::FILE_NAME);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("{}: invalid pending index: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
    fn save(&self, directory: &std::path::Path) -> Result<()> {
        let path = directory.join(Self::FILE_NAME);
        let tmp = path.with_extension("json.tmp");
        serde_json::to_writer(
            &std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?,
            self,
        )
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(())
    }
}
/// Fills in `directory` whose markout horizons had not all matured (their
/// markout records), so a restart keeps maturing them (final design §9.9).
pub fn pending_markouts(
    directory: &std::path::Path,
) -> Result<Vec<mm_core::learning::PendingMarkout>> {
    use std::collections::BTreeMap;
    let mut pending: BTreeMap<u64, mm_core::learning::PendingMarkout> = BTreeMap::new();
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("learning evidence directory: {e}")),
    };
    let mut files: Vec<_> = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        .collect();
    files.sort();
    for file in files {
        let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let r = serde_json::from_str::<serde_json::Value>(line)
                .map_err(|e| format!("{}: invalid learning evidence: {e}", file.display()))?;
            match r["kind"].as_str() {
                Some("fill") => {
                    let t = &r["trade"];
                    if let (Some(trade_id), Some(order_id)) =
                        (t["id"].as_u64(), r["order_id"].as_u64())
                    {
                        pending.insert(
                            trade_id,
                            mm_core::learning::PendingMarkout {
                                order_id,
                                trade_id,
                                side: t["side"].as_i64().unwrap_or(0),
                                price: t["price"].as_i64().unwrap_or(0),
                                filled_ns: r["receive_ns"].as_u64().unwrap_or(0),
                                remaining: mm_core::learning::MARKOUT_HORIZONS_S.to_vec(),
                            },
                        );
                    }
                }
                Some("markout") => {
                    if let (Some(trade_id), Some(h)) =
                        (r["trade_id"].as_u64(), r["horizon_s"].as_u64())
                        && let Some(p) = pending.get_mut(&trade_id)
                    {
                        p.remaining.retain(|x| *x != h);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(pending
        .into_values()
        .filter(|p| !p.remaining.is_empty())
        .collect())
}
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
    /// Pending markout index: fills whose horizons are not yet mature, so a
    /// restart need not re-scan every history file.
    pending: PendingIndex,
}
impl Store {
    pub fn open(directory: PathBuf, started_ns: u64) -> Result<Self> {
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let total_bytes = std::fs::read_dir(&directory)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok()?.metadata().ok())
            .map(|m| m.len())
            .sum();
        let pending = PendingIndex::load(&directory).unwrap_or_default();
        Ok(Self {
            directory,
            started_ns,
            part: 0,
            file: None,
            file_bytes: 0,
            total_bytes,
            dropped: 0,
            pending,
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
            // Update the pending markout index from each fill/markout record
            // so restarts avoid re-scanning all history files (§9.9).
            match record.get("kind").and_then(|k| k.as_str()) {
                Some("fill") => {
                    if let (Some(trade_id), Some(order_id)) = (
                        record
                            .get("trade")
                            .and_then(|t| t.get("id").and_then(|i| i.as_u64())),
                        record.get("order_id").and_then(|i| i.as_u64()),
                    ) {
                        self.pending.trades.insert(
                            trade_id,
                            PendingTrade {
                                order_id,
                                side: record
                                    .get("trade")
                                    .and_then(|t| t.get("side"))
                                    .and_then(|s| s.as_i64())
                                    .unwrap_or(0),
                                price: record
                                    .get("trade")
                                    .and_then(|t| t.get("price"))
                                    .and_then(|p| p.as_i64())
                                    .unwrap_or(0),
                                filled_ns: record
                                    .get("receive_ns")
                                    .and_then(|n| n.as_u64())
                                    .unwrap_or(0),
                                remaining: mm_core::learning::MARKOUT_HORIZONS_S.to_vec(),
                            },
                        );
                    }
                }
                Some("markout") => {
                    if let (Some(trade_id), Some(h)) = (
                        record.get("trade_id").and_then(|i| i.as_u64()),
                        record.get("horizon_s").and_then(|h| h.as_u64()),
                    ) {
                        if let Some(p) = self.pending.trades.get_mut(&trade_id) {
                            p.remaining.retain(|x| *x != h);
                        }
                    }
                }
                _ => {}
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
        // Persist the pending index whenever any fill/markout changed it.
        if written > 0 {
            self.pending.save(&self.directory)?;
        }
        Ok(written)
    }

    /// Pending markouts learned from durable evidence: fills whose horizons
    /// have not all matured, for restart-time markout recovery (§9.9).
    pub fn pending(&self) -> Vec<mm_core::learning::PendingMarkout> {
        self.pending
            .trades
            .iter()
            .filter(|(_, p)| !p.remaining.is_empty())
            .map(|(trade_id, p)| mm_core::learning::PendingMarkout {
                order_id: p.order_id,
                trade_id: *trade_id,
                side: p.side,
                price: p.price,
                filled_ns: p.filled_ns,
                remaining: p.remaining.clone(),
            })
            .collect()
    }
}
