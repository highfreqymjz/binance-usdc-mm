//! Recorded Binance input through the production connector `Record` boundary.
//!
//! This Adapter is an input source for the production Shadow event loop. It
//! does not implement a market, generate fills, or produce economic evidence.
use exchange_connectors::{
    Result,
    adapter::{InputAdapter, LocalExecutionOutput, OutputAdapter},
    adapters::binance::BinanceAdapter,
    binance_recording::{Reader, Record as Recorded},
    execution::{Binding, WireRequest},
    rest::{Client, Query},
    stream::{Options, Record},
};
use mm_core::{
    contracts::Capabilities,
    engine::{Receipt, State},
    joint::control::{Action, Command},
};
use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Two files produced by the Binance market census Recorder (`bn` and `bnm`).
#[derive(Debug, Clone)]
pub struct RecordingInputAdapter {
    public: PathBuf,
    market: PathBuf,
}

impl RecordingInputAdapter {
    pub fn new(public: impl Into<PathBuf>, market: impl Into<PathBuf>) -> Self {
        Self {
            public: public.into(),
            market: market.into(),
        }
    }

    fn open(path: &Path) -> Result<BufReader<File>> {
        if !path.is_absolute() {
            return Err(format!("recording path must be absolute: {}", path.display()).into());
        }
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err(format!("recording is not a regular file: {}", path.display()).into());
        }
        Ok(BufReader::new(file))
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocalComputeShadowOutput;

/// Local command calculator for command/wire/Core lifecycle checks. It uses
/// the production Core book and creates explicitly local order-state feedback;
/// it does not invent a market or infer fills from public depth.
#[derive(Debug, Clone, Default)]
pub struct LocalExecutionAdapter;

fn decimal(atoms: i64, scale: u8) -> Result<String> {
    let denominator = 10i64
        .checked_pow(u32::from(scale))
        .ok_or("local decimal scale overflow")?;
    let whole = atoms / denominator;
    if scale == 0 {
        return Ok(whole.to_string());
    }
    let fraction = (atoms % denominator).abs();
    let mut digits = format!("{fraction:0width$}", width = usize::from(scale));
    while digits.ends_with('0') {
        digits.pop();
    }
    if digits.is_empty() {
        Ok(whole.to_string())
    } else {
        Ok(format!("{whole}.{digits}"))
    }
}

fn local_order_record(
    binding: &Binding,
    command: &Command,
    side: i8,
    price: i64,
    total: i64,
    filled: i64,
    execution: &str,
    status: &str,
    receive_ns: u64,
) -> Result<Record> {
    let units = binding.contract.units();
    let order_id = match &command.action {
        Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => key.id,
        Action::Reduce { .. } => command.id,
    };
    let client_id = binding.client_id(order_id)?;
    let raw = serde_json::json!({
        "e":"ORDER_TRADE_UPDATE",
        "E": receive_ns / 1_000_000,
        "T": receive_ns / 1_000_000,
        "o": {
            "s": binding.contract.identity.instrument,
            "c": client_id,
            "S": if side > 0 { "BUY" } else { "SELL" },
            "o": "LIMIT",
            "f": "GTX",
            "q": decimal(total, units.quantity_decimals)?,
            "p": decimal(price, units.price_decimals)?,
            "ap": "0",
            "sp": "0",
            "x": execution,
            "X": status,
            "i": order_id,
            "l": "0",
            "z": decimal(filled, units.quantity_decimals)?,
            "L": "0",
            "N": binding.contract.identity.settlement_currency,
            "n": "0",
            "t": 0,
            "ps": "BOTH",
            "R": false
        }
    });
    let text = serde_json::to_string(&raw).map_err(|e| e.to_string())?;
    Ok(Record {
        venue: binding.venue,
        environment: binding.environment,
        symbol: binding.contract.identity.instrument.clone(),
        connection: 0,
        receive_ns,
        kind: "local_private".into(),
        payload: raw,
        raw: Some(text),
    })
}

fn crosses(book: &mm_core::facts::Book, side: i8, price: i64) -> Result<bool> {
    if book.invalid.is_some() {
        return Err("local command calculator requires a valid Core book".into());
    }
    match side {
        1 => book
            .asks
            .first_key_value()
            .map(|(ask, _)| Ok(*ask <= price))
            .unwrap_or_else(|| Err("local command calculator lacks ask coverage".into())),
        -1 => book
            .bids
            .last_key_value()
            .map(|(bid, _)| Ok(*bid >= price))
            .unwrap_or_else(|| Err("local command calculator lacks bid coverage".into())),
        _ => Err("invalid local command side".into()),
    }
}

impl OutputAdapter for LocalComputeShadowOutput {
    fn key(&self) -> &str {
        "binance"
    }
    fn prepare(&self, binding: &Binding, state: &State, command: &Command) -> Result<WireRequest> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.prepare(binding, state, command)
    }
    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.query_request(binding, client, query, client_id)
    }
    fn capabilities(&self, binding: &Binding) -> Result<Capabilities> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.capabilities(binding)
    }
    fn shadow_diagnostic(
        &self,
        proposal: &mm_core::joint::qvi_runtime::Proposal,
    ) -> Result<serde_json::Value> {
        super::local_compute::consume_proposal(proposal)
    }
}

impl OutputAdapter for LocalExecutionAdapter {
    fn key(&self) -> &str {
        "binance"
    }

    fn supports_local_execution(&self) -> bool {
        true
    }

    fn prepare(&self, binding: &Binding, state: &State, command: &Command) -> Result<WireRequest> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.prepare(binding, state, command)
    }

    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.query_request(binding, client, query, client_id)
    }

    fn capabilities(&self, binding: &Binding) -> Result<Capabilities> {
        use exchange_connectors::ExecutionAdapter;
        BinanceAdapter.capabilities(binding)
    }

    fn execute_local(
        &self,
        binding: &Binding,
        state: &State,
        command: &Command,
        request: &WireRequest,
        authorized_ns: u64,
    ) -> Result<LocalExecutionOutput> {
        binding.check_state(state)?;
        let intent = state
            .commands
            .get(&command.id)
            .ok_or("local command is not durable")?;
        if intent.status != mm_core::engine::CommandStatus::Attempted
            || mm_core::joint::controller::fingerprint(&intent.command)?
                != mm_core::joint::controller::fingerprint(command)?
        {
            return Err("local command is not the durable attempted command".into());
        }
        let expected = self.prepare(binding, state, command)?;
        if serde_json::to_vec(&expected).map_err(|e| e.to_string())?
            != serde_json::to_vec(request).map_err(|e| e.to_string())?
        {
            return Err("local wire request differs from venue command encoding".into());
        }
        let units = binding.contract.units();
        let (side, price, total, filled, accepted, terminal, event, status) = match &command.action
        {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                let total = lots
                    .checked_mul(units.lot)
                    .ok_or("local quantity overflow")?;
                let price = price
                    .checked_mul(units.tick)
                    .ok_or("local price overflow")?;
                let crosses = crosses(&state.book, *side, price)?;
                let wire_qty = request
                    .parameters
                    .get("quantity")
                    .ok_or("prepared local post has no quantity")?;
                let wire_price = request
                    .parameters
                    .get("price")
                    .ok_or("prepared local post has no price")?;
                if *wire_qty != decimal(total, units.quantity_decimals)?
                    || *wire_price != decimal(price, units.price_decimals)?
                    || binding.client_id(key.id)?
                        != *request
                            .parameters
                            .get("newClientOrderId")
                            .ok_or("prepared local post has no client id")?
                {
                    return Err("prepared local post differs from Core command".into());
                }
                (
                    *side,
                    price,
                    total,
                    0,
                    !crosses,
                    false,
                    if crosses { "REJECTED" } else { "NEW" },
                    if crosses { "REJECTED" } else { "NEW" },
                )
            }
            Action::Amend {
                key,
                price,
                total_lots,
                ..
            } => {
                let old = state
                    .orders
                    .get(&key.id)
                    .ok_or("local amend order missing")?;
                let total = total_lots
                    .checked_mul(units.lot)
                    .ok_or("local quantity overflow")?;
                let price = price
                    .checked_mul(units.tick)
                    .ok_or("local price overflow")?;
                let crosses = crosses(&state.book, old.order.side as i8, price)?;
                let wire_qty = request
                    .parameters
                    .get("quantity")
                    .ok_or("prepared local amend has no quantity")?;
                let wire_price = request
                    .parameters
                    .get("price")
                    .ok_or("prepared local amend has no price")?;
                if *wire_qty != decimal(total, units.quantity_decimals)?
                    || *wire_price != decimal(price, units.price_decimals)?
                    || binding.client_id(key.id)?
                        != *request
                            .parameters
                            .get("origClientOrderId")
                            .ok_or("prepared local amend has no original client id")?
                {
                    return Err("prepared local amend differs from Core command".into());
                }
                let outcome_price = if crosses { old.price } else { price };
                let outcome_total = if crosses { old.order.total } else { total };
                (
                    old.order.side as i8,
                    outcome_price,
                    outcome_total,
                    old.order.filled,
                    !crosses,
                    crosses,
                    if crosses { "CANCELED" } else { "AMENDMENT" },
                    if crosses { "CANCELED" } else { "NEW" },
                )
            }
            Action::Cancel { key } => {
                let old = state
                    .orders
                    .get(&key.id)
                    .ok_or("local cancel order missing")?;
                if binding.client_id(key.id)?
                    != *request
                        .parameters
                        .get("origClientOrderId")
                        .ok_or("prepared local cancel has no original client id")?
                {
                    return Err("prepared local cancel differs from Core command".into());
                }
                (
                    old.order.side as i8,
                    old.price,
                    old.order.total,
                    old.order.filled,
                    true,
                    true,
                    "CANCELED",
                    "CANCELED",
                )
            }
            Action::Reduce { .. } => {
                return Err(
                    "local execution calculator does not infer reduce fills from public depth"
                        .into(),
                );
            }
        };
        let order_id = match &command.action {
            Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => key.id,
            Action::Reduce { .. } => command.id,
        };
        let feedback = local_order_record(
            binding,
            command,
            side,
            price,
            total,
            filled,
            event,
            status,
            authorized_ns,
        )?;
        Ok(LocalExecutionOutput {
            receipt: Receipt {
                command_id: command.id,
                accepted,
                total,
                filled,
                terminal,
                evidence: format!("local:command:{order_id}"),
            },
            feedback: vec![feedback],
        })
    }
}

impl InputAdapter for RecordingInputAdapter {
    fn key(&self) -> &str {
        "binance"
    }

    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        if options.private {
            return Err("recording input Adapter is public-only".into());
        }
        let public = Self::open(&self.public)?;
        let market = Self::open(&self.market)?;
        let mut reader = Reader::new(public, market, &options.symbol);
        let started = Instant::now();
        let mut source_origin = None;
        let mut connection = 0u32;
        let mut invalidate_book = false;

        loop {
            if options.stop.load(std::sync::atomic::Ordering::Relaxed)
                || options
                    .duration
                    .is_some_and(|duration| started.elapsed() >= duration)
            {
                return Ok(());
            }

            // The service's restart/overload signals are scoped to the
            // connection that supplied the rejected or stale record.
            if options.restart.requested(connection) || options.overload.requested(connection) {
                connection = connection
                    .checked_add(1)
                    .ok_or("recorded connection generation overflow")?;
                invalidate_book = true;
            }

            let next = reader.next(invalidate_book)?;
            invalidate_book = false;
            let Some(next) = next else {
                let receive_ns = options
                    .base_ns
                    .checked_add(
                        u64::try_from(started.elapsed().as_nanos())
                            .map_err(|_| "recorded replay clock overflow")?,
                    )
                    .ok_or("recorded replay clock overflow")?;
                callback(Record {
                    venue: options.venue,
                    environment: options.environment,
                    symbol: options.symbol.clone(),
                    connection,
                    receive_ns,
                    kind: "source_end".into(),
                    payload: serde_json::json!({"source":"binance_recording"}),
                    raw: None,
                })?;
                return Ok(());
            };
            let (mut record, source_ns, source_disconnect) = match next {
                Recorded::Public {
                    raw, receive_ns, ..
                } => {
                    let raw = String::from_utf8(raw).map_err(|_| "recorded frame is not UTF-8")?;
                    let payload = serde_json::from_str(&raw)
                        .map_err(|_| "recorded Binance frame is invalid JSON")?;
                    (
                        Record {
                            venue: options.venue,
                            environment: options.environment,
                            symbol: options.symbol.clone(),
                            connection,
                            receive_ns: 0,
                            kind: "public".into(),
                            payload,
                            raw: Some(raw),
                        },
                        receive_ns,
                        false,
                    )
                }
                Recorded::Disconnect { receive_ns } => (
                    Record {
                        venue: options.venue,
                        environment: options.environment,
                        symbol: options.symbol.clone(),
                        connection,
                        receive_ns: 0,
                        kind: "disconnect".into(),
                        payload: serde_json::json!({"reason":"recorded_disconnect"}),
                        raw: None,
                    },
                    receive_ns,
                    true,
                ),
                Recorded::MarketGap { receive_ns, reason } => (
                    Record {
                        venue: options.venue,
                        environment: options.environment,
                        symbol: options.symbol.clone(),
                        connection,
                        receive_ns: 0,
                        kind: "public_gap".into(),
                        payload: serde_json::json!({"recorded_market_gap":reason}),
                        raw: None,
                    },
                    receive_ns,
                    false,
                ),
            };

            let origin = *source_origin.get_or_insert(source_ns);
            let offset = source_ns
                .checked_sub(origin)
                .ok_or("recorded receive clock moved backwards")?;
            let target = started
                .checked_add(Duration::from_nanos(offset))
                .ok_or("recorded replay deadline overflow")?;
            while let Some(left) = target.checked_duration_since(Instant::now()) {
                if options.stop.load(std::sync::atomic::Ordering::Relaxed)
                    || options
                        .duration
                        .is_some_and(|duration| started.elapsed() >= duration)
                {
                    return Ok(());
                }
                std::thread::park_timeout(left.min(Duration::from_millis(10)));
            }
            let offset = u64::try_from(started.elapsed().as_nanos())
                .map_err(|_| "recorded replay clock overflow")?;
            record.receive_ns = options
                .base_ns
                .checked_add(offset)
                .ok_or("recorded replay clock overflow")?;
            callback(record)?;

            if source_disconnect {
                connection = connection
                    .checked_add(1)
                    .ok_or("recorded connection generation overflow")?;
                invalidate_book = true;
            }
        }
    }
}
