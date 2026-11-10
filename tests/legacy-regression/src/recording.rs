//! Bounded append worker. Backpressure is a visible failure, never silent frame loss.
use crate::journal::Journal;
use binance_protocol::Result;
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
};
struct QueuedRecord {
    value: Value,
    bytes: usize,
    used: Arc<AtomicUsize>,
}
impl Drop for QueuedRecord {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
enum Write {
    Record(QueuedRecord),
    Finish,
}
pub struct Recorder {
    tx: Option<SyncSender<Write>>,
    errors: Receiver<String>,
    worker: Option<JoinHandle<Result<()>>>,
    durable: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicUsize>,
    byte_budget: usize,
    max_record: usize,
}
impl Recorder {
    pub fn create(path: &Path, capacity: usize, max_record: usize) -> Result<Self> {
        let budget = capacity
            .checked_mul(max_record)
            .ok_or("recorder byte capacity overflow")?;
        Self::create_with_byte_budget(path, capacity, max_record, budget)
    }
    pub fn create_with_byte_budget(
        path: &Path,
        capacity: usize,
        max_record: usize,
        byte_budget: usize,
    ) -> Result<Self> {
        if capacity == 0 || byte_budget == 0 {
            return Err("zero recorder capacity".into());
        }
        let mut journal = Journal::create(path, max_record)?;
        let (tx, rx) = mpsc::sync_channel(capacity);
        let (etx, errors) = mpsc::channel();
        let durable = Arc::new(AtomicU64::new(0));
        let cursor = durable.clone();
        let worker = std::thread::spawn(move || {
            while let Ok(msg) = rx.recv() {
                match msg {
                    Write::Record(v) => match journal.append(&v.value) {
                        Ok(seq) => cursor.store(seq, Ordering::Release),
                        Err(e) => {
                            let _ = etx.send(e.clone());
                            return Err(e);
                        }
                    },
                    Write::Finish => return Ok(()),
                }
            }
            Err("record channel ended without finish".into())
        });
        Ok(Self {
            tx: Some(tx),
            errors,
            worker: Some(worker),
            durable,
            queued_bytes: Arc::new(AtomicUsize::new(0)),
            byte_budget,
            max_record,
        })
    }
    pub fn append(&self, value: Value) -> Result<()> {
        if let Ok(e) = self.errors.try_recv() {
            return Err(e);
        }
        let bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
        if bytes > self.max_record {
            return Err("record exceeds recorder record bound".into());
        }
        // Explicit CAS keeps the same all-or-nothing byte reservation on both
        // MSRV and newer stable versions, where fetch_update was deprecated.
        let mut used = self.queued_bytes.load(Ordering::Acquire);
        loop {
            let next = used
                .checked_add(bytes)
                .filter(|next| *next <= self.byte_budget)
                .ok_or("recorder serialized-byte budget exhausted")?;
            match self.queued_bytes.compare_exchange_weak(
                used,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => used = actual,
            }
        }
        self.tx
            .as_ref()
            .ok_or("recorder closed")?
            .try_send(Write::Record(QueuedRecord {
                value,
                bytes,
                used: self.queued_bytes.clone(),
            }))
            .map_err(|_| "recorder backlog/disconnect: capture invalidated".into())
    }
    pub fn durable_sequence(&self) -> u64 {
        self.durable.load(Ordering::Acquire)
    }
    pub fn finish(mut self) -> Result<()> {
        self.tx
            .take()
            .ok_or("recorder closed")?
            .send(Write::Finish)
            .map_err(|_| "recorder failed")?;
        self.worker
            .take()
            .ok_or("recorder already finished")?
            .join()
            .map_err(|_| "recorder worker panicked")?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Close input before joining. Abnormal shutdown remains unsealed but no
        // detached worker is allowed to keep mutating a supposedly closed log.
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
