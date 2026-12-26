//! Quotes applied in runs against the same quotes one by one, through the
//! session and the learner.
use super::*;
use crate::{
    model_lifecycle::Lifecycle,
    protocol::market::Scope,
    session::{PublicArrival, Session},
};
use mm_core::engine::Engine;
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("mm-{name}-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    path
}

/// One received line and when the consumer could first take it.
struct Row {
    receive_ns: u64,
    wall_ns: u64,
    ready_ns: u64,
    raw: String,
}

impl Row {
    fn is_quote(&self) -> bool {
        self.raw.starts_with("{\"stream\":\"ethusdc@bookTicker\"")
    }
    fn arrival(&self, scope: &Scope) -> PublicArrival {
        PublicArrival {
            frame: if self.raw.starts_with("{\"lastUpdateId\"") { scope.snapshot(self.raw.as_bytes()).unwrap() }
                else { scope.frame(&self.raw, self.receive_ns).unwrap() },
            receive_ns: self.receive_ns, connection: Some(1), wall_time_ns: Some(self.wall_ns),
            sampled_receive_ns: Some(self.receive_ns),
        }
    }
}

/// The serialized statistics without what must differ: the journal position
/// they name, and measured processor time.
fn statistics(learning: &Learning) -> serde_json::Value {
    fn scrub(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for key in ["watermark", "record_sequence", "trained_through", "scored_through", "seed_cut",
                    "trained_through_sequence", "through_sequence", "last_sequence", "last_observation_sequence",
                    "covered_from", "observation_ns", "fit_cpu_ns"]
                {
                    map.remove(key);
                }
                // The stay's origin names its record. Other sequences are the venue's.
                if map.contains_key("has_interval") { map.remove("sequence"); }
                // These digests cover record numbers beside values compared here.
                if map.contains_key("conditioning_history_sha256") {
                    for key in ["sha256", "conditioning_history_sha256", "training_information_sha256", "completed_laws_sha256"] {
                        map.remove(key);
                    }
                }
                if let Some(serde_json::Value::String(text)) = map.get_mut("last_decision") {
                    text.retain(|c| !c.is_ascii_digit());
                }
                map.values_mut().for_each(scrub);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    assert!(learning.failure.is_none(), "{:?}", learning.failure);
    let mut value = serde_json::json!({ "control": &learning.control, "public": &learning.public });
    scrub(&mut value);
    value
}

fn assert_same_statistics(a: &Learning, b: &Learning, at: &str) {
    fn differ(path: String, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
        use serde_json::Value::*;
        match (a, b) {
            (Object(x), Object(y)) if x.keys().eq(y.keys()) =>
                for (key, value) in x { differ(format!("{path}/{key}"), value, &y[key], out); },
            (Array(x), Array(y)) if x.len() == y.len() =>
                for (i, value) in x.iter().enumerate() { differ(format!("{path}/{i}"), value, &y[i], out); },
            _ if a != b => out.push(format!("{path}: {a} != {b}").chars().take(300).collect()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    differ(String::new(), &statistics(a), &statistics(b), &mut out);
    assert!(out.is_empty(), "{at}: {} differences, first {:#?}", out.len(), &out[..out.len().min(20)]);
}

type Seen = Arc<Mutex<Vec<(u64, [u8; 32], Event, Arc<State>)>>>;

struct Study {
    config: Arc<ConfigFile>,
    engine: Engine,
    session: Session,
    learning: Learning,
    state: Arc<State>,
    seen: Seen,
}

fn config(directory: &Path) -> ConfigFile {
    let mut config: ConfigFile = serde_json::from_str(include_str!("../../../../mm-core/fixtures/public-study.json")).unwrap();
    crate::research::confine(&mut config, directory).unwrap();
    config
}

fn clock_proof(engine: &Engine, now: u64) -> Event {
    let ms = now / 1_000_000;
    let body = format!("{{\"serverTime\":{ms}}}");
    let limit = std::time::Duration::from_millis(100);
    Event::AuthorityObservation(crate::clock_check::clock_observation(
        &engine.state().config.contract, body.as_bytes(), now, now - 1_000_000, ms * 1_000_000, ms,
        Some(now + 20_000_000_000), (-1, 1), Some(5), limit, limit,
    ).unwrap())
}

impl Study {
    /// A study whose records are kept for a learner driven by the test.
    fn new(name: &Path) -> Self {
        std::fs::create_dir(name).unwrap();
        let config = Arc::new(config(name));
        let mut engine = Engine::create(&config.core_wal, config.core.clone(), config.maximum_record_bytes).unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let mut session = Session::new(config.binding.clone(), &engine).unwrap();
        session.defer_economic_review();
        session.configure_model(config.model_lifecycle.as_ref().unwrap());
        let state = engine.shared_state();
        let seen = Seen::default();
        engine.set_observer(|_, _, _, _| {});
        let keep = Arc::clone(&seen);
        engine.tap_observer(move |sequence, hash, event, after| {
            keep.lock().unwrap().push((sequence, hash, event.clone(), Arc::clone(after)));
        }).unwrap();
        engine.apply(Event::BeginPublicStudy).unwrap();
        engine.apply(Event::CalibrationIndexBudget { bytes_per_index: State::MAX_CALIBRATION_INDEX_BYTES }).unwrap();
        Self { learning: Learning::new(Arc::clone(&config)).unwrap(), config, engine, session, state, seen }
    }

    fn learn(&mut self) -> usize {
        let records = std::mem::take(&mut *self.seen.lock().unwrap());
        for (sequence, hash, event, after) in &records {
            self.learning.observe(*sequence, *hash, &self.state, event, after, "test");
            self.state = Arc::clone(after);
        }
        records.len()
    }

    /// Applies rows queued together, each when its turn comes after `now`;
    /// returns the session's answers.
    fn take(&mut self, rows: &[Row], now: u64, together: bool) -> Vec<Result<()>> {
        let scope = Scope::new(&self.config.binding.contract.identity, *self.config.binding.contract.units());
        let begin = now.max(self.engine.state().clock_ns);
        let mut queue: VecDeque<_> = rows.iter().zip((0..).map(|turn| begin + turn * TURN)).collect();
        let mut answers = Vec::new();
        while let Some((row, at)) = queue.pop_front() {
            answers.push(self.session.public_arrivals_at(&mut self.engine, row.arrival(&scope), at, &mut |_| {
                queue.pop_front_if(|(next, _)| together && next.is_quote()).map(|(next, at)| (next.arrival(&scope), at))
            }));
        }
        answers
    }

    /// The whole state, without the count of records: a health record after
    /// each single frame advances it.
    fn image(&self) -> String {
        format!("{:#?}", self.engine.state()).lines().filter(|line| !line.starts_with("    sequence: "))
            .collect::<Vec<_>>().join("\n")
    }
}

/// The time one commit takes.
const TURN: u64 = 160_000;

/// A venue stream as raw lines, 40 us apart.
struct Venue {
    ns: u64,
    id: u64,
    book: u64,
    trade: u64,
}

impl Venue {
    fn row(&mut self, raw: String) -> Row {
        self.ns += 40_000;
        Row { receive_ns: self.ns, wall_ns: self.ns, ready_ns: self.ns, raw }
    }
    fn ms(&self) -> u64 { self.ns / 1_000_000 }
    fn quote(&mut self, bid: &str, bid_quantity: &str, ask: &str, ask_quantity: &str) -> Row {
        self.id += 1;
        let (id, ms) = (self.id, self.ms());
        self.row(format!("{{\"stream\":\"ethusdc@bookTicker\",\"data\":{{\"e\":\"bookTicker\",\"u\":{id},\"s\":\"ETHUSDC\",\"ps\":\"ETHUSDC\",\"b\":\"{bid}\",\"B\":\"{bid_quantity}\",\"a\":\"{ask}\",\"A\":\"{ask_quantity}\",\"T\":{ms},\"E\":{ms},\"st\":1}}}}"))
    }
    fn trade(&mut self, price: &str, seller: bool, skipped: u64) -> Row {
        self.trade += 1 + skipped;
        let (id, ms) = (self.trade, self.ms());
        self.row(format!("{{\"stream\":\"ethusdc@aggTrade\",\"data\":{{\"e\":\"aggTrade\",\"E\":{ms},\"a\":{id},\"s\":\"ETHUSDC\",\"p\":\"{price}\",\"q\":\"0.020\",\"nq\":\"0.020\",\"f\":{id},\"l\":{id},\"T\":{ms},\"m\":{seller},\"st\":1}}}}"))
    }
    fn mark(&mut self) -> Row {
        let ms = self.ms();
        self.row(format!("{{\"stream\":\"ethusdc@markPrice@1s\",\"data\":{{\"e\":\"markPriceUpdate\",\"E\":{ms},\"s\":\"ETHUSDC\",\"p\":\"1568.91000000\",\"ap\":\"1568.91000000\",\"P\":\"1568.22912027\",\"i\":\"1569.82119835\",\"r\":\"0.00010000\",\"T\":{},\"st\":1}}}}", ms + 1_000_000))
    }
    fn snapshot(&mut self) -> Row {
        let (id, ms) = (self.book, self.ms());
        let side = |step: i64| (0..40).map(|i| format!("[\"{}.{:02}\",\"1.000\"]", (156_891 + i64::from(step > 0) + step * i) / 100,
            (156_891 + i64::from(step > 0) + step * i) % 100)).collect::<Vec<_>>().join(",");
        self.row(format!("{{\"lastUpdateId\":{id},\"E\":{ms},\"T\":{ms},\"bids\":[{}],\"asks\":[{}]}}", side(-1), side(1)))
    }
    fn depth(&mut self, bid: &str, quantity: &str) -> Row {
        let parent = self.book;
        self.id = self.id.max(parent) + 1;
        self.book = self.id;
        let (id, ms) = (self.book, self.ms());
        self.row(format!("{{\"stream\":\"ethusdc@depth@100ms\",\"data\":{{\"e\":\"depthUpdate\",\"E\":{ms},\"T\":{ms},\"s\":\"ETHUSDC\",\"ps\":\"ETHUSDC\",\"U\":{parent},\"u\":{id},\"pu\":{parent},\"b\":[[\"{bid}\",\"{quantity}\"]],\"a\":[],\"st\":1}}}}"))
    }
    /// Rows queued together: quotes in runs, split by every other stream.
    fn script(&mut self) -> Vec<Vec<Row>> {
        let mut groups = vec![
            vec![self.snapshot(), self.depth("1568.91", "0.900"), self.mark()],
            vec![self.quote("1568.91", "0.900", "1568.92", "1.000")],
            vec![self.trade("1568.92", false, 0)],
        ];
        for round in 0..6 {
            groups.push(vec![
                // The mid moves up, back, and up again.
                self.quote("1568.92", "0.040", "1568.93", "0.030"), self.quote("1568.91", "0.900", "1568.92", "0.020"),
                self.quote("1568.92", "0.007", "1568.94", "0.009"), self.quote("1568.91", "0.900", "1568.92", "1.000"),
                self.trade("1568.92", false, 0),
                self.quote("1568.91", "0.880", "1568.92", "1.000"), self.quote("1568.91", "0.870", "1568.92", "1.100"),
                self.quote("1568.91", "0.900", "1568.92", "1.200"),
                self.depth("1568.91", "0.900"),
                self.quote("1568.90", "1.000", "1568.92", "1.200"), self.quote("1568.91", "0.500", "1568.92", "1.200"),
            ]);
            self.ns += 3_000_000;
            groups.push(vec![
                self.quote("1568.91", "0.500", "1568.92", "1.000"), self.quote("1568.90", "1.000", "1568.91", "0.010"),
                // The last round loses three prints: a gap between quotes.
                self.trade("1568.91", true, if round == 5 { 3 } else { 0 }),
                self.quote("1568.90", "1.000", "1568.92", "1.000"), self.quote("1568.91", "0.900", "1568.92", "1.000"),
                self.mark(),
            ]);
            self.ns += 7_000_000;
        }
        groups
    }
}

fn venue() -> Venue {
    Venue { ns: 1_798_119_570_000_000_000, id: 1000, book: 1000, trade: 70 }
}

#[test]
fn queued_quotes_leave_the_state_and_statistics_of_single_quotes() {
    let directory = scratch("session-runs");
    let (mut single, mut joined) = (Study::new(&directory.join("single")), Study::new(&directory.join("joined")));
    let mut records = [0; 2];
    for (i, group) in venue().script().iter().enumerate() {
        let now = group.last().unwrap().receive_ns + 5_000;
        for (study, together, count) in [(&mut single, false, 0), (&mut joined, true, 1)] {
            if i == 0 {
                let proof = clock_proof(&study.engine, now - 1_000_000);
                study.engine.apply(proof).unwrap();
            }
            for answer in study.take(group, now, together) { answer.unwrap(); }
            records[count] += study.learn();
        }
        let (a, b) = (single.image(), joined.image());
        let rows: Vec<_> = a.lines().zip(b.lines()).filter(|(a, b)| a != b).take(20).collect();
        assert!(a == b, "group {i}: {rows:#?}");
        assert_same_statistics(&single.learning, &joined.learning, &format!("group {i}"));
    }
    // 15 quotes a round in five runs, each a record of its own otherwise.
    assert!(records[1] + 6 * 8 <= records[0], "{records:?}");
    let shifts = statistics(&joined.learning);
    assert!(shifts["control"]["statistics"]["touch_shifts"].as_array().unwrap().iter().any(|n| n.as_u64() > Some(0)));
    assert_eq!(joined.learning.cost.observed_records, records[1] as u64 + joined_quotes(&venue().script()));
    std::fs::remove_dir_all(directory).unwrap();
}

/// Quotes that share the record of an earlier one in their run.
fn joined_quotes(groups: &[Vec<Row>]) -> u64 {
    groups.iter().map(|group| group.windows(2).filter(|pair| pair[0].is_quote() && pair[1].is_quote()).count() as u64).sum()
}

#[test]
fn inside_a_run_the_cut_is_the_last_whole_record() {
    let directory = scratch("run-cut");
    let mut study = Study::new(&directory.join("joined"));
    let script = venue().script();
    let proof = clock_proof(&study.engine, script[0].last().unwrap().receive_ns);
    study.engine.apply(proof).unwrap();
    for group in &script[..5] {
        for answer in study.take(group, group.last().unwrap().receive_ns + 5_000, true) { answer.unwrap(); }
    }
    let records = std::mem::take(&mut *study.seen.lock().unwrap());
    let mut runs = 0;
    for (sequence, hash, event, after) in &records {
        let learning = &mut study.learning;
        if let Event::EvidenceRun { frames, applied_ns } = event {
            runs += 1;
            // What a fit or a publication at any quote of the run would name.
            let before = learning.public.position().copied();
            assert_eq!(before.unwrap().0, sequence - 1);
            let mut probe = Learning { control: learning.control.clone(), public: learning.public.clone(),
                ..Learning::new(Arc::clone(&study.config)).unwrap() };
            let mut from = Arc::clone(&study.state);
            for (frame, &at) in frames.iter().zip(applied_ns) {
                let to = Arc::new(from.after_run_quote(frame, at).unwrap());
                let quote = Event::EvidenceApplied { frame: Arc::clone(frame), applied_ns: at, public_transport: true };
                probe.observe_event(*sequence, *hash, &from, &quote, &to, "test").unwrap();
                assert_eq!(probe.public.position().copied(), before);
                from = to;
            }
        }
        learning.observe(*sequence, *hash, &study.state, event, after, "test");
        assert!(learning.failure.is_none(), "{:?}", learning.failure);
        assert_eq!(learning.public.position(), Some(&(*sequence, *hash)));
        study.state = Arc::clone(after);
    }
    assert!(runs > 1);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_redelivered_or_refused_quote_ends_its_run_and_keeps_the_quotes_before_it() {
    let directory = scratch("odd-quotes");
    let (mut single, mut joined) = (Study::new(&directory.join("single")), Study::new(&directory.join("joined")));
    let mut v = venue();
    let start = vec![v.snapshot(), v.depth("1568.91", "0.900"), v.mark(), v.quote("1568.91", "0.900", "1568.92", "1.000")];
    let mut group = vec![v.quote("1568.90", "0.900", "1568.92", "1.000"), v.quote("1568.91", "0.900", "1568.92", "1.000")];
    let repeated = Row { receive_ns: v.ns + 1, wall_ns: v.ns, ready_ns: v.ns, raw: group[1].raw.clone() };
    group.push(repeated);
    group.push(v.quote("1568.91", "0.800", "1568.92", "1.000"));
    // A crossed quote is refused by the reducer.
    group.push(v.quote("1568.93", "0.800", "1568.92", "1.000"));
    group.push(v.quote("1568.91", "0.700", "1568.92", "1.000"));
    for study in [&mut single, &mut joined] {
        let proof = clock_proof(&study.engine, start[0].receive_ns);
        study.engine.apply(proof).unwrap();
        let together = study.config.core_wal.starts_with(directory.join("joined"));
        for answer in study.take(&start, v.ns - 200_000, together) { answer.unwrap(); }
        let answers = study.take(&group, v.ns, together);
        let failures: Vec<_> = answers.iter().filter_map(|answer| answer.as_ref().err()).collect();
        assert_eq!(failures.len(), 1, "{answers:?}");
        assert!(study.engine.state().model_fault.is_some());
        study.learn();
    }
    let (a, b) = (single.image(), joined.image());
    let rows: Vec<_> = a.lines().zip(b.lines()).filter(|(a, b)| a != b).take(20).collect();
    assert!(a == b, "{rows:#?}");
    assert_eq!(single.session.public_redeliveries(), joined.session.public_redeliveries());
    assert_same_statistics(&single.learning, &joined.learning, "end");
    std::fs::remove_dir_all(directory).unwrap();
}

// ------------------------------------------------------- recorded stream

/// Two learners on one recorded study with real model installs: `single`
/// sees each record as committed, `joined` the same quotes as runs.
struct Twin {
    bounded: bool,
    contract: String,
    before: Arc<State>,
    held: Vec<(u64, [u8; 32], Event, Arc<State>)>,
    single: Learning,
    joined: Learning,
    next: u64,
    runs: u64,
    quotes: u64,
    fits: u64,
    /// Laws published inside a run.
    published: u64,
    compared: u64,
}

impl Twin {
    fn quote(event: &Event) -> Option<(&Arc<mm_core::input::Frame>, u64)> {
        match event {
            Event::EvidenceApplied { frame, applied_ns, public_transport: true }
                if frame.source == mm_core::input::PublicStream::BookTicker.source() => Some((frame, *applied_ns)),
            _ => None,
        }
    }

    fn see(&mut self, sequence: u64, hash: [u8; 32], event: &Event, after: &Arc<State>) {
        let joins = Self::quote(event).is_some() && self.held.last().is_some_and(|(_, _, last, _)| Self::quote(last).is_some());
        if !joins { self.close(); }
        self.held.push((sequence, hash, event.clone(), Arc::clone(after)));
    }

    /// Both learners reach the end of the held records, then adopt the same fits.
    fn close(&mut self) {
        let held = std::mem::take(&mut self.held);
        let Some((_, hash, event, after)) = held.last() else { return };
        let mut from = Arc::clone(&self.before);
        for (sequence, hash, event, to) in &held {
            self.single.observe(*sequence, *hash, &from, event, to, &self.contract);
            from = Arc::clone(to);
        }
        let run = if held.len() == 1 { event.clone() } else {
            self.runs += 1;
            self.quotes += held.len() as u64;
            let (frames, times): (Vec<_>, Vec<_>) = held.iter()
                .map(|(_, _, event, _)| Self::quote(event).map(|(frame, at)| (Arc::clone(frame), at)).unwrap()).unzip();
            Event::EvidenceRun { frames, applied_ns: times }
        };
        let published = self.joined.public.incumbent().map(|law| law.trained_through.sequence);
        self.joined.observe(self.next, *hash, &self.before, &run, after, &self.contract);
        // A law published at any quote names the last record before its run.
        let cut = self.joined.public.incumbent().map(|law| law.trained_through.sequence);
        if cut != published {
            assert_eq!(cut, Some(self.next - 1), "published in record {}", self.next);
            self.published += u64::from(held.len() > 1);
        }
        self.next += 1;
        self.before = Arc::clone(after);
        if self.single.ready_fit.is_some() || self.joined.ready_fit.is_some() { self.compare(); }
        match (self.single.ready_fit.take(),self.joined.ready_fit.take()) {
            (Some(a),Some(b)) => {
                let [left,right] = if self.bounded {
                    public_learner::paired_fits(*a,*b)
                } else { [a.run(&mut || {}),b.run(&mut || {})] };
                self.single.public.adopt(left);
                self.joined.public.adopt(right);
                self.fits+=1;
                self.compare();
            }
            (None,None) => {}
            _ => panic!("a fit is due at the same evidence"),
        }
        assert_eq!((&self.single.failure, &self.joined.failure), (&None, &None));
        if self.runs % 1000 == 1 && held.len() > 1 { self.compare(); }
    }

    fn compare(&mut self) {
        assert_same_statistics(&self.single, &self.joined, &format!("run {}", self.runs));
        self.compared += 1;
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Commits {
    Single,
    Runs,
}

struct Outcome {
    /// Receive to done, per frame, on the recorded arrival times.
    delays: Vec<u64>,
    /// Event thread time per consumer turn, with the frames it covered.
    turns: Vec<(u64, u64, bool)>,
    installs: u64,
}

/// Drives the recorded lines through session, core, learner and lifecycle.
/// A frame is taken when it was recorded ready or when the consumer is
/// free, whichever is later. `slower` stretches the measured time to
/// another host's.
fn drive(rows: &[Row], commits: Commits, slower: f64, twin: Option<Arc<Mutex<Option<Twin>>>>, drain: bool) -> Outcome {
    let directory = scratch(&format!("recorded-{commits:?}"));
    let mut config = config(&directory);
    config.public_learning.as_mut().unwrap().time_origin_ns = rows[0].receive_ns - 1;
    let binding = config.binding.clone();
    let policy = config.model_lifecycle.clone().unwrap();
    let mut engine = Engine::create(&config.core_wal, config.core.clone(), config.maximum_record_bytes).unwrap();
    engine.fit_journal_to_disk(config.maximum_core_wal_bytes).unwrap();
    binding.bind_engine(&mut engine).unwrap();
    let config = Arc::new(config);
    let before = engine.shared_state();
    let host = Host::public_research(Arc::clone(&config), &mut engine).unwrap();
    let flow = Arc::clone(&host.flow);
    // What the twin takes inside commits is not the consumer's time.
    let watched = Arc::new(AtomicU64::new(0));
    if let Some(slot) = &twin {
        let contract = public_learner::identity(config.public_learning.as_ref().unwrap(), &binding).unwrap();
        let (sequence, hash) = engine.committed_watermark();
        let hash = mm_core::journal::parse_hex(&hash).unwrap();
        let learning = || {
            let mut learning = Learning::new(Arc::clone(&config)).unwrap();
            learning.observe(sequence, hash, &before, &Event::BeginPublicStudy, &engine.shared_state(), &contract);
            learning
        };
        *slot.lock().unwrap() = Some(Twin {
            bounded: BOUNDED.get(),
            contract: contract.clone(), before: engine.shared_state(), held: Vec::new(), single: learning(), joined: learning(),
            next: sequence + 1, runs: 0, quotes: 0, fits: 0, published: 0, compared: 0,
        });
        let slot = Arc::clone(slot);
        let watched = Arc::clone(&watched);
        engine.tap_observer(move |sequence, hash, event, after| {
            let started = Instant::now();
            slot.lock().unwrap().as_mut().unwrap().see(sequence, hash, event, after);
            watched.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }).unwrap();
    }
    let mut session = Session::new(binding.clone(), &engine).unwrap();
    session.defer_economic_review();
    session.configure_model(&policy);
    let mut lifecycle = Lifecycle::start(policy, &binding, &directory, Some(host)).unwrap();
    let scope = Scope::new(&binding.contract.identity, *binding.contract.units());
    let mut outcome = Outcome { delays: Vec::with_capacity(rows.len()), turns: Vec::new(), installs: 0 };
    let (mut free, mut proof_due, mut i) = (0u64, 0u64, 0usize);
    let (begun, mut waited) = (Instant::now(), std::time::Duration::ZERO);
    while i < rows.len() {
        let now = free.max(rows[i].ready_ns).max(engine.state().clock_ns);
        if now >= proof_due {
            let proof = clock_proof(&engine, now);
            engine.apply(proof).unwrap();
            proof_due = now + 15_000_000_000;
        }
        let begin = i;
        // Decoding belongs to the stream worker, not to this thread.
        let mut decoding = std::time::Duration::ZERO;
        let first = rows[i].arrival(&scope);
        i += 1;
        let mut last = now;
        watched.store(0, Ordering::Relaxed);
        let started = Instant::now();
        session.public_arrivals_at(&mut engine, first, now, &mut |_| {
            let at = now + ((started.elapsed() - decoding).as_nanos() as f64 * slower) as u64;
            let row = rows.get(i).filter(|row| commits == Commits::Runs && row.is_quote() && row.ready_ns <= at)?;
            let decode = Instant::now();
            let arrival = row.arrival(&scope);
            decoding += decode.elapsed();
            i += 1;
            last = at;
            Some((arrival, at))
        }).unwrap();
        engine.commit_pending().unwrap();
        lifecycle.tick(&mut engine, &mut session, last).unwrap();
        engine.commit_pending().unwrap();
        let spent = started.elapsed() - decoding - std::time::Duration::from_nanos(watched.load(Ordering::Relaxed));
        assert!(engine.state().book.invalid.is_none(), "{:?}", engine.state().book.invalid);
        let spent = spent.as_nanos() as u64;
        free = now + (spent as f64 * slower) as u64;
        outcome.turns.push((spent, (i - begin) as u64, rows[begin].is_quote()));
        outcome.delays.extend(rows[begin..i].iter().map(|row| free - row.receive_ns));
        // The replay is faster than the market: outside the measured time,
        // let the learner stay close and the first model be installed.
        let waiting = Instant::now();
        let backlog = if drain { 0 } else { 64 };
        while flow.cut.load(Ordering::Acquire) + backlog < flow.head.load(Ordering::Acquire)
            || lifecycle.study_status().installs == 0 && {
                let report = Arc::clone(&Flow::slot(&flow.report));
                report.status.fit_running || report.status.solve_running
            }
        {
            assert!(!flow.stopped.load(Ordering::Acquire), "learner stopped");
            // A dropped tail has no following record for resynchronization.
            // Like the live producer, supply that record before waiting again.
            let head = flow.head.load(Ordering::Acquire);
            if flow.last_gap.load(Ordering::Acquire) == head && flow.cut.load(Ordering::Acquire) < head {
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
        waited += waiting.elapsed();
        if begin / 20_000 != i / 20_000 {
            eprintln!("{commits:?}: row {i}, {:.0} s, of them {:.0} s waiting for the learner, installs {}",
                begun.elapsed().as_secs_f64(), waited.as_secs_f64(), lifecycle.study_status().installs);
        }
    }
    if drain {
        let head = flow.head.load(Ordering::Acquire);
        let cut = flow.cut.load(Ordering::Acquire);
        let lost = flow.overflows.load(Ordering::Acquire);
        eprintln!("learner head {head} cut {cut} dropped {lost}");
        assert_eq!(head, engine.committed_watermark().0);
        assert_eq!(head, cut);
        assert_eq!(lost, 0);
    }
    outcome.installs = lifecycle.study_status().installs;
    let status = lifecycle.study_status();
    eprintln!("{commits:?}: installs {} control installs {} refusal {:?}, learner {:?}", status.installs, status.control_installs,
        status.refusal, status.learning.as_ref().map(|l| (l.cost.observed_records, l.cost.queue_overflows, l.resynchronizations,
            l.cost.observe_total_ns / 1_000_000, l.cost.run_states_ns / 1_000_000, l.last_solve_error.clone())));
    drop(lifecycle);
    drop(engine);
    std::fs::remove_dir_all(directory).unwrap();
    outcome
}

/// The first `MM_ROWS` lines (all without it) of `$MM_NATIVE/native.tsv`.
fn recorded() -> Vec<Row> {
    use std::io::BufRead;
    let path = PathBuf::from(std::env::var_os("MM_NATIVE").unwrap()).join("native.tsv");
    let limit = std::env::var("MM_ROWS").map_or(usize::MAX, |n| n.parse().unwrap());
    std::io::BufReader::new(std::fs::File::open(path).unwrap()).lines().take(limit).map(|line| {
        let line = line.unwrap();
        let mut fields = line.splitn(4, '\t');
        let mut time = || fields.next().unwrap().parse().unwrap();
        let (receive_ns, wall_ns, ready_ns) = (time(), time(), time());
        Row { receive_ns, wall_ns, ready_ns, raw: fields.next().unwrap().to_owned() }
    }).collect()
}

#[test]
#[ignore = "requires a recorded native stream in MM_NATIVE"]
fn recorded_quotes_in_runs_teach_what_single_quotes_teach() {
    compare_recording()
}

thread_local! { static BOUNDED: std::cell::Cell<bool> = const {std::cell::Cell::new(false)}; }

#[test]
#[ignore = "isolated ETHUSDC twin learning with the receipt-window fit budget"]
fn recorded_budgeted_twins() {
    BOUNDED.set(true);
    compare_recording();
    BOUNDED.set(false);
}

fn compare_recording() {
    let rows = recorded();
    let slot = Arc::new(Mutex::new(None));
    let _memory = crate::model_lifecycle::resource_pressure::recorded_study_memory();
    let outcome = drive(&rows, Commits::Single, 1., Some(Arc::clone(&slot)), false);
    let mut twin = slot.lock().unwrap().take().unwrap();
    twin.close();
    twin.compare();
    eprintln!("rows {} installs {} runs {} quotes in runs {} fits {} published in runs {} comparisons {}", rows.len(), outcome.installs,
        twin.runs, twin.quotes, twin.fits, twin.published, twin.compared);
    if twin.published == 0 {
        let stats = statistics(&twin.single);
        let public = &stats["public"];
        for key in ["collected", "window_evicted", "fits_refused", "last_refusal", "parameter_publications"] {
            eprintln!("{key} {}", public[key]);
        }
    }
    assert!(twin.runs > 0 && twin.fits > 0 && twin.published > 0);
}

#[test]
#[ignore = "requires a recorded native stream in MM_NATIVE"]
fn recorded_quotes_cost_per_frame() {
    let rows = recorded();
    // Measured time to that of the recording host.
    let slower = std::env::var("MM_SLOWER").map_or(1., |x| x.parse().unwrap());
    for commits in [Commits::Single, Commits::Runs, Commits::Single, Commits::Runs] {
        let Outcome { mut delays, turns, installs } = drive(&rows, commits, slower, None, false);
        delays.sort_unstable();
        let at = |q: usize| delays[(delays.len() - 1) * q / 1000] as f64 / 1e6;
        let sum = |keep: &dyn Fn(&(u64, u64, bool)) -> bool| turns.iter().filter(|t| keep(t))
            .fold((0u64, 0u64, 0u64), |s, t| (s.0 + t.0, s.1 + t.1, s.2 + 1));
        eprintln!("{commits:?}: {} frames in {} turns, installs {installs}, receive to done ms p50 {:.3} p90 {:.3} p99 {:.3} max {:.3}",
            rows.len(), turns.len(), at(500), at(900), at(990), at(1000));
        for (name, low, high) in [("all quotes", 1, u64::MAX), ("run of 1", 1, 1), ("2-9", 2, 9), ("10-99", 10, 99), ("100+", 100, u64::MAX)] {
            let (ns, frames, count) = sum(&|t| t.2 && t.1 >= low && t.1 <= high);
            if frames != 0 { eprintln!("  {name}: {count} turns {frames} frames, {:.1} us per frame, {:.1} us per turn",
                ns as f64 / 1e3 / frames as f64, ns as f64 / 1e3 / count as f64); }
        }
        let (ns, frames, _) = sum(&|t| !t.2);
        eprintln!("  other: {frames} frames, {:.1} us per frame", ns as f64 / 1e3 / frames as f64);
    }
}

/// Replay the host with the normal budget on every fit. The twin comparison
/// additionally solves both reference fits synchronously without a deadline.
#[test]
#[ignore = "isolated ETHUSDC native stream, MM_NATIVE"]
fn recorded_native_learning() {
    check_native(false);
}

#[test]
#[ignore = "isolated ETHUSDC full learning audit with producer backpressure"]
fn recorded_native_lossless() {
    check_native(true);
}

fn check_native(drain: bool) {
    let rows = recorded();
    let _memory = crate::model_lifecycle::resource_pressure::recorded_study_memory();
    let outcome = drive(&rows, Commits::Single, 1., None, drain);
    let processed: u64 = outcome.turns.iter().map(|turn| turn.1).sum();
    assert_eq!(processed as usize, rows.len());
    assert_eq!(outcome.delays.len(), rows.len());
    assert!(outcome.installs > 0);
    eprintln!("processed {processed} installs {}", outcome.installs);
}
