//! A single public subscription, without service authority or private routes.
use super::*;
use crate::{
    broker::{Broker, Message, Ticket},
    stream::{self, Body, Record},
};
use mm_core::service::Kind;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

pub(super) struct Source {
    pub rx: mpsc::Receiver<(Record, u64, u64)>,
    pub queued: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<Result<()>>>,
    pub duration: Duration,
}
impl Source {
    pub fn finish(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| "public reader panicked")??;
        }
        Ok(())
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

// The research process owns no service account. Its complete network plan
// is one connection per public route followed by one public snapshot.
fn accepts(left: usize, kind: Kind) -> bool {
    matches!((left, kind), (0, Kind::PublicRead) | (1.., Kind::WsConnect))
}

pub(super) fn open(
    c: &ConfigFile,
    e: &Engine,
    path: &Path,
    origin: Instant,
    base_ns: u64,
    limit: usize,
) -> Result<Option<Source>> {
    let Some(seconds) = std::env::var_os("MM_PUBLIC_SECONDS") else {
        return Ok(None);
    };
    let duration = Duration::from_secs(
        seconds
            .to_str()
            .and_then(|x| x.parse().ok())
            .filter(|x| *x > 0)
            .ok_or("invalid public observation duration")?,
    );
    let mut left = c
        .binding
        .venue
        .public_websocket_routes(&c.binding.contract.identity.instrument)?
        .len();
    let timeout = Duration::from_millis(c.timeout_ms);
    let (tx, requests) = mpsc::sync_channel(1);
    let (done, completed) = mpsc::channel();
    let broker = Broker::new(tx, done, timeout, &e.state().requests)?;
    let stop = Arc::new(AtomicBool::new(false));
    let options = stream::Options {
        binding: Arc::new(c.binding.clone()),
        broker,
        gate: Arc::new(AtomicBool::new(true)),
        timeout_ms: c.timeout_ms,
        maximum_bytes: limit,
        private: false,
        origin,
        base_ns,
        restart: Default::default(),
        overload: Default::default(),
        declared: Default::default(),
        stop: stop.clone(),
        tuning: c.stream_tuning(),
        inflight: Default::default(),
        ping_now: None,
    };
    let mut wire = std::io::BufWriter::new(
        std::fs::File::create_new(path.join("native.tsv")).map_err(|e| e.to_string())?,
    );
    let (send, rx) = mpsc::channel();
    let queued = Arc::new(AtomicU64::new(0));
    let bytes = queued.clone();
    let worker = std::thread::spawn(move || {
        let permissions = std::thread::spawn(move || {
            let mut id = 0;
            while let Ok(Message::Authorize { kind, reply }) = requests.recv() {
                if !accepts(left, kind) {
                    break;
                }
                id += 1;
                if reply
                    .send(Ok(Ticket {
                        id,
                        expires: Instant::now() + timeout,
                    }))
                    .is_err()
                {
                    break;
                }
                if left == 0 {
                    break;
                }
                left -= 1;
            }
            completed.into_iter().count()
        });
        let run = stream::run_observed(options, |record, raw| {
            match &record.body {
                Body::Public(_) => {}
                Body::Heartbeat { private: false, .. } => return Ok(()),
                Body::Ended { reason, .. } => return Err(reason.clone()),
                _ => return Err("non-public research frame".into()),
            }
            let decoded = base_ns + origin.elapsed().as_nanos() as u64;
            let charge = record.retained_bytes();
            if bytes
                .fetch_add(charge, Ordering::AcqRel)
                .saturating_add(charge)
                > limit as u64
            {
                return Err("public research ingress budget exhausted".into());
            }
            let at = record.receive_ns;
            let wall = record.wall_time_ns.ok_or("missing acquisition time")?;
            send.send((record, decoded, charge))
                .map_err(|_| "study closed")?;
            write!(wire, "{at}\t{wall}\t{decoded}\t").map_err(|e| e.to_string())?;
            wire.write_all(raw.ok_or("missing public packet")?)
                .and_then(|_| wire.write_all(b"\n"))
                .map_err(|e| e.to_string())
        });
        wire.flush().map_err(|e| e.to_string())?;
        permissions
            .join()
            .map_err(|_| "public route accounting failed")?;
        run
    });
    Ok(Some(Source {
        rx,
        stop,
        queued,
        worker: Some(worker),
        duration,
    }))
}

#[test]
fn one_public_snapshot_only_after_routes() {
    assert!(accepts(1, Kind::WsConnect));
    assert!(!accepts(1, Kind::PublicRead));
    assert!(accepts(0, Kind::PublicRead));
    assert!(!accepts(0, Kind::WsConnect));
    assert!(!accepts(1, Kind::WsCommandHandshake));
}
