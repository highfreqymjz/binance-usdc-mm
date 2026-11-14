//! A protocol-level Binance USDⓈ-M futures double (test builds only).
//!
//! It serves the REST endpoints the service uses on the demo REST host and
//! the public and private streams on the demo stream host, both on
//! loopback (`Double`, `ws::WsEdge`). Every signed request is verified
//! with the same fake secret from the bytes received (HMAC-SHA256 over the
//! query before `&signature=`, general-info "SIGNED Endpoint Security"),
//! and `timestamp`/`recvWindow` are checked as general-info states
//! (`timestamp < serverTime + 1000 && serverTime - timestamp <=
//! recvWindow`). Every body is a documentation example from
//! `tests/fixtures/binance` with only ids, quantities, prices, times, the
//! symbol and the margin asset substituted; see that README.
//!
//! The venue state is a minimal scripted book and account: one symbol, a
//! fixed touch, resting orders, trades, a one-way position, a settlement
//! wallet and the countdown cancel-all. Fills of resting orders happen only
//! when the test asks for them. Faults are injected per request.
//!
//! This double and the client come from the same reading of the
//! documentation: it proves our own state machine and fault handling only,
//! not the live wire format. Not verified against the live venue.
use super::{Double, Fault, Reply, Request, ws};
use crate::{Environment, Venue, auth::Credentials};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../../tests/fixtures/binance/", $name, ".json"))
    };
}
fn template(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap()
}

pub(crate) const SYMBOL: &str = "BTCUSDC";
pub(crate) const ASSET: &str = "USDC";
/// Price atoms (1 decimal), quantity atoms (3 decimals), wallet 1e-8.
const PRICE_DECIMALS: u32 = 1;
const QUANTITY_DECIMALS: u32 = 3;
const WALLET_DECIMALS: u32 = 8;
/// commissionRate.json: maker 0.0002, taker 0.0004, in 1e-4.
const MAKER_RATE: i128 = 2;
const TAKER_RATE: i128 = 4;

fn decimal(atoms: i128, decimals: u32) -> String {
    let scale = 10i128.pow(decimals);
    let sign = if atoms < 0 { "-" } else { "" };
    let a = atoms.abs();
    if decimals == 0 {
        return format!("{sign}{a}");
    }
    format!(
        "{sign}{}.{:0width$}",
        a / scale,
        a % scale,
        width = decimals as usize
    )
}
fn wall_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}
fn hmac_hex(secret: &[u8], payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
    mac.update(payload.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone)]
pub(crate) struct Order {
    pub id: u64,
    pub client_id: String,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub executed: i64,
    /// Sum of price × quantity atoms of its executions (1e-4).
    pub quote: i128,
    pub status: &'static str,
    pub kind: String,
    pub time_in_force: String,
    pub reduce_only: bool,
    pub time: u64,
    pub update_time: u64,
}
impl Order {
    pub(crate) fn open(&self) -> bool {
        matches!(self.status, "NEW" | "PARTIALLY_FILLED")
    }
}
#[derive(Debug, Clone)]
pub(crate) struct TradeRow {
    pub id: u64,
    pub order_id: u64,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub commission: i128,
    pub realized: i128,
    pub maker: bool,
    pub time: u64,
}

/// One request as the double logged it.
#[derive(Debug, Clone)]
pub(crate) struct Logged {
    pub method: String,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
    /// Wall ms at which it arrived.
    pub at_ms: u64,
    /// A signed request whose signature, key, timestamp and recvWindow
    /// were all verified; None for an unsigned one.
    pub verified: Option<bool>,
    pub status: u16,
}

/// What to do instead of, or besides, the normal answer.
#[derive(Debug, Clone)]
pub(crate) enum Inject {
    /// An error body (error.json with the code and its documented message)
    /// with this HTTP status; `Retry-After` when given. Nothing executes.
    Error {
        status: u16,
        code: i64,
        retry_after: Option<u64>,
    },
    /// HTTP status with an empty JSON object; nothing executes.
    Status(u16),
    /// The request executes (or not), the answer is cut short or reset.
    Transport { execute: bool, fault: Fault },
    /// The request executes normally and the answer is held this long.
    Late(Duration),
    /// The order named by `origClientOrderId` is filled in full as maker
    /// (its TRADE events pushed) just before the request is handled, as
    /// when an execution races a cancel or an amendment.
    FillFirst,
    /// Every open order is cancelled by the venue (its CANCELED events
    /// pushed) just before the request is handled, as when the countdown
    /// runs out between two reads of one reconciliation cycle.
    CancelAllFirst,
}
#[derive(Debug, Clone)]
struct Rule {
    method: String,
    path: String,
    times: u32,
    inject: Inject,
}

pub(crate) type WriteHook = Arc<dyn Fn(&Logged) + Send + Sync>;

/// Depth frames at given offsets from `start` instead of the regular
/// cadence (an open-loop replay of recorded arrival times).
pub(crate) struct DepthSchedule {
    pub start: std::time::Instant,
    pub offsets_ns: Arc<Vec<u64>>,
    /// Frames sent so far.
    pub next: usize,
}
/// Where a write's process is killed (`Binance::kill_at`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillMode {
    /// The write never reaches the matching engine.
    BeforeExecution,
    /// The write executes; its answer never leaves (the client is gone).
    AfterExecution,
    /// The write executes and its whole answer is sent; nothing after it
    /// (its private events included) reaches the client.
    AfterAnswer,
    /// The write never executes; instead the order it names
    /// (`origClientOrderId`) is filled this many quantity atoms as maker,
    /// as when an execution lands just as the client dies.
    FillInstead(i64),
}
/// The kill of the client process at the first `method path` write: at its
/// receipt, `snapshot` copies the client's files as they are on disk, then
/// the double is partitioned (`State::partitioned`).
pub(crate) struct KillAt {
    pub method: String,
    pub path: String,
    pub mode: KillMode,
    pub snapshot: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) struct State {
    pub key: String,
    secret: Vec<u8>,
    /// Added to the local wall clock to give the venue's clock.
    pub offset_ms: i64,
    next_order: u64,
    next_trade: u64,
    pub orders: BTreeMap<u64, Order>,
    pub trades: Vec<TradeRow>,
    pub income: Vec<Value>,
    /// Position quantity atoms (signed) and its cost (Σ price × quantity).
    pub position: i64,
    pub cost: i128,
    /// Settlement wallet, 1e-8.
    pub wallet: i128,
    pub bid: i64,
    pub ask: i64,
    pub mark: i64,
    /// Countdown cancel-all: (deadline ms, countdown ms).
    pub countdown: Option<(u64, u64)>,
    /// Countdown expiries that cancelled orders.
    pub countdown_fired: u32,
    listen_key: Option<String>,
    private: Vec<mpsc::Sender<String>>,
    /// Bumped to end every private connection.
    pub private_generation: u64,
    pub depth_sequence: u64,
    /// A post-only order that rests is filled in full as maker right after
    /// it is accepted (its NEW event, then the TRADE).
    pub fill_on_accept: bool,
    /// When not empty: a post-only order that rests is filled as maker in
    /// these quantity parts (atoms) right after it is accepted, one TRADE
    /// event each (a partial fill, then the rest).
    pub accept_parts: Vec<i64>,
    /// The private events of this many next executions are not pushed: the
    /// user data stream loses those deltas (history still has them).
    pub drop_fill_events: u32,
    /// Each execution also pushes a TRADE_LITE before its
    /// ORDER_TRADE_UPDATE: the same trade twice on the user data stream.
    pub trade_lite: bool,
    /// Income history answers are padded with zero TRANSFER rows to exactly
    /// the requested `limit`: every page is a full page.
    pub full_income_pages: bool,
    /// Listen-key keepalive interval the test's stream worker uses
    /// (`Tuning::listen_key_renewal`); None keeps the service's.
    pub listen_key_renewal_ms: Option<u64>,
    /// When set, every answer carries `X-MBX-ORDER-COUNT-10S` with this
    /// value: the venue reports the account's ten-second order count.
    pub order_count_10s: Option<u64>,
    /// Interval of the book ticker, aggregate trade and mark frames.
    pub ticker_every_ms: u64,
    /// The reference instrument's stream (`/public/stream?streams=<other
    /// symbol>@bookTicker`): its quote is the double's book shifted by this
    /// many price atoms, every 100 ms; `reference_down` ends every reference
    /// connection and refuses new ones.
    pub reference_offset: i64,
    pub reference_down: bool,
    /// Depth snapshots still to answer stale: `lastUpdateId` five updates
    /// behind the stream, as a lagging REST cache would.
    pub stale_snapshots: u32,
    /// Interval of the depth frames (50 ms unless a test sets another).
    pub depth_every_ms: u64,
    /// Wall ms at which each depth frame was written.
    pub depth_sent_ms: Vec<u64>,
    /// When set, depth frames follow it (`DepthSchedule`).
    pub depth_schedule: Option<DepthSchedule>,
    /// When set, every REST answer without another fault is held this long
    /// before it is written: a slow host (CPU-starved client and server).
    pub rest_latency: Option<Duration>,
    /// Last public aggregate trade id.
    aggregate_trade: u64,
    rules: VecDeque<Rule>,
    /// The client process is gone (killed): every REST request is reset
    /// unexecuted and unlogged, every stream connection ends and none is
    /// accepted, until a test clears it for the restarted client.
    pub partitioned: bool,
    /// A kill at a write (`KillAt`), taken once.
    pub kill_at: Option<KillAt>,
    /// With `trade_lite`: an execution pushes only its TRADE_LITE; its
    /// ORDER_TRADE_UPDATE (the one with the fee) and ACCOUNT_UPDATE are
    /// held back here, never sent.
    pub hold_after_lite: bool,
    pub held: Vec<String>,
    /// Called on receipt of every verified write (order placement, cancel,
    /// amendment, countdown), before it is answered or executed.
    pub on_write: Option<WriteHook>,
    pub log: Vec<Logged>,
    weight: u64,
    order_count: u64,
}

pub(crate) struct Binance {
    pub state: Arc<Mutex<State>>,
    pub rest: Double,
    pub ws: ws::WsEdge,
    secret: Vec<u8>,
}

impl Binance {
    /// A flat, idle account holding `wallet` (1e-8 USDC), with fresh fake
    /// credentials. The touch is 99.5 / 100.5 and the mark 100.0.
    pub fn start(wallet: i128) -> Arc<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seed = format!(
            "{:?}{}{}",
            SystemTime::now(),
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let digest = crate::hash(seed.as_bytes());
        let key = format!("fake-{}", &digest[..32]);
        let secret = digest.as_bytes()[32..].to_vec();
        let state = Arc::new(Mutex::new(State {
            key,
            secret: secret.clone(),
            offset_ms: 0,
            next_order: 8_000_000_001,
            next_trade: 900_000_001,
            orders: BTreeMap::new(),
            trades: vec![],
            income: vec![],
            position: 0,
            cost: 0,
            wallet,
            bid: 995,
            ask: 1005,
            mark: 1000,
            countdown: None,
            countdown_fired: 0,
            listen_key: None,
            private: vec![],
            private_generation: 0,
            depth_sequence: 1_000,
            ticker_every_ms: 1_000,
            reference_offset: 20,
            reference_down: false,
            stale_snapshots: 0,
            depth_every_ms: 50,
            depth_sent_ms: vec![],
            depth_schedule: None,
            rest_latency: None,
            fill_on_accept: false,
            accept_parts: vec![],
            drop_fill_events: 0,
            trade_lite: false,
            full_income_pages: false,
            listen_key_renewal_ms: None,
            order_count_10s: None,
            aggregate_trade: 5_933_014,
            rules: VecDeque::new(),
            partitioned: false,
            kill_at: None,
            hold_after_lite: false,
            held: vec![],
            on_write: None,
            log: vec![],
            weight: 0,
            order_count: 0,
        }));
        let rest_state = state.clone();
        let rest = Double::start(
            Venue::Binance,
            Arc::new(move |request| handle(&rest_state, request)),
        );
        let ws_state = state.clone();
        let ws = ws::WsEdge::start(
            "demo-fstream.binance.com",
            Arc::new(move |path| route(&ws_state, path)),
        );
        Arc::new(Self {
            state,
            rest,
            ws,
            secret,
        })
    }
    /// The account's fake credentials (never from the environment).
    pub fn credentials(&self) -> Credentials {
        Credentials::new(self.state.lock().unwrap().key.clone(), self.secret.clone()).unwrap()
    }
    pub fn client(&self, timeout: Duration, maximum: usize) -> crate::rest::Client {
        self.rest.client(Environment::Demo, timeout, maximum)
    }
    /// Answers the next `times` requests to `method path` with `inject`.
    pub fn inject(&self, method: &str, path: &str, times: u32, inject: Inject) {
        self.state.lock().unwrap().rules.push_back(Rule {
            method: method.into(),
            path: path.into(),
            times,
            inject,
        });
    }
    pub fn log(&self) -> Vec<Logged> {
        self.state.lock().unwrap().log.clone()
    }
    /// Requests whose path is `path`.
    pub fn count(&self, method: &str, path: &str) -> usize {
        self.log()
            .iter()
            .filter(|l| l.method == method && l.path == path)
            .count()
    }
    /// Ends every private connection (as a dropped connection).
    pub fn drop_private(&self) {
        self.state.lock().unwrap().private_generation += 1;
    }
    pub fn set_on_write(&self, hook: WriteHook) {
        self.state.lock().unwrap().on_write = Some(hook);
    }
    pub fn verified_all_signed(&self) -> bool {
        self.log().iter().all(|l| l.verified != Some(false))
    }
    /// The documented MARGIN_CALL event for this account's position.
    pub fn margin_call(&self) {
        let mut s = self.state.lock().unwrap();
        let mut v = template(fixture!("MARGIN_CALL"));
        v["E"] = json!(s.now_ms());
        v["cw"] = json!(decimal(s.wallet, WALLET_DECIMALS));
        let p = &mut v["p"][0];
        p["s"] = json!(SYMBOL);
        p["ps"] = json!("BOTH");
        p["pa"] = json!(decimal(s.position.into(), QUANTITY_DECIMALS));
        p["mt"] = json!("ISOLATED");
        p["mp"] = json!(decimal(s.mark.into(), PRICE_DECIMALS));
        let event = v.to_string();
        s.push(event);
    }
    /// An order placed on the account by someone else (e.g. by hand on the
    /// web site): a resting limit order with a foreign client id, its NEW
    /// event pushed.
    pub fn external_order(&self, side: i8, price: i64, quantity: i64) {
        let mut s = self.state.lock().unwrap();
        let now = s.now_ms();
        let id = s.next_order;
        s.next_order += 1;
        let order = Order {
            id,
            client_id: format!("web_{id}"),
            side,
            price,
            quantity,
            executed: 0,
            quote: 0,
            status: "NEW",
            kind: "LIMIT".into(),
            time_in_force: "GTC".into(),
            reduce_only: false,
            time: now,
            update_time: now,
        };
        s.orders.insert(id, order.clone());
        let event = s.order_event(&order, "NEW", None);
        s.push(event);
    }
    /// Executes `quantity` atoms (at most the rest) of our resting order on
    /// `side` as maker, its TRADE pushed: a fill the test decides on.
    /// Returns the order's id, None without such an order.
    pub fn fill_resting(&self, side: i8, quantity: i64) -> Option<u64> {
        let mut s = self.state.lock().unwrap();
        let (id, rest) = s
            .orders
            .values()
            .find(|o| o.client_id.starts_with("mm") && o.side == side && o.open())
            .map(|o| (o.id, o.quantity - o.executed))?;
        s.execute(id, quantity.min(rest), true, true);
        Some(id)
    }
    /// Kills the client now: `snapshot` copies its files as they are on
    /// disk at this instant, then the double is partitioned from it.
    pub fn kill_now(&self, snapshot: &dyn Fn()) {
        let mut s = self.state.lock().unwrap();
        snapshot();
        s.partitioned = true;
    }
    /// The restarted client may connect again.
    pub fn heal(&self) {
        self.state.lock().unwrap().partitioned = false;
    }
    /// Every stream connection reads and writes only at wall-clock
    /// multiples of `ms` (`ws::WsEdge::grid_ms`): inbound frames arrive in
    /// bursts with quiet gaps. Formerly needed because any record revoked
    /// an order write not yet at its socket; now such a write is only
    /// rechecked (`Driver::revalidate_pending`). Records are not dropped,
    /// only bunched.
    pub fn quiet_bursts(&self, ms: u64) {
        self.ws
            .grid_ms
            .store(ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl State {
    pub fn now_ms(&self) -> u64 {
        u64::try_from(i64::try_from(wall_ms()).unwrap() + self.offset_ms).unwrap()
    }
    fn push(&mut self, frame: String) {
        self.private.retain(|tx| tx.send(frame.clone()).is_ok());
    }
    fn order_event(&self, o: &Order, execution: &str, last: Option<&TradeRow>) -> String {
        let mut v = template(fixture!("ORDER_TRADE_UPDATE"));
        let now = self.now_ms();
        v["E"] = json!(now);
        v["T"] = json!(now);
        let e = &mut v["o"];
        e["s"] = json!(SYMBOL);
        e["c"] = json!(o.client_id);
        e["S"] = json!(if o.side > 0 { "BUY" } else { "SELL" });
        e["o"] = json!(o.kind);
        e["f"] = json!(o.time_in_force);
        e["q"] = json!(decimal(o.quantity.into(), QUANTITY_DECIMALS));
        e["p"] = json!(decimal(o.price.into(), PRICE_DECIMALS));
        e["ap"] = json!(average(o));
        e["sp"] = json!("0");
        e["x"] = json!(execution);
        e["X"] = json!(o.status);
        e["i"] = json!(o.id);
        e["z"] = json!(decimal(o.executed.into(), QUANTITY_DECIMALS));
        e["N"] = json!(ASSET);
        e["T"] = json!(now);
        e["R"] = json!(o.reduce_only);
        e["wt"] = json!("CONTRACT_PRICE");
        e["ot"] = json!(o.kind);
        e["ps"] = json!("BOTH");
        e["cp"] = json!(false);
        e["AP"] = json!("0");
        e["cr"] = json!("0");
        e["V"] = json!("EXPIRE_MAKER");
        e["pm"] = json!("NONE");
        match last {
            Some(t) => {
                e["l"] = json!(decimal(t.quantity.into(), QUANTITY_DECIMALS));
                e["L"] = json!(decimal(t.price.into(), PRICE_DECIMALS));
                e["n"] = json!(decimal(t.commission, WALLET_DECIMALS));
                e["t"] = json!(t.id);
                e["m"] = json!(t.maker);
                e["rp"] = json!(decimal(t.realized, WALLET_DECIMALS));
            }
            None => {
                e["l"] = json!("0");
                e["L"] = json!("0");
                e["n"] = json!("0");
                e["t"] = json!(0);
                e["m"] = json!(false);
                e["rp"] = json!("0");
            }
        }
        v.to_string()
    }
    fn account_event(&self) -> String {
        let mut v = template(fixture!("ACCOUNT_UPDATE"));
        let now = self.now_ms();
        v["E"] = json!(now);
        v["T"] = json!(now);
        let a = &mut v["a"];
        let mut balance = a["B"][0].clone();
        balance["a"] = json!(ASSET);
        balance["wb"] = json!(decimal(self.wallet, WALLET_DECIMALS));
        balance["cw"] = json!(decimal(self.wallet, WALLET_DECIMALS));
        balance["bc"] = json!("0");
        a["B"] = json!([balance]);
        let mut position = a["P"][0].clone();
        position["s"] = json!(SYMBOL);
        position["pa"] = json!(decimal(self.position.into(), QUANTITY_DECIMALS));
        position["ep"] = json!(self.entry());
        position["bep"] = json!(self.entry());
        position["cr"] = json!("0");
        position["up"] = json!("0");
        position["iw"] = json!("0");
        position["ps"] = json!("BOTH");
        a["P"] = json!([position]);
        a["S"] = json!(SYMBOL);
        v.to_string()
    }
    /// Average entry price, 8 decimals (cost / quantity).
    fn entry(&self) -> String {
        if self.position == 0 {
            return "0.0".into();
        }
        // cost is 1e-4 USDC; quantity 1e-3 BTC: price = cost*1e7/q in 1e-8.
        decimal(
            self.cost * 10_000_000 / i128::from(self.position.abs()),
            WALLET_DECIMALS,
        )
    }
    /// Books an execution of `quantity` atoms of order `id` at its price.
    fn execute(&mut self, id: u64, quantity: i64, maker: bool, push: bool) {
        let now = self.now_ms();
        let trade_id = self.next_trade;
        self.next_trade += 1;
        let (side, price) = {
            let o = &self.orders[&id];
            (o.side, o.price)
        };
        let notional = i128::from(price) * i128::from(quantity); // 1e-4
        let commission = notional * if maker { MAKER_RATE } else { TAKER_RATE }; // 1e-8
        // Realized PnL of the part that closes the position, at average cost.
        let signed = i128::from(side) * i128::from(quantity);
        let position = i128::from(self.position);
        let mut realized = 0i128;
        if position != 0 && position.signum() != signed.signum() {
            let closing = signed.abs().min(position.abs());
            let cost_closed = self.cost * closing / position.abs();
            // Long closed by a sell: proceeds − cost; short: cost − proceeds.
            let proceeds = i128::from(price) * closing;
            realized = (proceeds - cost_closed) * position.signum() * 10_000;
            self.cost -= cost_closed;
            let opened = signed.abs() - closing;
            self.cost += i128::from(price) * opened;
        } else {
            self.cost += notional;
        }
        self.position += i64::from(side) * quantity;
        if self.position == 0 {
            self.cost = 0;
        }
        self.wallet += realized - commission;
        let row = TradeRow {
            id: trade_id,
            order_id: id,
            side,
            price,
            quantity,
            commission,
            realized,
            maker,
            time: now,
        };
        self.trades.push(row.clone());
        let mut income = template(fixture!("income"))[1].clone();
        income["symbol"] = json!(SYMBOL);
        income["income"] = json!(decimal(-commission, WALLET_DECIMALS));
        income["asset"] = json!(ASSET);
        income["time"] = json!(now);
        income["tranId"] = json!(trade_id + 7_000_000_000);
        income["tradeId"] = json!(trade_id.to_string());
        self.income.push(income);
        if realized != 0 {
            let mut pnl = template(fixture!("income"))[1].clone();
            pnl["symbol"] = json!(SYMBOL);
            pnl["incomeType"] = json!("REALIZED_PNL");
            pnl["info"] = json!("REALIZED_PNL");
            pnl["income"] = json!(decimal(realized, WALLET_DECIMALS));
            pnl["asset"] = json!(ASSET);
            pnl["time"] = json!(now);
            pnl["tranId"] = json!(trade_id + 8_000_000_000);
            pnl["tradeId"] = json!(trade_id.to_string());
            self.income.push(pnl);
        }
        let o = self.orders.get_mut(&id).unwrap();
        o.executed += quantity;
        o.quote += notional;
        o.update_time = now;
        o.status = if o.executed == o.quantity {
            "FILLED"
        } else {
            "PARTIALLY_FILLED"
        };
        if push && self.drop_fill_events > 0 {
            self.drop_fill_events -= 1;
        } else if push {
            let o = self.orders[&id].clone();
            if self.trade_lite {
                let lite = self.trade_lite_event(&o, &row);
                self.push(lite);
            }
            let event = self.order_event(&o, "TRADE", Some(&row));
            let account = self.account_event();
            if self.trade_lite && self.hold_after_lite {
                self.held.push(event);
                self.held.push(account);
            } else {
                self.push(event);
                self.push(account);
            }
        }
    }
    /// TRADE_LITE of one execution (fewer fields, no fee).
    fn trade_lite_event(&self, o: &Order, t: &TradeRow) -> String {
        let mut v = template(fixture!("TRADE_LITE"));
        let now = self.now_ms();
        v["E"] = json!(now);
        v["T"] = json!(now);
        v["s"] = json!(SYMBOL);
        v["q"] = json!(decimal(o.quantity.into(), QUANTITY_DECIMALS));
        v["p"] = json!(decimal(o.price.into(), PRICE_DECIMALS));
        v["m"] = json!(t.maker);
        v["c"] = json!(o.client_id);
        v["S"] = json!(if o.side > 0 { "BUY" } else { "SELL" });
        v["L"] = json!(decimal(t.price.into(), PRICE_DECIMALS));
        v["l"] = json!(decimal(t.quantity.into(), QUANTITY_DECIMALS));
        v["t"] = json!(t.id);
        v["i"] = json!(o.id);
        v.to_string()
    }
    fn cancel_all(&mut self, push: bool) {
        let now = self.now_ms();
        let open: Vec<u64> = self
            .orders
            .values()
            .filter(|o| o.open())
            .map(|o| o.id)
            .collect();
        for id in open {
            let o = self.orders.get_mut(&id).unwrap();
            o.status = "CANCELED";
            o.update_time = now;
            if push {
                let o = o.clone();
                let event = self.order_event(&o, "CANCELED", None);
                self.push(event);
            }
        }
    }
    fn tick(&mut self) {
        if let Some((deadline, _)) = self.countdown
            && self.now_ms() >= deadline
        {
            self.cancel_all(true);
            self.countdown = None;
            self.countdown_fired += 1;
        }
    }
}

fn average(o: &Order) -> String {
    if o.executed == 0 {
        return "0".into();
    }
    // quote 1e-4 / quantity 1e-3 → price; 8 decimals.
    decimal(
        o.quote * 10_000_000 / i128::from(o.executed),
        WALLET_DECIMALS,
    )
}
fn order_body(raw: &str, o: &Order) -> Value {
    let mut v = template(raw);
    let fields: [(&str, Value); 17] = [
        ("clientOrderId", json!(o.client_id)),
        (
            "cumQty",
            json!(decimal(o.executed.into(), QUANTITY_DECIMALS)),
        ),
        (
            "executedQty",
            json!(decimal(o.executed.into(), QUANTITY_DECIMALS)),
        ),
        ("orderId", json!(o.id)),
        (
            "origQty",
            json!(decimal(o.quantity.into(), QUANTITY_DECIMALS)),
        ),
        ("origType", json!(o.kind)),
        ("price", json!(decimal(o.price.into(), PRICE_DECIMALS))),
        ("reduceOnly", json!(o.reduce_only)),
        ("side", json!(if o.side > 0 { "BUY" } else { "SELL" })),
        ("positionSide", json!("BOTH")),
        ("status", json!(o.status)),
        ("stopPrice", json!("0")),
        ("symbol", json!(SYMBOL)),
        ("timeInForce", json!(o.time_in_force)),
        ("type", json!(o.kind)),
        ("updateTime", json!(o.update_time)),
        ("goodTillDate", json!(0)),
    ];
    let object = v.as_object_mut().unwrap();
    for (name, value) in fields {
        if object.contains_key(name) {
            object.insert(name.into(), value);
        }
    }
    for (name, value) in [
        ("avgPrice", json!(average(o))),
        ("cumQuote", json!(decimal(o.quote, 4))),
        ("time", json!(o.time)),
        ("pair", json!(SYMBOL)),
    ] {
        if object.contains_key(name) {
            object.insert(name.into(), value);
        }
    }
    // Only a trailing stop carries these.
    object.remove("activatePrice");
    object.remove("priceRate");
    v
}
fn error(status: u16, code: i64) -> Reply {
    let messages: Value = template(fixture!("errorMessages"));
    let mut v = template(fixture!("error"));
    v["code"] = json!(code);
    v["msg"] = messages[code.to_string()].clone();
    assert!(v["msg"].is_string(), "no documented message for {code}");
    Reply::json(status, v.to_string())
}
fn ok(v: Value) -> Reply {
    Reply::json(200, v.to_string())
}

fn parameters(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}
fn signed(path: &str) -> bool {
    !matches!(
        path,
        "/fapi/v1/time"
            | "/fapi/v1/exchangeInfo"
            | "/fapi/v1/depth"
            | "/fapi/v1/premiumIndex"
            | "/fapi/v1/listenKey"
    )
}

fn handle(state: &Mutex<State>, request: &Request) -> Reply {
    let mut s = state.lock().unwrap();
    s.tick();
    if s.partitioned {
        // The killed client's requests never reach the venue.
        return Reply::json(200, "{}").with_fault(Fault::Reset);
    }
    s.weight += 1;
    let at_ms = wall_ms();
    let parameters = parameters(&request.query);
    let mut entry = Logged {
        method: request.method.clone(),
        path: request.path.clone(),
        parameters: parameters.clone(),
        at_ms,
        verified: None,
        status: 0,
    };
    let mut reply = (|| {
        // Authentication first, as the venue would.
        if (signed(&request.path) || request.path == "/fapi/v1/listenKey")
            && request.headers.get("x-mbx-apikey") != Some(&s.key)
        {
            entry.verified = Some(false);
            return error(401, -1022);
        }
        if signed(&request.path) {
            let Some((payload, signature)) = request.query.rsplit_once("&signature=") else {
                entry.verified = Some(false);
                return error(400, -1022);
            };
            if hmac_hex(&s.secret, payload) != signature {
                entry.verified = Some(false);
                return error(400, -1022);
            }
            let window: u64 = parameters
                .get("recvWindow")
                .and_then(|w| w.parse().ok())
                .unwrap_or(5_000);
            let Some(timestamp) = parameters
                .get("timestamp")
                .and_then(|t| t.parse::<u64>().ok())
            else {
                entry.verified = Some(false);
                return error(400, -1022);
            };
            entry.verified = Some(true);
            let server = s.now_ms();
            if !(timestamp < server + 1_000 && server.saturating_sub(timestamp) <= window) {
                return error(400, -1021);
            }
        }
        let write = matches!(
            (request.method.as_str(), request.path.as_str()),
            ("POST" | "PUT" | "DELETE", "/fapi/v1/order") | ("POST", "/fapi/v1/countdownCancelAll")
        );
        if write && let Some(hook) = s.on_write.clone() {
            hook(&entry);
        }
        if write
            && s.kill_at
                .as_ref()
                .is_some_and(|k| k.method == request.method && k.path == request.path)
        {
            let kill = s.kill_at.take().unwrap();
            (kill.snapshot)();
            s.partitioned = true;
            return match kill.mode {
                KillMode::BeforeExecution => Reply::json(200, "{}").with_fault(Fault::Reset),
                KillMode::AfterExecution => {
                    answer(&mut s, request, &parameters, true).with_fault(Fault::Reset)
                }
                KillMode::AfterAnswer => answer(&mut s, request, &parameters, true),
                KillMode::FillInstead(quantity) => {
                    let client = parameters
                        .get("origClientOrderId")
                        .cloned()
                        .unwrap_or_default();
                    let open = s
                        .orders
                        .values()
                        .find(|o| o.client_id == client && o.open())
                        .map(|o| o.id);
                    if let Some(id) = open {
                        s.execute(id, quantity, true, true);
                    }
                    Reply::json(200, "{}").with_fault(Fault::Reset)
                }
            };
        }
        let rule = s
            .rules
            .iter()
            .position(|r| r.method == request.method && r.path == request.path);
        let inject = rule.map(|i| {
            let rule = &mut s.rules[i];
            rule.times -= 1;
            let inject = rule.inject.clone();
            if rule.times == 0 {
                s.rules.remove(i);
            }
            inject
        });
        match inject {
            None => answer(&mut s, request, &parameters, true),
            Some(Inject::Error {
                status,
                code,
                retry_after,
            }) => {
                let mut r = error(status, code);
                if let Some(seconds) = retry_after {
                    r.headers.push(("retry-after".into(), seconds.to_string()));
                }
                r
            }
            Some(Inject::Status(status)) => Reply::json(status, "{}"),
            Some(Inject::Transport { execute, fault }) => {
                let r = if execute {
                    answer(&mut s, request, &parameters, true)
                } else {
                    Reply::json(200, "{}")
                };
                r.with_fault(fault)
            }
            Some(Inject::Late(hold)) => {
                answer(&mut s, request, &parameters, true).with_fault(Fault::Delayed(hold))
            }
            Some(Inject::FillFirst) => {
                let client = parameters
                    .get("origClientOrderId")
                    .cloned()
                    .unwrap_or_default();
                let open = s
                    .orders
                    .values()
                    .find(|o| o.client_id == client && o.open())
                    .map(|o| (o.id, o.quantity - o.executed));
                if let Some((id, rest)) = open {
                    s.execute(id, rest, true, true);
                }
                answer(&mut s, request, &parameters, true)
            }
            Some(Inject::CancelAllFirst) => {
                s.cancel_all(true);
                answer(&mut s, request, &parameters, true)
            }
        }
    })();
    if let (Some(hold), Fault::Whole) = (s.rest_latency, &reply.fault) {
        reply.fault = Fault::Delayed(hold);
    }
    entry.status = reply.status;
    s.log.push(entry);
    reply
        .headers
        .push(("x-mbx-used-weight-1m".into(), s.weight.to_string()));
    if let Some(count) = s.order_count_10s {
        reply
            .headers
            .push(("x-mbx-order-count-10s".into(), count.to_string()));
    }
    if request.path == "/fapi/v1/order" && request.method != "GET" {
        s.order_count += 1;
        reply
            .headers
            .push(("x-mbx-order-count-1m".into(), s.order_count.to_string()));
    }
    reply
}

/// The venue's normal answer; `push` emits the private events it causes.
fn answer(s: &mut State, request: &Request, p: &BTreeMap<String, String>, push: bool) -> Reply {
    let now = s.now_ms();
    let window = |rows: Vec<Value>, field: &str| -> Vec<Value> {
        let start: u64 = p.get("startTime").and_then(|v| v.parse().ok()).unwrap_or(0);
        let end: u64 = p
            .get("endTime")
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX);
        rows.into_iter()
            .filter(|r| (start..=end).contains(&r[field].as_u64().unwrap_or(0)))
            .collect()
    };
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/fapi/v1/time") => {
            let mut v = template(fixture!("serverTime"));
            v["serverTime"] = json!(now);
            ok(v)
        }
        ("GET", "/fapi/v1/exchangeInfo") => {
            let mut v = template(fixture!("exchangeInfo"));
            v["serverTime"] = json!(now);
            let symbol = &mut v["symbols"][0];
            symbol["symbol"] = json!(SYMBOL);
            symbol["pair"] = json!(SYMBOL);
            symbol["baseAsset"] = json!("BTC");
            symbol["quoteAsset"] = json!(ASSET);
            symbol["marginAsset"] = json!(ASSET);
            symbol["pricePrecision"] = json!(PRICE_DECIMALS);
            symbol["quantityPrecision"] = json!(QUANTITY_DECIMALS);
            // The binding's rules: tick 0.5, step 0.001, quantity 0.001 to
            // 100, minimum price 0.5, no maximum, no minimum notional.
            for filter in symbol["filters"].as_array_mut().unwrap() {
                match filter["filterType"].as_str().unwrap() {
                    "PRICE_FILTER" => {
                        filter["maxPrice"] = json!("0");
                        filter["minPrice"] = json!("0.5");
                        filter["tickSize"] = json!("0.5");
                    }
                    "LOT_SIZE" | "MARKET_LOT_SIZE" => {
                        filter["maxQty"] = json!("100");
                        filter["minQty"] = json!("0.001");
                        filter["stepSize"] = json!("0.001");
                    }
                    "MIN_NOTIONAL" => filter["notional"] = json!("0"),
                    _ => {}
                }
            }
            ok(v)
        }
        ("GET", "/fapi/v1/depth") => {
            let mut v = template(fixture!("depthSnapshot"));
            let stale = if s.stale_snapshots > 0 {
                s.stale_snapshots -= 1;
                5
            } else {
                0
            };
            v["lastUpdateId"] = json!(s.depth_sequence - stale);
            v["E"] = json!(now);
            v["T"] = json!(now);
            v["bids"] = json!([[decimal(s.bid.into(), PRICE_DECIMALS), "1.000"]]);
            v["asks"] = json!([[decimal(s.ask.into(), PRICE_DECIMALS), "1.000"]]);
            ok(v)
        }
        ("GET", "/fapi/v1/premiumIndex") => {
            let mut v = template(fixture!("premiumIndex"));
            v["symbol"] = json!(SYMBOL);
            v["markPrice"] = json!(decimal(s.mark.into(), PRICE_DECIMALS));
            v["indexPrice"] = json!(decimal(s.mark.into(), PRICE_DECIMALS));
            v["estimatedSettlePrice"] = json!(decimal(s.mark.into(), PRICE_DECIMALS));
            v["time"] = json!(now);
            ok(v)
        }
        ("POST", "/fapi/v1/listenKey") => {
            let key = crate::hash(format!("listen{now}{}", s.key).as_bytes());
            let mut v = template(fixture!("listenKey"));
            v["listenKey"] = json!(key);
            s.listen_key = Some(key);
            ok(v)
        }
        ("PUT", "/fapi/v1/listenKey") => match &s.listen_key {
            Some(key) => {
                let mut v = template(fixture!("listenKeyKeepalive"));
                v["listenKey"] = json!(key);
                ok(v)
            }
            None => error(400, -1125),
        },
        ("GET", "/fapi/v1/accountConfig") => {
            let mut v = template(fixture!("accountConfig"));
            // One-way position mode (the example account is in hedge mode).
            v["dualSidePosition"] = json!(false);
            v["updateTime"] = json!(now);
            ok(v)
        }
        ("GET", "/fapi/v1/symbolConfig") => {
            let mut v = template(fixture!("symbolConfig"));
            v[0]["symbol"] = json!(SYMBOL);
            // The binding requires isolated margin (the example is crossed).
            v[0]["marginType"] = json!("ISOLATED");
            ok(v)
        }
        ("GET", "/fapi/v1/commissionRate") => {
            let mut v = template(fixture!("commissionRate"));
            v["symbol"] = json!(SYMBOL);
            ok(v)
        }
        ("GET", "/fapi/v3/account") => {
            let mut v = template(fixture!("account_v3_single_asset"));
            let wallet = decimal(s.wallet, WALLET_DECIMALS);
            for field in [
                "totalWalletBalance",
                "totalMarginBalance",
                "totalCrossWalletBalance",
                "availableBalance",
                "maxWithdrawAmount",
            ] {
                v[field] = json!(wallet);
            }
            let usdc = v["assets"][1].clone();
            let mut usdc = usdc;
            for field in [
                "walletBalance",
                "marginBalance",
                "crossWalletBalance",
                "availableBalance",
                "maxWithdrawAmount",
            ] {
                usdc[field] = json!(wallet);
            }
            usdc["updateTime"] = json!(now);
            v["assets"] = json!([usdc]);
            v["positions"] = if s.position == 0 {
                json!([])
            } else {
                let mut row = template(fixture!("account_v3_single_asset"))["positions"][0].clone();
                row["symbol"] = json!(SYMBOL);
                row["positionAmt"] = json!(decimal(s.position.into(), QUANTITY_DECIMALS));
                row["updateTime"] = json!(now);
                json!([row])
            };
            ok(v)
        }
        ("GET", "/fapi/v3/positionRisk") => {
            // "only symbol that has position or open orders will be returned"
            if s.position == 0 && !s.orders.values().any(Order::open) {
                return ok(json!([]));
            }
            let mut v = template(fixture!("positionRisk_v3_one_way"));
            let row = &mut v[0];
            row["symbol"] = json!(SYMBOL);
            row["marginAsset"] = json!(ASSET);
            row["positionAmt"] = json!(decimal(s.position.into(), QUANTITY_DECIMALS));
            row["entryPrice"] = json!(s.entry());
            row["breakEvenPrice"] = json!(s.entry());
            row["markPrice"] = json!(decimal(s.mark.into(), PRICE_DECIMALS));
            row["updateTime"] = json!(now);
            ok(v)
        }
        ("GET", "/fapi/v1/openOrders") => {
            let row = template(fixture!("openOrders"))[0].to_string();
            ok(Value::Array(
                s.orders
                    .values()
                    .filter(|o| o.open())
                    .map(|o| order_body(&row, o))
                    .collect(),
            ))
        }
        ("GET", "/fapi/v1/allOrders") => {
            let row = template(fixture!("allOrders"))[0].to_string();
            let from: u64 = p.get("orderId").and_then(|v| v.parse().ok()).unwrap_or(0);
            let rows = s
                .orders
                .values()
                .filter(|o| o.id >= from)
                .map(|o| order_body(&row, o))
                .collect();
            ok(Value::Array(window(rows, "time")))
        }
        ("GET", "/fapi/v1/userTrades") => {
            let template = template(fixture!("userTrades"))[0].clone();
            let from: u64 = p.get("fromId").and_then(|v| v.parse().ok()).unwrap_or(0);
            let rows = s
                .trades
                .iter()
                .filter(|t| t.id >= from)
                .map(|t| {
                    let mut v = template.clone();
                    v["buyer"] = json!(t.side > 0);
                    v["commission"] = json!(decimal(t.commission, WALLET_DECIMALS));
                    v["commissionAsset"] = json!(ASSET);
                    v["id"] = json!(t.id);
                    v["maker"] = json!(t.maker);
                    v["orderId"] = json!(t.order_id);
                    v["price"] = json!(decimal(t.price.into(), PRICE_DECIMALS));
                    v["qty"] = json!(decimal(t.quantity.into(), QUANTITY_DECIMALS));
                    v["quoteQty"] = json!(decimal(i128::from(t.price) * i128::from(t.quantity), 4));
                    v["marginAsset"] = json!(ASSET);
                    v["realizedPnl"] = json!(decimal(t.realized, WALLET_DECIMALS));
                    v["side"] = json!(if t.side > 0 { "BUY" } else { "SELL" });
                    v["positionSide"] = json!("BOTH");
                    v["symbol"] = json!(SYMBOL);
                    v["pair"] = json!(SYMBOL);
                    v["time"] = json!(t.time);
                    v
                })
                .collect();
            ok(Value::Array(window(rows, "time")))
        }
        ("GET", "/fapi/v1/income") => {
            let mut rows = window(s.income.clone(), "time");
            if s.full_income_pages {
                let limit: usize = p.get("limit").and_then(|v| v.parse().ok()).unwrap_or(100);
                let at: u64 = p
                    .get("startTime")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(now);
                let mut padding = template(fixture!("income"))[0].clone();
                padding["income"] = json!("0.00000000");
                padding["asset"] = json!(ASSET);
                padding["time"] = json!(at);
                for k in rows.len()..limit {
                    padding["tranId"] = json!(5_000_000_000u64 + k as u64);
                    rows.push(padding.clone());
                }
            }
            ok(Value::Array(rows))
        }
        ("GET", "/fapi/v1/order") => {
            let client = p.get("origClientOrderId").cloned().unwrap_or_default();
            match s.orders.values().find(|o| o.client_id == client) {
                Some(o) => ok(order_body(fixture!("queryOrder"), o)),
                None => error(400, -2013),
            }
        }
        ("POST", "/fapi/v1/countdownCancelAll") => {
            let countdown: u64 = p
                .get("countdownTime")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            s.countdown = (countdown > 0).then(|| (now + countdown, countdown));
            let mut v = template(fixture!("countdownCancelAll"));
            v["symbol"] = json!(SYMBOL);
            v["countdownTime"] = json!(countdown.to_string());
            ok(v)
        }
        ("POST", "/fapi/v1/order") => new_order(s, p, push),
        ("DELETE", "/fapi/v1/order") => {
            let client = p.get("origClientOrderId").cloned().unwrap_or_default();
            let Some(id) = s
                .orders
                .values()
                .find(|o| o.client_id == client && o.open())
                .map(|o| o.id)
            else {
                return error(400, -2011);
            };
            let o = s.orders.get_mut(&id).unwrap();
            o.status = "CANCELED";
            o.update_time = now;
            let o = o.clone();
            if push {
                let event = s.order_event(&o, "CANCELED", None);
                s.push(event);
            }
            ok(order_body(fixture!("cancelOrder"), &o))
        }
        ("PUT", "/fapi/v1/order") => {
            let client = p.get("origClientOrderId").cloned().unwrap_or_default();
            let Some(id) = s
                .orders
                .values()
                .find(|o| o.client_id == client && o.open())
                .map(|o| o.id)
            else {
                return error(400, -2013);
            };
            let price: i64 = parse_atoms(&p["price"], PRICE_DECIMALS);
            let quantity: i64 = parse_atoms(&p["quantity"], QUANTITY_DECIMALS);
            let o = s.orders.get_mut(&id).unwrap();
            o.price = price;
            o.quantity = quantity;
            o.update_time = now;
            let o = o.clone();
            if push {
                let event = s.order_event(&o, "AMENDMENT", None);
                s.push(event);
            }
            ok(order_body(fixture!("modifyOrder"), &o))
        }
        _ => Reply::json(404, "{}"),
    }
}

fn parse_atoms(text: &str, decimals: u32) -> i64 {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    assert!(fraction.len() <= decimals as usize, "{text}");
    let fraction = format!("{fraction:0<width$}", width = decimals as usize);
    format!("{whole}{fraction}").parse().unwrap()
}

fn new_order(s: &mut State, p: &BTreeMap<String, String>, push: bool) -> Reply {
    let now = s.now_ms();
    let side: i8 = if p["side"] == "BUY" { 1 } else { -1 };
    let kind = p["type"].clone();
    let time_in_force = p.get("timeInForce").cloned().unwrap_or_default();
    let quantity = parse_atoms(&p["quantity"], QUANTITY_DECIMALS);
    let price = match p.get("price") {
        Some(price) => parse_atoms(price, PRICE_DECIMALS),
        None => {
            if side > 0 {
                s.ask
            } else {
                s.bid
            }
        }
    };
    let reduce_only = p.get("reduceOnly").is_some_and(|r| r == "true");
    let crosses = if side > 0 {
        price >= s.ask
    } else {
        price <= s.bid
    };
    if time_in_force == "GTX" && crosses {
        return error(400, -5022);
    }
    let id = s.next_order;
    s.next_order += 1;
    let order = Order {
        id,
        client_id: p["newClientOrderId"].clone(),
        side,
        price,
        quantity,
        executed: 0,
        quote: 0,
        status: "NEW",
        kind,
        time_in_force: time_in_force.clone(),
        reduce_only,
        time: now,
        update_time: now,
    };
    s.orders.insert(id, order.clone());
    // The default response type is ACK: the order as accepted, before
    // matching (new-order page, `newOrderRespType`). Executions follow on
    // the private stream and in history.
    let body = order_body(fixture!("newOrder"), &order);
    if push {
        let event = s.order_event(&order, "NEW", None);
        s.push(event);
    }
    if time_in_force == "GTX" && s.fill_on_accept {
        s.execute(id, quantity, true, push);
    }
    if time_in_force == "GTX" && !s.accept_parts.is_empty() {
        for part in s.accept_parts.clone() {
            let rest = s.orders[&id].quantity - s.orders[&id].executed;
            if rest > 0 {
                s.execute(id, part.min(rest), true, push);
            }
        }
    }
    let taker = time_in_force == "IOC" || order.kind == "MARKET";
    if taker {
        // Fills at the touch against the venue's book, never more than
        // reduces the position for a reduce-only order.
        let available = if reduce_only {
            if i128::from(s.position).signum() == -i128::from(side) {
                s.position.abs().min(quantity)
            } else {
                0
            }
        } else {
            quantity
        };
        if crosses && available > 0 {
            let touch = if side > 0 { s.ask } else { s.bid };
            s.orders.get_mut(&id).unwrap().price = touch;
            s.execute(id, available, false, push);
            s.orders.get_mut(&id).unwrap().price = price;
        }
        let o = s.orders.get_mut(&id).unwrap();
        if o.open() {
            o.status = "EXPIRED";
            o.update_time = now;
            let o = o.clone();
            if push {
                let event = s.order_event(&o, "EXPIRED", None);
                s.push(event);
            }
        }
    }
    ok(body)
}

/// The stream routes of `demo-fstream.binance.com`.
fn route(state: &Arc<Mutex<State>>, path: &str) -> Option<Box<dyn ws::Connection>> {
    if state.lock().unwrap().partitioned {
        return None;
    }
    if let Some(symbol) = path
        .strip_prefix("/public/stream?streams=")
        .and_then(|s| s.strip_suffix("@bookTicker"))
        .filter(|s| !s.contains('/') && !s.eq_ignore_ascii_case(SYMBOL))
    {
        if state.lock().unwrap().reference_down {
            return None;
        }
        return Some(Box::new(Reference {
            state: state.clone(),
            symbol: symbol.to_ascii_uppercase(),
            last: None,
            update: 0,
        }));
    }
    if path.starts_with("/public/stream?streams=") || path.starts_with("/market/stream?streams=") {
        return Some(Box::new(Market {
            state: state.clone(),
            public: path.starts_with("/public/"),
            last_depth: None,
            last_slow: None,
        }));
    }
    let key = path.strip_prefix("/private/ws/")?;
    let mut s = state.lock().unwrap();
    if s.listen_key.as_deref() != Some(key) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    s.private.push(tx);
    Some(Box::new(Private {
        state: state.clone(),
        frames: rx,
        generation: s.private_generation,
    }))
}

/// The reference instrument's book ticker (another symbol), every 100 ms.
struct Reference {
    state: Arc<Mutex<State>>,
    symbol: String,
    last: Option<std::time::Instant>,
    update: u64,
}
impl ws::Connection for Reference {
    fn poll(&mut self) -> Option<Vec<String>> {
        let s = self.state.lock().unwrap();
        if s.partitioned || s.reference_down {
            return None;
        }
        let now = std::time::Instant::now();
        if self
            .last
            .is_some_and(|l| now.duration_since(l) < Duration::from_millis(100))
        {
            return Some(vec![]);
        }
        self.last = Some(now);
        self.update += 1;
        let bid = decimal((s.bid + s.reference_offset).into(), PRICE_DECIMALS);
        let ask = decimal((s.ask + s.reference_offset).into(), PRICE_DECIMALS);
        let stream = format!("{}@bookTicker", self.symbol.to_ascii_lowercase());
        let data = json!({"e": "bookTicker", "u": self.update, "s": self.symbol,
            "b": bid, "B": "1.000", "a": ask, "A": "1.000", "T": s.now_ms(), "E": s.now_ms()});
        Some(vec![json!({"stream": stream, "data": data}).to_string()])
    }
}

/// A combined market stream. Depth every 50 ms; the book ticker, the
/// aggregate trade and the mark once a second. Each ticker, trade and mark
/// ends the kernel's account health (`Engine` clears `health` on them), so
/// the double sends them at the documented mark rate (`@markPrice@1s`),
/// far below the live ticker and trade rates: see the known-defect test
/// in `driver_e2e_tests`.
struct Market {
    state: Arc<Mutex<State>>,
    public: bool,
    last_depth: Option<std::time::Instant>,
    last_slow: Option<std::time::Instant>,
}
impl ws::Connection for Market {
    fn poll(&mut self) -> Option<Vec<String>> {
        let due = |last: &mut Option<std::time::Instant>, every: u64| {
            let now = std::time::Instant::now();
            let due = last.is_none_or(|l| now.duration_since(l) >= Duration::from_millis(every));
            if due {
                *last = Some(now);
            }
            due
        };
        let (every, depth_every, scheduled) = {
            let mut s = self.state.lock().unwrap();
            let scheduled = match (&mut s.depth_schedule, self.public) {
                (Some(schedule), true) => {
                    let elapsed =
                        u64::try_from(schedule.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    let first = schedule.next;
                    while schedule.next < schedule.offsets_ns.len()
                        && schedule.offsets_ns[schedule.next] <= elapsed
                    {
                        schedule.next += 1;
                    }
                    Some(schedule.next - first)
                }
                _ => None,
            };
            (s.ticker_every_ms, s.depth_every_ms, scheduled)
        };
        let depth_due = match scheduled {
            Some(due) => due > 0,
            None => self.public && due(&mut self.last_depth, depth_every),
        };
        let depth_frames = scheduled.unwrap_or(1);
        let slow_due = due(&mut self.last_slow, every);
        if !depth_due && !slow_due {
            return Some(vec![]);
        }
        let mut s = self.state.lock().unwrap();
        if s.partitioned {
            return None;
        }
        s.tick();
        let now = s.now_ms();
        let combined =
            |stream: &str, data: Value| json!({"stream": stream, "data": data}).to_string();
        let bid = decimal(s.bid.into(), PRICE_DECIMALS);
        let ask = decimal(s.ask.into(), PRICE_DECIMALS);
        Some(if self.public {
            // A replay sends one frame per due arrival; each covers the
            // previous final id and the next one.
            if depth_due {
                s.depth_sequence += 1;
                s.depth_sent_ms.push(wall_ms());
            }
            let mut depth = template(fixture!("depthUpdate"));
            depth["E"] = json!(now);
            depth["T"] = json!(now);
            depth["s"] = json!(SYMBOL);
            depth["ps"] = json!(SYMBOL);
            // Each event covers the previous final id and the next one, so
            // the first event after any snapshot bridges it.
            depth["U"] = json!(s.depth_sequence - 1);
            depth["u"] = json!(s.depth_sequence);
            depth["pu"] = json!(s.depth_sequence - 1);
            depth["b"] = json!([[bid, "1.000"]]);
            depth["a"] = json!([[ask, "1.000"]]);
            let mut ticker = template(fixture!("bookTicker"));
            ticker["u"] = json!(s.depth_sequence);
            ticker["s"] = json!(SYMBOL);
            ticker["ps"] = json!(SYMBOL);
            ticker["E"] = json!(now);
            ticker["T"] = json!(now);
            ticker["b"] = json!(bid);
            ticker["B"] = json!("1.000");
            ticker["a"] = json!(ask);
            ticker["A"] = json!("1.000");
            let mut frames = vec![];
            if depth_due {
                frames.push(combined("btcusdc@depth@100ms", depth.clone()));
                for _ in 1..depth_frames {
                    s.depth_sequence += 1;
                    depth["U"] = json!(s.depth_sequence - 1);
                    depth["u"] = json!(s.depth_sequence);
                    depth["pu"] = json!(s.depth_sequence - 1);
                    frames.push(combined("btcusdc@depth@100ms", depth.clone()));
                }
            }
            if slow_due {
                frames.push(combined("btcusdc@bookTicker", ticker));
            }
            frames
        } else {
            let mut trade = template(fixture!("aggTrade"));
            trade["E"] = json!(now);
            trade["T"] = json!(now);
            trade["s"] = json!(SYMBOL);
            s.aggregate_trade += 1;
            trade["a"] = json!(s.aggregate_trade);
            trade["p"] = json!(bid);
            trade["q"] = json!("0.001");
            trade["nq"] = json!("0.001");
            let mut mark = template(fixture!("markPriceUpdate"));
            mark["E"] = json!(now);
            mark["s"] = json!(SYMBOL);
            let m = decimal(s.mark.into(), PRICE_DECIMALS);
            mark["p"] = json!(m);
            mark["ap"] = json!(m);
            mark["i"] = json!(m);
            mark["P"] = json!(m);
            mark["T"] = json!(now + 3_600_000);
            vec![
                combined("btcusdc@aggTrade", trade),
                combined("btcusdc@markPrice@1s", mark),
            ]
        })
    }
}

/// The user data stream of one listen key.
struct Private {
    state: Arc<Mutex<State>>,
    frames: mpsc::Receiver<String>,
    generation: u64,
}
impl ws::Connection for Private {
    fn poll(&mut self) -> Option<Vec<String>> {
        {
            let s = self.state.lock().unwrap();
            if s.private_generation != self.generation || s.partitioned {
                return None;
            }
        }
        Some(self.frames.try_iter().collect())
    }
}
