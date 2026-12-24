//! Replay of recorded public cuts, and runs of quotes against single quotes.
use super::*;
use crate::input::{Fact, Frame, PublicObservation, PublicStream};
use std::io::BufRead;

type Cut = (u64, u64, u64, Option<i64>, Option<i64>);

fn tape(path: &Path) -> (State, u64, impl Iterator<Item = (u64, [u8; 32], Event, Cut)>) {
    let input = std::fs::File::open(path).unwrap();
    let mut lines = std::io::BufReader::new(flate2::read::MultiGzDecoder::new(input)).lines();
    let (seq, config, fingerprint): (u64, Config, String) = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let mut state = State::new(config).unwrap();
    state.apply_committed(&Event::BindAdapter { fingerprint }, &mut None).unwrap();
    state.apply_committed(&Event::BeginPublicStudy, &mut None).unwrap();
    (state, seq, lines.map(|line| {
        let (seq, hash, mut event, cut): (u64, [u8; 32], Event, Cut) = serde_json::from_str(&line.unwrap()).unwrap();
        if let Event::InstallModel { cuts_verified, .. } | Event::InstallControl { cuts_verified, .. }
            | Event::SwitchModel { cuts_verified, .. } = &mut event { *cuts_verified = true; }
        (seq, hash, event, cut)
    }))
}

/// Every field of the state. Only the measured CPU of the queue filter and
/// the caches a read fills on demand are not part of its value.
fn image(state: &State) -> String {
    let mut state = state.clone();
    state.invalidate_decision_inputs();
    format!("{state:#?}")
}

fn assert_same(a: &State, b: &State, at: &str) {
    let (a, b) = (image(a), image(b));
    if a != b {
        let rows: Vec<_> = a.lines().zip(b.lines()).enumerate().filter(|(_, (a, b))| a != b).take(20).collect();
        panic!("{at}: {rows:#?}");
    }
}

/// Replays the tape at `path`: every cut must be the recorded one.
fn replay_tape(path: &Path) -> (State, Vec<(Cut, Option<u64>, bool, usize, usize, i64)>) {
    let (mut state, mut seq, records) = tape(path);
    let mut counts = [0_u64; 5];
    let mut summary = Vec::new();
    let mut timings = Vec::new();
    let mut identities = Vec::new();
    for (i, hash, event, expected) in records {
        assert_eq!(i, seq + 1);
        seq = i;
        match &event {
            Event::InstallModel { .. } | Event::InstallControl { .. } | Event::SwitchModel { .. } => counts[1] += 1,
            Event::Decision { .. } => counts[2] += 1,
            Event::HealthSystem { .. } => counts[3] += 1,
            Event::EvidenceRun { .. } => counts[4] += 1,
            _ => {}
        }
        let start = std::time::Instant::now();
        let mut next = state.clone();
        let cloned = start.elapsed().as_nanos();
        // Serialized cuts lose the immutable identity cache populated
        // by Model::encoded. Charge its reconstruction to total too.
        if let Event::SwitchModel { model, .. } | Event::InstallModel { model, .. } = &event {
            let identity = std::time::Instant::now();
            model.sha256().unwrap();
            identities.push(identity.elapsed().as_nanos());
        }
        next.apply_committed(&event, &mut None).unwrap_or_else(|e| panic!("cut {i}: {e}"));
        next.bind_model_install(&event, i, hash);
        assert_eq!(next.public_replay_cut(), expected, "cut {i}");
        counts[0] += 1;
        summary.push((expected, next.model_install.as_ref().map(|x| x.sequence), next.model_unavailable.is_some(),
            next.execution.orders.len(), next.commands.len(), next.ledger.position));
        state = next;
        let total = start.elapsed().as_nanos();
        let group = match event {
            Event::InstallModel { .. } | Event::InstallControl { .. } | Event::SwitchModel { .. } => "install",
            Event::EvidenceApplied { public_transport: true, .. } | Event::EvidenceRun { .. } => "public",
            _ => "other",
        };
        timings.push((cloned, total, group));
    }
    for group in ["clone", "total", "install", "public", "other"] {
        let mut ns = timings.iter().filter_map(|&(copy, elapsed, kind)| match group {
            "clone" => Some(copy),
            "total" => Some(elapsed),
            _ if kind == group => Some(elapsed),
            _ => None,
        }).collect::<Vec<_>>();
        if ns.is_empty() { continue; }
        ns.sort_unstable();
        eprintln!("{group} ns count={} p50={} p99={} max={} sum={}", ns.len(), ns[ns.len() / 2], ns[ns.len() * 99 / 100],
            ns.last().unwrap(), ns.iter().sum::<u128>());
    }
    eprintln!("identity within total ns count={} sum={}", identities.len(), identities.iter().sum::<u128>());
    assert!(counts[0] > 0);
    eprintln!("records installs decisions health runs={counts:?} last={seq}");
    (state, summary)
}

#[test]
#[ignore = "requires public study cuts"]
fn replay_public_cuts() {
    let path = std::env::var_os("ETH_CUTS").unwrap();
    let (first, a) = replay_tape(Path::new(&path));
    let (second, b) = replay_tape(Path::new(&path));
    assert_eq!(a.len(), b.len());
    for (i, (x, y)) in a.iter().zip(&b).enumerate() { assert_eq!(x, y, "event {i}"); }
    assert_same(&first, &second, "end");
}

/// The recorded quotes under the recorded models, one by one and in runs of
/// every adjacent quote, each at its recorded apply time.
#[test]
#[ignore = "requires public study cuts"]
fn recorded_quotes_in_runs_leave_the_state_of_single_quotes() {
    let path = std::env::var_os("ETH_CUTS").unwrap();
    let (mut single, _, records) = tape(Path::new(&path));
    let mut joined = single.clone();
    let mut quotes: Vec<(Arc<Frame>, u64)> = Vec::new();
    let (mut runs, mut frames, mut longest, mut compared, mut priced) = (0u64, 0u64, 0, 0u64, 0u64);
    let mut close = |quotes: &mut Vec<(Arc<Frame>, u64)>, single: &mut State, joined: &mut State, at: u64| {
        if quotes.is_empty() { return; }
        let (run, times): (Vec<_>, Vec<_>) = quotes.drain(..).unzip();
        for (frame, &applied_ns) in run.iter().zip(&times) {
            single.apply_quotes_singly(frame, applied_ns);
        }
        let event = match run.as_slice() {
            [frame] => Event::EvidenceApplied { frame: Arc::clone(frame), applied_ns: times[0], public_transport: true },
            _ => Event::EvidenceRun { frames: run.clone(), applied_ns: times },
        };
        let mut next = joined.clone();
        next.apply_committed(&event, &mut None).unwrap();
        *joined = next;
        runs += u64::from(run.len() > 1);
        frames += run.len() as u64;
        longest = longest.max(run.len());
        priced += u64::from(single.market.as_ref().is_some_and(|m| m.degraded.is_none()));
        assert_eq!(single.market, joined.market, "cut {at}");
        if runs % 500 == 1 { assert_same(single, joined, &format!("cut {at}")); compared += 1; }
    };
    for (i, hash, event, _) in records {
        if let Event::EvidenceApplied { frame, applied_ns, public_transport: true } = &event
            && frame.source == PublicStream::BookTicker.source()
            && quotes.last().is_none_or(|(last, _)| last.epoch == frame.epoch)
        {
            quotes.push((Arc::clone(frame), *applied_ns));
            continue;
        }
        close(&mut quotes, &mut single, &mut joined, i);
        for state in [&mut single, &mut joined] {
            let mut next = state.clone();
            next.apply_committed(&event, &mut None).unwrap_or_else(|e| panic!("cut {i}: {e}"));
            next.bind_model_install(&event, i, hash);
            *state = next;
        }
    }
    close(&mut quotes, &mut single, &mut joined, u64::MAX);
    assert_same(&single, &joined, "end");
    eprintln!("runs {runs}, quotes {frames}, longest {longest}, boundaries with a live market {priced}, full states compared {}", compared + 1);
    assert!(runs > 0 && priced > 0);
}

impl State {
    /// A commit of its own: copy, then the ordinary transition.
    fn apply_quotes_singly(&mut self, frame: &Arc<Frame>, applied_ns: u64) {
        let mut next = self.clone();
        next.apply_committed(&Event::EvidenceApplied {
            frame: Arc::clone(frame), applied_ns, public_transport: true,
        }, &mut None).unwrap();
        *self = next;
    }
}

const MS: u64 = 1_000_000;
/// The time one commit takes.
const TURN: u64 = 160_000;
const ORIGIN: u64 = 1_798_119_569_000 * MS;

/// A venue stream of one connection, as frames in receive order.
struct Feed {
    ns: u64,
    id: u64,
    book: u64,
    trade: u64,
    sources: BTreeMap<&'static str, u64>,
}

impl Feed {
    fn frame(&mut self, stream: PublicStream, id: u64, mut facts: Vec<Fact>, link: [Option<u64>; 2]) -> Arc<Frame> {
        let config = config();
        let sequence = self.sources.entry(stream.source()).or_default();
        *sequence += 1;
        let hash = crate::journal::hex(&<[u8; 32]>::from(<sha2::Sha256 as sha2::Digest>::digest(format!("{stream:?}{id}"))));
        facts.push(Fact::PublicObservation(PublicObservation {
            stream, epoch: 1, connection: Some(1), sampled_receive_ns: Some(self.ns), environment: Some("live".into()),
            historical: false, event_id: format!("{stream:?}:{id}"), native_sequence: Some(id),
            native_parent: link[0], first_sequence: link[1],
            event_ms: Some(self.ns / MS), transaction_ms: Some(self.ns / MS), payload_sha256: hash.clone(),
        }));
        Arc::new(Frame {
            run_id: "ETHUSDC:public:1".into(), identity: config.contract.identity, source: stream.source().into(),
            epoch: 1, sequence: *sequence, receive_ns: self.ns, wall_time_ns: self.ns,
            exchange_time_ns: Some(self.ns / MS * MS), evidence_hash: hash, facts,
        })
    }
    fn quote(&mut self, bid: i64, bid_quantity: i64, ask: i64, ask_quantity: i64) -> Arc<Frame> {
        self.ns += 30_000;
        self.id += 1;
        let ticker = crate::facts::Ticker { bid, bid_quantity, ask, ask_quantity, receive_ns: self.ns };
        self.frame(PublicStream::BookTicker, self.id, vec![Fact::Ticker(ticker)], [None; 2])
    }
    fn snapshot(&mut self) -> Arc<Frame> {
        self.ns += MS;
        let level = |price| crate::facts::Level { price, quantity: 1000 };
        let snapshot = crate::facts::Snapshot {
            epoch: 1, sequence: self.book, receive_ns: self.ns,
            bids: (0..30).map(|i| level(156_800 - i)).collect(), asks: (1..31).map(|i| level(156_800 + i)).collect(),
            coverage: crate::facts::Coverage { bid_floor: 156_771, ask_ceiling: 156_830 },
        };
        self.frame(PublicStream::DepthSnapshot, self.book, vec![Fact::BookSnapshot(snapshot)], [None; 2])
    }
    fn depth(&mut self, bid_quantity: i64) -> Arc<Frame> {
        self.ns += MS;
        let parent = self.book;
        self.book = self.id.max(self.book) + 1;
        self.id = self.book;
        let delta = crate::facts::Delta {
            epoch: 1, parent_sequence: parent, sequence: self.book, receive_ns: self.ns,
            bids: vec![crate::facts::Level { price: 156_800, quantity: bid_quantity }], asks: vec![],
        };
        self.frame(PublicStream::DepthDelta, self.book, vec![Fact::BookDelta(delta)], [Some(parent), Some(parent)])
    }
    fn trade(&mut self, side: i8, price: i64, skipped: u64) -> Arc<Frame> {
        self.ns += 10_000;
        self.trade += 1 + skipped;
        let trade = crate::facts::PublicTrade {
            trade_id: self.trade, side, price, quantity: 5, normal_quantity: Some(5), receive_ns: self.ns,
            trade_ids: Some((self.trade, self.trade)),
        };
        self.frame(PublicStream::AggregateTrade, self.trade, vec![Fact::PublicTrade(trade)], [None; 2])
    }
}

fn config() -> Config {
    let study: serde_json::Value = serde_json::from_str(include_str!("../../fixtures/public-study.json")).unwrap();
    let mut config: Config = serde_json::from_value(study["core"].clone()).unwrap();
    config.mandate.operating = None;
    config
}

fn scratch(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("mm-{name}-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    path
}

fn study(directory: &Path, name: &str) -> Engine {
    let mut engine = Engine::create(&directory.join(name), config(), 1 << 20).unwrap();
    engine.apply(Event::BindAdapter { fingerprint: "ab".repeat(32) }).unwrap();
    engine.apply(Event::BeginPublicStudy).unwrap();
    engine.set_observer(|_, _, _, _| {});
    engine
}

/// Groups of frames: the quotes of a group were queued together.
fn script() -> Vec<Vec<Arc<Frame>>> {
    let mut f = Feed { ns: ORIGIN, id: 1000, book: 1000, trade: 50, sources: BTreeMap::new() };
    vec![
        vec![f.snapshot()],
        vec![f.depth(900)],
        vec![f.quote(156_800, 900, 156_801, 1000)],
        // The mid moves away, back and away again.
        vec![f.quote(156_801, 40, 156_802, 30), f.quote(156_800, 900, 156_801, 20), f.quote(156_801, 7, 156_803, 9),
            f.quote(156_800, 900, 156_801, 1000)],
        vec![f.trade(1, 156_801, 0)],
        // Sizes only.
        vec![f.quote(156_800, 800, 156_801, 1000), f.quote(156_800, 700, 156_801, 1100), f.quote(156_800, 750, 156_801, 900)],
        vec![f.depth(750)],
        vec![f.quote(156_799, 100, 156_801, 900), f.quote(156_799, 100, 156_800, 5)],
        // A missing print, then quotes over the gap.
        vec![f.trade(-1, 156_799, 3)],
        vec![f.quote(156_799, 90, 156_800, 5), f.quote(156_798, 10, 156_800, 6), f.quote(156_799, 90, 156_800, 5)],
    ]
}

fn commit(engine: &mut Engine, group: &[Arc<Frame>], together: bool) {
    // The whole group is queued. Each frame is applied when its turn comes.
    let begin = group.last().unwrap().receive_ns.max(engine.state().clock_ns);
    let turns = group.iter().zip(1..).map(|(frame, turn)| (frame, begin + turn * TURN));
    if together && is_quotes(group) {
        let mut run = engine.begin_quotes().unwrap();
        for (frame, applied_ns) in turns {
            run.push(Arc::clone(frame), applied_ns).unwrap();
            assert_eq!(run.state().clock_ns, applied_ns, "a quote inside a run has its own apply time");
        }
        engine.commit_quotes(run).map_err(|(reason, _)| reason).unwrap();
    } else {
        for (frame, applied_ns) in turns {
            engine.apply(Event::EvidenceApplied { frame: Arc::clone(frame), applied_ns, public_transport: true }).unwrap();
        }
    }
}

fn is_quotes(group: &[Arc<Frame>]) -> bool {
    group.iter().all(|frame| frame.source == PublicStream::BookTicker.source())
}

#[test]
fn a_run_of_quotes_leaves_the_state_of_the_same_quotes_one_by_one() {
    let directory = scratch("quote-runs");
    let (mut single, mut joined) = (study(&directory, "single"), study(&directory, "joined"));
    let fsyncs = joined.journal_fsyncs();
    for (i, group) in script().iter().enumerate() {
        let before = joined.wal_sequence();
        commit(&mut single, group, false);
        commit(&mut joined, group, true);
        assert_eq!(joined.wal_sequence(), before + 1, "one record");
        assert_same(single.state(), joined.state(), &format!("group {i}"));
    }
    assert_eq!(joined.state().last_ticker.as_ref().unwrap().bid, 156_799);
    // Public evidence never rewrites the account file.
    assert_eq!(joined.journal_fsyncs(), fsyncs);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_recorded_run_replays_to_the_live_state() {
    let directory = scratch("run-tape");
    let mut live = study(&directory, "live");
    let path = directory.join("cuts.gz");
    let recorder = live.record_public_cuts(&path, 1 << 20).unwrap();
    for group in script() { commit(&mut live, &group, true); }
    let state = live.shared_state();
    drop(live);
    assert_eq!(recorder.join().unwrap().unwrap(), script().len() as u64);
    let (replayed, _) = replay_tape(&path);
    assert_same(&replayed, &state, "end");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_refused_quote_commits_nothing_of_its_run() {
    let directory = scratch("refused-run");
    let mut engine = study(&directory, "wal");
    let groups = script();
    for group in &groups[..3] { commit(&mut engine, group, true); }
    let (before, sequence) = (engine.shared_state(), engine.wal_sequence());
    let quotes = &groups[3];
    let applied_ns = quotes.last().unwrap().receive_ns.max(engine.state().clock_ns);
    let mut run = engine.begin_quotes().unwrap();
    run.push(Arc::clone(&quotes[0]), applied_ns).unwrap();
    // Its source sequence repeats the first with other evidence.
    let mut conflict = (*quotes[1]).clone();
    conflict.sequence = quotes[0].sequence;
    assert!(run.push(Arc::new(conflict), applied_ns + 1).is_err());
    let times: Vec<_> = run.into_frames().into_iter().map(|(_, at)| at).collect();
    assert_eq!(times, [applied_ns, applied_ns + 1]);
    // An apply time cannot run backwards.
    let mut run = engine.begin_quotes().unwrap();
    run.push(Arc::clone(&quotes[0]), applied_ns + 1).unwrap();
    assert!(run.push(Arc::clone(&quotes[1]), applied_ns).is_err());
    // A run on a state that is no longer current is refused whole.
    let mut stale = engine.begin_quotes().unwrap();
    stale.push(Arc::clone(&quotes[0]), applied_ns).unwrap();
    assert!(Arc::ptr_eq(&before, &engine.shared_state()));
    assert_eq!(engine.wal_sequence(), sequence);
    commit(&mut engine, quotes, true);
    assert!(engine.commit_quotes(stale).is_err());
    // Only quotes may be joined.
    let now = engine.state().clock_ns.max(groups[4][0].receive_ns);
    let mut run = engine.begin_quotes().unwrap();
    assert!(run.push(Arc::clone(&groups[4][0]), now).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_transient_cross_is_seen_inside_the_run() {
    let directory = scratch("crossed-run");
    let mut engine = study(&directory, "wal");
    let groups = script();
    for group in &groups[..3] { commit(&mut engine, group, true); }
    let mut order = Order::new(1, 20).unwrap();
    order.pending = Pending::None;
    Arc::make_mut(&mut engine.state).orders.insert(7, ManagedOrder { order, price: 156_801, generation: 0, reduce_only: false });
    let state = Arc::make_mut(&mut engine.state);
    state.order_indexes = OnceLock::new();
    state.own_displayed = OnceLock::new();
    let quotes = &groups[3];
    let now = quotes.last().unwrap().receive_ns.max(engine.state().clock_ns);
    let mut run = engine.begin_quotes().unwrap();
    let mut crossed = Vec::new();
    for frame in quotes {
        run.push(Arc::clone(frame), now).unwrap();
        crossed.push(run.state().crossed_orders(now).unwrap().len());
    }
    // Asks of 156802, 156801, 156803, 156801 against a bid at 156801.
    assert_eq!(crossed, [0, 1, 0, 1]);
    std::fs::remove_dir_all(directory).unwrap();
}
