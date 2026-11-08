//! Bounded append worker. Backpressure is a visible failure, never silent frame loss.
use crate::journal::Journal;
use binance_protocol::Result;
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
};
enum Write {
    Record(Value),
    Finish,
}
pub struct Recorder {
    tx: SyncSender<Write>,
    errors: Receiver<String>,
    worker: Option<JoinHandle<Result<()>>>,
    durable: Arc<AtomicU64>,
}
impl Recorder {
    pub fn create(path: &Path, capacity: usize, max_record: usize) -> Result<Self> {
        if capacity == 0 {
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
                    Write::Record(v) => match journal.append(&v) {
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
            tx,
            errors,
            worker: Some(worker),
            durable,
        })
    }
    pub fn append(&self, value: Value) -> Result<()> {
        if let Ok(e) = self.errors.try_recv() {
            return Err(e);
        }
        self.tx
            .try_send(Write::Record(value))
            .map_err(|_| "recorder backlog/disconnect: capture invalidated".into())
    }
    pub fn durable_sequence(&self) -> u64 {
        self.durable.load(Ordering::Acquire)
    }
    pub fn finish(mut self) -> Result<()> {
        self.tx.send(Write::Finish).map_err(|_| "recorder failed")?;
        self.worker
            .take()
            .ok_or("recorder already finished")?
            .join()
            .map_err(|_| "recorder worker panicked")?
    }
}
