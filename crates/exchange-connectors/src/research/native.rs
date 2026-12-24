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
    rx: mpsc::Receiver<(Record, u64, u64)>,
    queued: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<Result<()>>>,
    pub duration: Duration,
}
impl Source {
    fn taken(&self, (record, _, charge): (Record, u64, u64)) -> Record {
        self.queued.fetch_sub(charge, Ordering::AcqRel);
        record
    }
    /// The next record, waited for. None: the reader ended.
    pub fn recv(&self) -> Option<Record> {
        self.rx.recv().ok().map(|item| self.taken(item))
    }
    /// The next record if it is already queued, was received by `through`
    /// and is a quote inside the study period. Anything else is left in `held`.
    pub fn next_quote(&self, held: &mut Option<Record>, through: u64, period: Option<(u64, Duration)>) -> Option<Record> {
        if held.is_none() {
            *held = self.rx.try_recv().ok().map(|item| self.taken(item));
        }
        held.take_if(|record| record.is_quote() && record.receive_ns <= through
            && period.is_none_or(|(begin, duration)| Duration::from_nanos(record.receive_ns - begin) < duration))
    }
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

#[test]
fn a_run_takes_queued_quotes_and_holds_the_first_other_record() {
    let (send, rx) = mpsc::channel();
    let source = Source {
        rx, queued: Arc::new(AtomicU64::new(50)), stop: Arc::new(AtomicBool::new(false)), worker: None,
        duration: Duration::from_nanos(30),
    };
    let period = Some((10, source.duration));
    let mut held = None;
    let at = |record: Option<Record>| record.map(|record| record.receive_ns);
    assert_eq!(at(source.next_quote(&mut held, 100, period)), None);
    for (quote, receive_ns) in [(true, 20), (true, 25), (false, 30), (true, 35), (true, 40)] {
        send.send((Record::sample(quote, 1, receive_ns), receive_ns, 10)).unwrap();
    }
    assert_eq!(at(source.next_quote(&mut held, 100, period)), Some(20));
    assert_eq!(at(source.next_quote(&mut held, 24, period)), None);
    assert_eq!(at(source.next_quote(&mut held, 25, period)), Some(25));
    assert_eq!(at(source.next_quote(&mut held, 100, period)), None);
    assert_eq!(at(held.take()), Some(30));
    assert_eq!(at(source.next_quote(&mut held, 100, period)), Some(35));
    // The study ends at its duration, never inside a run.
    assert_eq!(at(source.next_quote(&mut held, 100, period)), None);
    assert_eq!(at(held), Some(40));
    assert_eq!(source.queued.load(Ordering::Acquire), 0);
}
