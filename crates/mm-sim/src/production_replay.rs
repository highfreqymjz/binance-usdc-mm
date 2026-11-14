//! Closed-loop replay of the whole production decision path on a Binance
//! USD-M recording (FINAL_SYSTEM_DESIGN 14, items 9 and 10; 16.4): the
//! recording's public messages, verbatim and in the recorder's receive
//! order and time, go through the production [`Session`] into the
//! production [`Engine`]; the engine holds a model release and decides
//! (`Session` → `observe_model` → `decide_continuous`); the commands it
//! prepares are taken with `take_command` and executed by a simulated venue
//! against the book the production decoder rebuilt from the recording;
//! fills and receipts come back as canonical private frames through the
//! same session entry ([`Session::canonical`]) every adapter uses.
//!
//! The simulated venue:
//! - a post, cancel, amend or reduce reaches it `place_latency_ms` /
//!   `cancel_latency_ms` after it was taken; its reports reach the engine
//!   `report_latency_ms` later. A resting order can fill until its cancel
//!   has reached the venue.
//! - a post that would cross on arrival is rejected (post-only).
//! - queue: an own order joins behind the level's visible quantity at its
//!   arrival (`back`) or ahead of it (`front`); only trades at its price
//!   eat into the quantity ahead (cancels never advance it), and a trade
//!   through its price, or the opposite touch crossing it, fills it whole.
//!   The two bounds bracket the unknown own queue position. Trade size is
//!   the aggregate trade's non-RPI quantity (`nq`) when given.
//! - maker fills pay `maker_fee_millibp`; reduce orders sweep the book
//!   and pay `taker_fee_millibp`.
//!
//! Wealth is kept by the venue, identically for every strategy (cash plus
//! position at the book mid), and at the end the position is closed by
//! sweeping the last valid book with the taker fee. The release's own
//! engine ledger is reported next to it as a cross-check.
//!
//! What the replay supplies that a live service would read from the
//! account (each stated as an assumption in the report): account health
//! (equity at the ledger's own wealth, refreshed whenever the scheduler
//! asks for it and no command is in flight), deadman renewals confirmed
//! at once, and one complete reconciliation at the start. Hypothetical
//! orders have no market impact. Not verified against the live venue.
use crate::passive_replay;
use exchange_connectors::{
    Result,
    binance_recording::{Reader, Record, Source},
    execution::Binding,
    hash,
    observation_bridge::ModelRelease,
    protocol,
    session::Session,
};
use mm_core::{
    engine::{AccountHealth, CommandStatus, Config, Engine, Event, Work},
    input::{Fact, Frame},
    joint::control::Action,
    request_budget::{CounterSnapshot, TimeRange},
};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

pub use crate::{
    accounting::ContractSpec,
    recorded::{Arrival, Options, QueueBound, Report, Venue, liquidation, mid2},
};

/// Bookkeeping common to every strategy run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RunReport {
    pub strategy: String,
    pub queue: QueueBound,
    /// Resolved net wealth change after fees and the closing sweep, USDC.
    /// `None` means visible L2 depth could not resolve the terminal position.
    pub net_usdc: Option<f64>,
    /// Marked wealth change before the terminal close; `None` without a valid mid.
    pub net_before_close_usdc: Option<f64>,
    /// Terminal resolution value relative to pre-close marked wealth.
    /// `None` means the close was uncovered or the final mid was unavailable.
    pub close_usdc: Option<f64>,
    pub close_covered: bool,
    pub fees_usdc: f64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub volume_lots: f64,
    pub rejected_posts: u64,
    pub final_position_lots: f64,
    /// Share of receive time at each inventory (lots).
    pub inventory_time_share: BTreeMap<String, f64>,
    /// (seconds since start, position lots) at each change.
    pub inventory_path: Vec<(f64, f64)>,
    /// Marked wealth at the end of each hour (USDC), before the close; null without a mid.
    pub hourly_wealth_usdc: Vec<Option<f64>>,
    /// Wealth change of each accounting block (USDC); the close is in the last.
    #[serde(skip)]
    pub blocks: Vec<Option<f64>>,
    #[serde(skip)]
    mark_blocks: Vec<Option<f64>>,
    pub commands: BTreeMap<String, u64>,
    pub release: Option<ReleaseRun>,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReleaseRun {
    pub decisions: u64,
    pub choices: BTreeMap<String, u64>,
    /// Counts decisions with a known versus unknown admitted-error bound.
    pub gate: BTreeMap<String, u64>,
    pub epsilon_min: Option<f64>,
    pub epsilon_max: Option<f64>,
    /// The engine ledger's trading wealth change at the last mark (USDC),
    /// before the close: the cross-check of the venue's account.
    pub engine_wealth_usdc: Option<f64>,
    /// Exact pre-close wealth comparison at one Core official mark. Present
    /// only for the generated L3 path, where both independent ledgers exist.
    pub wealth_agreement: Option<WealthAgreement>,
    pub engine_position_lots: f64,
    pub halts: Vec<String>,
    pub model_fault: Option<String>,
    pub work: BTreeMap<String, u64>,
    /// Seconds from the start of the replay to the model fault, if any.
    pub fault_after_s: Option<f64>,
    pub model_outages: u64,
    pub recovery: Option<mm_core::contracts::ModelRecovery>,
    pub refused: BTreeMap<String, u64>,
    pub wal_replay: Option<WalReplayEvidence>,
    /// Number of durable commands successfully handed to the virtual venue.
    pub virtual_submissions: u64,
    /// Bounded evidence linking Core proposals to durable venue submissions.
    pub submission_trace: Vec<VirtualSubmission>,
    pub submission_trace_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WealthAgreement {
    pub mark_price_atoms: i64,
    pub core_wealth_atoms: i128,
    pub virtual_wealth_atoms: i128,
}
#[derive(Debug, Clone, Serialize)]
pub struct WalReplayEvidence {
    pub head_sequence: u64,
    pub state_digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VirtualSubmission {
    pub submitted_at_ns: u64,
    pub command_id: u64,
    pub action: Action,
    pub proposal_command_linked: bool,
    pub proposal_engine_sequence: Option<u64>,
    pub proposal_information_sequence: Option<u64>,
    pub decision: Option<String>,
    pub decision_value: Option<f64>,
    pub decision_advantage: Option<f64>,
    pub decision_error_bound: Option<f64>,
}

const MAX_SUBMISSION_TRACE: usize = 256;

struct Tracker {
    start: u64,
    block_ns: u64,
    block_end: u64,
    last_wealth: i128,
    mark_unavailable: bool,
    blocks: Vec<Option<f64>>,
    hour_end: u64,
    hourly: Vec<Option<f64>>,
    last_t: u64,
    last_pos: i64,
    time_at: BTreeMap<i64, u64>,
    path: Vec<(f64, f64)>,
}
impl Tracker {
    fn new(start: u64, block_ns: u64) -> Result<Self> {
        if block_ns == 0 {
            return Err("replay tracker block duration must be positive".into());
        }
        Ok(Self {
            start,
            block_ns,
            block_end: start
                .checked_add(block_ns)
                .ok_or("replay tracker block deadline overflow")?,
            last_wealth: 0,
            mark_unavailable: false,
            blocks: vec![],
            hour_end: start
                .checked_add(3_600_000_000_000)
                .ok_or("replay tracker hour deadline overflow")?,
            hourly: vec![],
            last_t: start,
            last_pos: 0,
            time_at: BTreeMap::new(),
            path: vec![(0.0, 0.0)],
        })
    }
    fn observe(
        &mut self,
        t: u64,
        venue: &Venue,
        mid2: Option<i64>,
        lot: i64,
        usdc: f64,
    ) -> Result<()> {
        if t < self.last_t {
            return Err("replay tracker time moved backwards".into());
        }
        let wealth = venue.wealth(mid2)?;
        if wealth.is_none() {
            self.mark_unavailable = true;
        }
        if venue.position() != self.last_pos {
            let elapsed = t
                .checked_sub(self.last_t)
                .ok_or("replay tracker elapsed time underflow")?;
            let time_at = self.time_at.entry(self.last_pos).or_default();
            *time_at = time_at
                .checked_add(elapsed)
                .ok_or("replay inventory time overflow")?;
            self.last_t = t;
            self.last_pos = venue.position();
            let elapsed_from_start = t
                .checked_sub(self.start)
                .ok_or("replay tracker time precedes its start")?;
            self.path.push((
                elapsed_from_start as f64 * 1e-9,
                venue.position() as f64 / lot as f64,
            ));
        }
        while t >= self.block_end {
            let boundary_end = self
                .block_end
                .checked_add(self.block_ns)
                .ok_or("replay tracker block deadline overflow")?;
            let boundary_observed = t < boundary_end;
            if let Some(w) = wealth.filter(|_| !self.mark_unavailable && boundary_observed) {
                let delta = w
                    .checked_sub(self.last_wealth)
                    .ok_or("replay wealth delta overflow")?;
                self.blocks.push(Some(delta as f64 / usdc));
                self.last_wealth = w;
            } else {
                self.blocks.push(None);
                if let Some(w) = wealth {
                    self.last_wealth = w;
                }
            }
            self.mark_unavailable = wealth.is_none() || !boundary_observed;
            self.block_end = boundary_end;
        }
        while t >= self.hour_end {
            self.hourly.push(wealth.map(|w| w as f64 / usdc));
            self.hour_end = self
                .hour_end
                .checked_add(3_600_000_000_000)
                .ok_or("replay tracker hour deadline overflow")?;
        }
        Ok(())
    }
}

/// One fixed-spread baseline's own view (from delivered reports).
#[derive(Default)]
struct Fixed {
    position: i64,
    /// side index 0 bid, 1 ask: (order id, price, live at venue as far as known, cancel sent)
    side: [Option<(u64, i64, bool)>; 2],
    next_id: u64,
}

enum Kind {
    Release(Box<ReleaseState>),
    Fixed(Fixed),
}
struct ReleaseState {
    engine: Engine,
    session: Session,
    _dir: tempdir::Dir,
    private_sequence: u64,
    facts_version: u64,
    stats: ReleaseRun,
    private_transport_ns: u64,
}
mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

struct Run {
    name: String,
    venue: Venue,
    kind: Kind,
    tracker: Option<Tracker>,
    commands: BTreeMap<String, u64>,
}

const PRIVATE_SOURCE: &str = "private/sim-replay";

/// Commit the simulation WAL and independently reconstruct it from record 1.
/// A mismatch is a failed replay, not a reportable model result.
fn verify_wal_replay(engine: &mut Engine, path: &std::path::Path) -> Result<WalReplayEvidence> {
    engine.commit_pending()?;
    let live_digest = mm_core::checkpoint::digest(engine.state())?;
    let report = Engine::verify_offline(path, 1 << 26, true)?;
    let replay_digest = report
        .full_replay
        .as_deref()
        .ok_or("Core WAL full replay did not produce a state digest")?;
    if report.gap.is_some()
        || report.torn_tail.is_some()
        || !report.consistent
        || replay_digest != live_digest
    {
        return Err("Core WAL deterministic replay differs from the live Engine state".into());
    }
    Ok(WalReplayEvidence {
        head_sequence: report.head_sequence,
        state_digest: replay_digest.to_owned(),
    })
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) -> Result<()> {
    let value = map.entry(key.to_owned()).or_default();
    add_counter(value, 1, "replay report counter overflow")
}

fn add_counter(value: &mut u64, amount: u64, error: &'static str) -> Result<()> {
    *value = value.checked_add(amount).ok_or(error)?;
    Ok(())
}

fn append_generated_bytes(
    destination: &mut Vec<u8>,
    total_bytes: &mut u64,
    bytes: &[u8],
    maximum_bytes: u64,
) -> Result<()> {
    let length = u64::try_from(bytes.len()).map_err(|_| "generated byte count overflow")?;
    let next_total = total_bytes
        .checked_add(length)
        .ok_or("generated byte count overflow")?;
    if next_total > maximum_bytes {
        return Err(format!(
            "generated replay frames exceed maximum_bytes ({next_total} > {maximum_bytes})"
        ));
    }
    destination
        .try_reserve(bytes.len())
        .map_err(|error| format!("cannot reserve generated replay buffer: {error}"))?;
    destination.extend_from_slice(bytes);
    *total_bytes = next_total;
    Ok(())
}

impl ReleaseState {
    fn record_virtual_submission(
        &mut self,
        command: &mm_core::joint::control::Command,
        now: u64,
    ) -> Result<()> {
        self.stats.virtual_submissions = self
            .stats
            .virtual_submissions
            .checked_add(1)
            .ok_or("virtual submission counter overflow")?;
        if self.stats.submission_trace.len() >= MAX_SUBMISSION_TRACE {
            self.stats.submission_trace_truncated = true;
            return Ok(());
        }
        let submitted_action = serde_json::to_value(&command.action).ok();
        let proposal = self.engine.state().last_continuous.as_ref();
        let linked = proposal.is_some_and(|proposal| {
            proposal.plan.commands.iter().any(|planned| {
                planned.id == command.id
                    && submitted_action.as_ref()
                        == serde_json::to_value(&planned.action).ok().as_ref()
            })
        });
        let proposal = proposal.filter(|_| linked);
        self.stats.submission_trace.push(VirtualSubmission {
            submitted_at_ns: now,
            command_id: command.id,
            action: command.action.clone(),
            proposal_command_linked: linked,
            proposal_engine_sequence: proposal.map(|p| p.engine_sequence),
            proposal_information_sequence: proposal.map(|p| p.information_sequence),
            decision: proposal.map(|p| format!("{:?}", p.decision.choice)),
            decision_value: proposal.map(|p| p.decision.value),
            decision_advantage: proposal.and_then(|p| p.decision.advantage),
            decision_error_bound: proposal.and_then(|p| p.decision.epsilon_a),
        });
        Ok(())
    }

    fn new(
        binding: Binding,
        config: Config,
        release: ModelRelease,
        dir: &std::path::Path,
    ) -> Result<Self> {
        std::fs::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let guard = tempdir::Dir(dir.to_path_buf());
        let mut engine = Engine::create(&dir.join("core.wal"), config, 1 << 26)?;
        engine.set_journal_maximum_bytes(u64::MAX / 4)?;
        engine.set_group_commit(Some(mm_core::journal::GroupCommit {
            maximum_records: 65536,
            maximum_bytes: 64 << 20,
            maximum_age: std::time::Duration::from_secs(3600),
        }))?;
        let mut session = Session::new(binding, &engine)?;
        session.configure_model(&mut engine, release)?;
        Ok(Self {
            engine,
            session,
            _dir: guard,
            private_sequence: 0,
            facts_version: 0,
            stats: ReleaseRun::default(),
            private_transport_ns: 0,
        })
    }
    fn accounting(now: u64) -> TimeRange {
        let ms = now / 1_000_000;
        TimeRange {
            lower_ms: ms,
            upper_ms: ms,
        }
    }
    /// The private source, request counters and one complete
    /// reconciliation (an empty account), before the first decision.
    fn bootstrap(
        &mut self,
        now: u64,
        position: i64,
        equivalent_cash: i128,
        evidence_hash: String,
    ) -> Result<()> {
        // An empty account snapshot is recovery evidence, not an observation
        // batch. Mark the private transport alive without creating a model
        // label; the first actual private fact will advance its own source.
        self.session
            .transport_at(&mut self.engine, true, now, now)?;
        let dims: Vec<(String, u64)> = self
            .engine
            .state()
            .config
            .requests
            .budget
            .limits
            .iter()
            .map(|(k, l)| (k.clone(), l.window_ms))
            .collect();
        let ms = now / 1_000_000;
        self.engine.apply(Event::RequestCounters {
            time: Self::accounting(now),
            counters: dims
                .into_iter()
                .map(|(d, w)| CounterSnapshot {
                    dimension: d,
                    window_start_ms: ms - ms % w.max(1),
                    used: 0,
                })
                .collect(),
        })?;
        // Establish the private transport source before claiming account
        // snapshot overlap. A zero cursor for a source the Core has never
        // observed is intentionally not accepted as coverage.
        self.session
            .transport_at(&mut self.engine, true, now, now)?;
        let state = self.engine.state();
        let private_watermarks = state
            .source_sequences
            .iter()
            .filter(|(source, _)| source.starts_with("private/"))
            .map(|(source, (sequence, _))| (source.clone(), *sequence))
            .collect();
        let snapshot = mm_core::recovery::Snapshot {
            identity: state.config.contract.identity.clone(),
            started_ns: now,
            completed_ns: now,
            private_watermarks,
            complete_orders: true,
            complete_fills: true,
            complete_cash: true,
            position,
            equivalent_cash,
            equivalent_cash_tolerance: 0,
            money_decimals: state.config.contract.money_decimals,
            orders: vec![],
            evidence_hash,
        };
        self.engine
            .apply(Event::Reconciliation(Box::new(snapshot)))?;
        Ok(())
    }
    fn private_frame(&mut self, now: u64, facts: Vec<Fact>) -> Result<u64> {
        self.private_sequence = self
            .private_sequence
            .checked_add(1)
            .ok_or("simulated private sequence overflow")?;
        let frame = Frame {
            run_id: self.session.binding.deployment.clone(),
            identity: self.session.binding.contract.identity.clone(),
            source: PRIVATE_SOURCE.into(),
            sequence: self.private_sequence,
            receive_ns: now,
            wall_time_ns: now,
            exchange_time_ns: None,
            evidence_hash: hash(
                format!("{PRIVATE_SOURCE}:{}:{now}", self.private_sequence).as_bytes(),
            ),
            facts,
            delivered: None,
            continuous: None,
        };
        let seq = self.session.canonical(&mut self.engine, frame, now)?;
        self.session
            .transport_at(&mut self.engine, true, now, now)?;
        Ok(seq)
    }
    fn health<V: CommandSink>(&mut self, now: u64, venue: &V) -> Result<()> {
        let state = self.engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("simulated account health TTL overflow")?;
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("no mark for account health")?
            .price_atoms;
        let (equity, reconciled_position) = venue.health_account(&self.engine)?;
        self.facts_version = self
            .facts_version
            .checked_add(1)
            .ok_or("simulated account facts version overflow")?;
        let until = now
            .checked_add(ttl)
            .ok_or("simulated account health deadline overflow")?;
        let health = AccountHealth {
            observed_ns: now,
            valid_until_ns: until,
            mark_price: mark,
            equity,
            free_margin: equity,
            position_equity: None,
            reconciled_position,
            facts_version: self.facts_version,
            public_valid_until_ns: until,
            private_valid_until_ns: until,
            strategy_valid_until_ns: until,
            transport_valid_until_ns: until,
            book_epoch: state.book.epoch,
            book_sequence: state.book.sequence,
        };
        self.engine.apply(Event::Health(health))?;
        // Refresh the derived account feed after the independent virtual
        // account snapshot has been committed. The preceding market frame's
        // SystemHealth cannot include this later reconciliation evidence.
        self.session.refresh_health(&mut self.engine, now)?;
        Ok(())
    }
    fn next_id(&self) -> Result<u64> {
        self.engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| "simulated command id overflow".into())
    }
    fn note_decision(&mut self) -> Result<()> {
        if let Some(last) = &self.engine.state().last_continuous {
            match last.decision.epsilon_a {
                None => count(&mut self.stats.gate, "epsilon_unknown")?,
                Some(e) => {
                    count(&mut self.stats.gate, "epsilon_known")?;
                    self.stats.epsilon_min = Some(self.stats.epsilon_min.map_or(e, |m| m.min(e)));
                    self.stats.epsilon_max = Some(self.stats.epsilon_max.map_or(e, |m| m.max(e)));
                }
            }
            let key = format!("{:?}", last.decision.choice);
            let key = key.split('(').next().unwrap_or("").to_owned()
                + match &last.decision.choice {
                    mm_core::joint::qvi::Choice::Intervene(id) => {
                        if id.starts_with("post") {
                            ":post"
                        } else if id.starts_with("cancel") {
                            ":cancel"
                        } else {
                            ":other"
                        }
                    }
                    _ => "",
                };
            count(&mut self.stats.choices, &key)?;
        }
        Ok(())
    }
}

/// Run every scheduled task the engine has at `now` that the replay can
/// serve; submitted commands go to `venue`.
trait CommandSink {
    fn submit_arrival(&mut self, now: u64, arrival: Arrival) -> Result<()>;
    fn reconcile_pending(&mut self, state: &mut ReleaseState, clock: &mut Clock) -> Result<()>;

    /// Account values used by the replay's initial recovery snapshot. The L2
    /// counterfactual venue has no account history, so it keeps the explicitly
    /// assumed Core starting balance; generated L3 overrides this with its
    /// independently initialized virtual account.
    fn bootstrap_account(&self, engine: &Engine) -> Result<(i64, i128, String)> {
        Ok((
            0,
            engine.state().ledger.cash_product_atoms,
            hash(b"sim-replay: assumed empty L2 counterfactual account"),
        ))
    }

    /// Refreshed account health. The recorded L2 experiment has no independent
    /// private account source; generated L3 must supply virtual venue truth.
    fn health_account(&self, engine: &Engine) -> Result<(i128, i64)> {
        let state = engine.state();
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("simulated account health has no official mark")?
            .price_atoms;
        Ok((
            state
                .ledger
                .trading_wealth(mark, state.config.contract.money_decimals)?
                .max(0),
            state.ledger.position,
        ))
    }
}

impl CommandSink for Venue {
    fn submit_arrival(&mut self, now: u64, arrival: Arrival) -> Result<()> {
        self.submit(now, arrival)
    }

    fn reconcile_pending(&mut self, _state: &mut ReleaseState, _clock: &mut Clock) -> Result<()> {
        Err("recorded L2 venue cannot provide authoritative order recovery evidence".into())
    }
}

impl CommandSink for crate::l3_execution::L3Execution {
    fn submit_arrival(&mut self, now: u64, arrival: Arrival) -> Result<()> {
        self.submit(now, arrival)
    }

    fn reconcile_pending(&mut self, state: &mut ReleaseState, clock: &mut Clock) -> Result<()> {
        // Order status proves command outcome, not the fills that moved the
        // account. Backfill exact venue trade evidence through the same
        // private decoder before confirming cumulative order quantities.
        let history = self.fill_history().to_vec();
        for report in history {
            let Report::L3Fill {
                order_id,
                trade_id,
                cumulative,
                ..
            } = &report
            else {
                continue;
            };
            if self.fill_was_recovered(*trade_id)
                || state
                    .engine
                    .state()
                    .orders
                    .get(order_id)
                    .is_some_and(|managed| managed.order.filled >= *cumulative)
            {
                continue;
            }
            let now = clock.at(clock.now)?;
            let raw = l3_private_fill(&state.session.binding, &report, now)?;
            state
                .session
                .private_at(&mut state.engine, raw.as_bytes(), now, now)?;
            self.mark_fill_recovered(*trade_id);
        }
        let pending = state
            .engine
            .state()
            .commands
            .iter()
            .filter(|(_, command)| {
                matches!(
                    command.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                )
            })
            .map(|(&id, command)| (id, command.command.action.clone()))
            .collect::<Vec<_>>();
        for (command_id, action) in pending {
            let order_id = match action {
                Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => {
                    key.id
                }
                Action::Reduce { .. } => command_id,
            };
            let Some(status) = self.order_status(order_id)? else {
                continue;
            };
            let now = clock.at(clock.now)?;
            let units = state.engine.state().config.contract.units();
            let raw = serde_json::json!({
                "symbol": state.session.binding.contract.identity.instrument,
                "positionSide": "BOTH",
                "status": status.status,
                "clientOrderId": state.session.binding.client_id(order_id)?,
                "orderId": order_id,
                "price": scaled_decimal(i128::from(status.price), units.price_decimals)?,
                "side": if status.side > 0 { "BUY" } else { "SELL" },
                "origQty": scaled_decimal(i128::from(status.total), units.quantity_decimals)?,
                "executedQty": scaled_decimal(i128::from(status.filled), units.quantity_decimals)?,
            });
            let bytes = serde_json::to_vec(&raw).map_err(|error| error.to_string())?;
            state
                .session
                .confirm_order(&mut state.engine, command_id, &bytes, now, now)?;
        }
        let now = clock.at(clock.now)?;
        let mut orders = self.account_orders(&state.session.binding, "")?;
        let evidence_hash = hash(
            serde_json::to_vec(&(self.cash()?, self.position(), &orders))
                .map_err(|error| error.to_string())?
                .as_slice(),
        );
        for order in &mut orders {
            order.evidence_hash.clone_from(&evidence_hash);
        }
        let private_watermarks = state
            .engine
            .state()
            .source_sequences
            .iter()
            .filter(|(source, _)| source.starts_with("private/"))
            .map(|(source, (sequence, _))| (source.clone(), *sequence))
            .collect();
        let coverage = exchange_connectors::reconcile::Coverage {
            started_ns: now,
            completed_ns: now,
            private_watermarks,
            fills_complete: true,
            cash_complete: true,
            orders_complete: true,
            equivalent_cash: self.cash()?,
            equivalent_cash_tolerance: 0,
            position: self.position(),
            evidence_hashes: vec![evidence_hash],
        };
        let report = state
            .session
            .recover(&mut state.engine, coverage, &orders)?;
        if !report.issues.is_empty() {
            return Err(format!(
                "L3 authoritative reconciliation failed: {:?}",
                report.issues
            ));
        }
        Ok(())
    }

    fn bootstrap_account(&self, _engine: &Engine) -> Result<(i64, i128, String)> {
        let position = self.position();
        let cash = self.cash()?;
        let evidence_hash = hash(
            serde_json::to_vec(&(position, cash))
                .map_err(|error| error.to_string())?
                .as_slice(),
        );
        Ok((position, cash, evidence_hash))
    }

    fn health_account(&self, engine: &Engine) -> Result<(i128, i64)> {
        let state = engine.state();
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("L3 account health has no Core official mark")?
            .price_atoms;
        let tick = state.config.contract.units().tick;
        if tick <= 0 || mark <= 0 || mark % tick != 0 {
            return Err("L3 account health mark is not tick aligned".into());
        }
        Ok((self.wealth(mark / tick)?, self.position()))
    }
}

fn service<V: CommandSink>(
    r: &mut ReleaseState,
    venue: &mut V,
    clock: &mut Clock,
    commands: &mut BTreeMap<String, u64>,
) -> Result<()> {
    let mut last_decide = false;
    for _ in 0..32 {
        let mut now = clock.now;
        if r.engine.state().recovery.is_none() {
            if r.engine.state().book.invalid.is_none() && r.engine.state().official_mark.is_some() {
                // The triggering mark/book batch may already have initialized
                // the posterior at this exact receive time. Empty-account
                // reconciliation is another private observation, so give it
                // a distinct monotonic instant before entering Session.
                clock.tick()?;
                now = clock.now;
                let (position, equivalent_cash, evidence_hash) =
                    venue.bootstrap_account(&r.engine)?;
                r.bootstrap(now, position, equivalent_cash, evidence_hash)?;
            } else {
                return Ok(());
            }
        }
        let id = r.next_id()?;
        let safety = r
            .engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|c| r.engine.state().safety_sendable(*c, now));
        let work = match safety {
            Some(command_id) => Work::Submit { command_id },
            None => r
                .engine
                .next_work(now, id)
                .map_err(|error| format!("Core work scheduling failed: {error}"))?,
        };
        let name = format!("{work:?}");
        count(
            &mut r.stats.work,
            name.split([' ', '{', '(']).next().unwrap_or(""),
        )?;
        match work {
            Work::Submit { command_id } => {
                let command = r
                    .engine
                    .take_command(command_id, now, ReleaseState::accounting(now))
                    .map_err(|error| format!("Core command admission failed: {error}"))?;
                let lot = r.engine.state().config.contract.units().lot;
                let tick = r.engine.state().config.contract.units().tick;
                let trace_command = command.clone();
                let scale_price = |price: i64| -> Result<i64> {
                    price
                        .checked_mul(tick)
                        .ok_or_else(|| "simulated command price overflow".into())
                };
                let scale_quantity = |lots: i64| -> Result<i64> {
                    lots.checked_mul(lot)
                        .ok_or_else(|| "simulated command quantity overflow".into())
                };
                let arrival = match command.action {
                    Action::Post {
                        key,
                        side,
                        price,
                        lots,
                    } => Arrival::Post {
                        command_id,
                        order_id: key.id,
                        side,
                        price: scale_price(price)?,
                        total: scale_quantity(lots)?,
                    },
                    Action::Cancel { key } => Arrival::Cancel {
                        command_id,
                        order_id: key.id,
                    },
                    Action::Amend {
                        key,
                        price,
                        total_lots,
                        ..
                    } => Arrival::Amend {
                        command_id,
                        order_id: key.id,
                        price: scale_price(price)?,
                        total: scale_quantity(total_lots)?,
                    },
                    Action::Reduce { side, lots, limit } => Arrival::Reduce {
                        command_id,
                        side,
                        total: scale_quantity(lots)?,
                        limit: limit.map(scale_price).transpose()?,
                    },
                };
                let kind = match &arrival {
                    Arrival::Post { .. } => "post",
                    Arrival::Cancel { .. } => "cancel",
                    Arrival::Amend { .. } => "amend",
                    Arrival::Reduce { .. } => "reduce",
                };
                count(commands, kind)?;
                venue.submit_arrival(now, arrival)?;
                r.record_virtual_submission(&trace_command, now)?;
                clock.tick()?;
            }
            Work::RefreshHealth => {
                if r.engine
                    .state()
                    .commands
                    .values()
                    .any(|c| matches!(c.status, CommandStatus::Attempted | CommandStatus::Unknown))
                {
                    return Ok(());
                }
                r.health(now, venue)
                    .map_err(|error| format!("simulated account health refresh failed: {error}"))?;
                clock.tick()?;
            }
            Work::RenewDeadman => {
                r.engine
                    .apply(Event::DeadmanRequested { now_ns: now })
                    .map_err(|error| {
                        format!(
                            "simulated deadman request failed: {error}; system_health={:?}; account_health={:?}; now={now}",
                            r.engine.state().system_health,
                            r.engine.state().health,
                        )
                    })?;
                let generation = r
                    .engine
                    .state()
                    .safety
                    .renewal
                    .as_ref()
                    .map_or(0, |x| x.generation);
                let countdown_ms = r.engine.state().config.safety_policy.countdown_ms;
                r.engine.apply(Event::DeadmanConfirmed {
                    now_ns: now,
                    generation,
                    countdown_ms,
                })?;
                clock.tick()?;
            }
            Work::ExpireUnsent { at_ns } => {
                r.engine.apply(Event::ExpireUnsent { now_ns: at_ns })?;
            }
            Work::Withdraw { command_id } => {
                r.engine.apply(Event::WithdrawUnsent {
                    command_id,
                    now_ns: now,
                })?;
            }
            Work::Emergency { ref plan, ref exit } if !plan.commands.is_empty() => {
                r.engine.apply(Event::SafeExit {
                    exit: exit.clone(),
                    plan: plan.clone(),
                    now_ns: now,
                    expires_ns: now
                        .checked_add(3_000_000_000)
                        .ok_or("simulated safe-exit deadline overflow")?,
                })?;
            }
            Work::FinishSession => {
                r.engine.apply(Event::CompleteSession)?;
            }
            Work::DecideContinuous { .. } => {
                if last_decide {
                    return Ok(());
                }
                last_decide = true;
                let before = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                r.session.tick_model(&mut r.engine, now)?;
                clock.tick()?;
                let after = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                if before != after {
                    r.stats.decisions = r
                        .stats
                        .decisions
                        .checked_add(1)
                        .ok_or("replay decision count overflow")?;
                    r.note_decision()?;
                }
            }
            Work::Reconcile => {
                venue.reconcile_pending(r, clock)?;
                clock.tick()?;
            }
            // These tasks are driven by the outer market scheduler, which
            // supplies the next canonical frame or advances to the review
            // deadline before calling service again.
            Work::RefreshPublicBook | Work::WaitUntil { .. } | Work::Emergency { .. } => {
                return Ok(());
            }
        }
    }
    Err("production replay service exceeded its immediate work bound".into())
}

/// The replay's strictly increasing clock (receive nanoseconds).
struct Clock {
    now: u64,
}
impl Clock {
    fn at(&mut self, t: u64) -> Result<u64> {
        let next = self
            .now
            .checked_add(1_000)
            .ok_or("simulated clock overflow")?;
        self.now = t.max(next);
        Ok(self.now)
    }
    fn tick(&mut self) -> Result<()> {
        self.now = self
            .now
            .checked_add(1_000)
            .ok_or("simulated clock overflow")?;
        Ok(())
    }
}

/// Deliver the release's due reports through the session's canonical entry.
fn deliver_release(
    r: &mut ReleaseState,
    venue: &mut Venue,
    clock: &mut Clock,
    until: u64,
    commands: &mut BTreeMap<String, u64>,
) -> Result<()> {
    while let Some(t) = venue.next_event() {
        if t > until {
            break;
        }
        clock.at(t)?;
        let book = r.engine.state().book.clone();
        venue.arrive(t, &book)?;
        for (_, report) in venue.due(t) {
            let now = clock.at(t)?;
            let symbol = r.engine.state().config.contract.identity.instrument.clone();
            let fact = report_fact(symbol, report)?;
            r.private_frame(now, vec![fact])?;
            clock.tick()?;
            let decided = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
            service(r, venue, clock, commands)?;
            let _ = decided;
        }
    }
    Ok(())
}

/// Obtain one independent virtual-account snapshot after simulated private
/// evidence. This is deliberately a read of L3 venue truth, not a copy of the
/// Core ledger; the Core reconciliation code compares the two.
fn reconcile_l3(
    state: &mut ReleaseState,
    execution: &crate::l3_execution::L3Execution,
    world: &crate::venue::Venue,
    now: u64,
    evidence_hash: String,
) -> Result<mm_core::recovery::Report> {
    let orders = execution.recovery_orders(&state.session.binding, world, &evidence_hash)?;
    let private_watermarks: BTreeMap<String, u64> = state
        .engine
        .state()
        .source_sequences
        .iter()
        .filter(|(source, _)| source.starts_with("private/"))
        .map(|(source, (sequence, _))| (source.clone(), *sequence))
        .collect();
    let coverage = exchange_connectors::reconcile::Coverage {
        started_ns: now,
        completed_ns: now,
        private_watermarks,
        fills_complete: true,
        cash_complete: true,
        orders_complete: true,
        equivalent_cash: execution.cash()?,
        equivalent_cash_tolerance: 0,
        position: execution.position(),
        evidence_hashes: vec![evidence_hash],
    };
    state.session.recover(&mut state.engine, coverage, &orders)
}

/// Compare Core's marked ledger with the independent virtual account using
/// the exact same mark. Cash/position reconciliation should imply equality;
/// keep the wealth contract explicit so divergent fee residuals or notional
/// scaling cannot be reported as a successful production replay.
fn verify_l3_wealth_agreement(
    state: &ReleaseState,
    execution: &crate::l3_execution::L3Execution,
) -> Result<WealthAgreement> {
    let core = state.engine.state();
    let mark = core
        .official_mark
        .as_ref()
        .ok_or("generated replay has no Core official mark for wealth agreement")?;
    let units = core.config.contract.units();
    if units.tick <= 0 || mark.price_atoms <= 0 || mark.price_atoms % units.tick != 0 {
        return Err("Core official mark is not aligned to the virtual contract tick".into());
    }
    let core_wealth = core
        .ledger
        .risk_wealth(mark.price_atoms, core.config.contract.money_decimals)?;
    let venue_wealth = execution.wealth(mark.price_atoms / units.tick)?;
    if core_wealth != venue_wealth {
        return Err(format!(
            "Core and L3 wealth disagree at the same mark: core={core_wealth}, venue={venue_wealth}"
        ));
    }
    Ok(WealthAgreement {
        mark_price_atoms: mark.price_atoms,
        core_wealth_atoms: core_wealth,
        virtual_wealth_atoms: venue_wealth,
    })
}

fn deliver_fixed(
    f: &mut Fixed,
    venue: &mut Venue,
    book: &mm_core::facts::Book,
    until: u64,
) -> Result<()> {
    while let Some(t) = venue.next_event() {
        if t > until {
            break;
        }
        venue.arrive(t, book)?;
        for (_, report) in venue.due(t) {
            match report {
                Report::Fill { side, quantity, .. } | Report::L3Fill { side, quantity, .. } => {
                    let delta = i64::from(side)
                        .checked_mul(quantity)
                        .ok_or("fixed replay fill position overflow")?;
                    f.position = f
                        .position
                        .checked_add(delta)
                        .ok_or("fixed replay position overflow")?;
                }
                Report::Receipt(receipt) => {
                    if receipt.terminal || !receipt.accepted {
                        for s in &mut f.side {
                            if s.is_some_and(|(id, _, _)| id == receipt.command_id) {
                                *s = None;
                            }
                        }
                    }
                }
                Report::Response { .. } => {
                    return Err("recorded L2 venue emitted a raw exchange response".into());
                }
                Report::L3OrderUpdate { .. } => {
                    return Err("recorded L2 venue emitted an L3-only order update".into());
                }
                Report::Timeout { .. } => {
                    return Err("recorded L2 venue emitted an L3-only timeout fault".into());
                }
            }
        }
    }
    Ok(())
}

/// The fixed-spread rule: one order per side at the touch while the
/// inventory has room; an order no longer at the touch is cancelled.
/// Commands carry the order id as their id.
fn fixed_rule(
    f: &mut Fixed,
    venue: &mut Venue,
    book: &mm_core::facts::Book,
    now: u64,
    lots: i64,
    max_inventory: i64,
    commands: &mut BTreeMap<String, u64>,
) -> Result<()> {
    if book.invalid.is_some() {
        return Ok(());
    }
    let (Some((&bid, _)), Some((&ask, _))) =
        (book.bids.last_key_value(), book.asks.first_key_value())
    else {
        return Ok(());
    };
    // Fills not yet reported cannot be known; the venue's resting set is not read.
    for (i, side) in [(0usize, 1i8), (1, -1)] {
        let touch = if side > 0 { bid } else { ask };
        match f.side[i] {
            None => {
                let delta = i64::from(side)
                    .checked_mul(lots)
                    .ok_or("fixed replay proposed position overflow")?;
                let after = f
                    .position
                    .checked_add(delta)
                    .ok_or("fixed replay proposed position overflow")?;
                let inventory = after
                    .checked_abs()
                    .ok_or("fixed replay position magnitude overflow")?;
                if inventory <= max_inventory {
                    f.next_id = f
                        .next_id
                        .checked_add(1)
                        .ok_or("fixed replay order id overflow")?;
                    let id = f.next_id;
                    venue.submit(
                        now,
                        Arrival::Post {
                            command_id: id,
                            order_id: id,
                            side,
                            price: touch,
                            total: lots,
                        },
                    )?;
                    count(commands, "post")?;
                    f.side[i] = Some((id, touch, false));
                }
            }
            Some((id, price, false)) if price != touch => {
                venue.submit(
                    now,
                    Arrival::Cancel {
                        command_id: id,
                        order_id: id,
                    },
                )?;
                count(commands, "cancel")?;
                f.side[i] = Some((id, price, true));
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Paired {
    pub a: String,
    pub b: String,
    pub queue: QueueBound,
    /// Number of accounting blocks with missing or invalid marked wealth on
    /// either side of the pair.
    pub unknown_mark_blocks: usize,
    pub blocks: usize,
    /// Paired mark-to-market comparison; null if either run has missing marks.
    pub per_hour_marked_usdc: Option<f64>,
    /// Resolved net comparison. `None` if close depth or any paired block is unknown.
    pub per_hour_usdc: Option<f64>,
    /// Widest 95 % circular block bootstrap interval of the per-hour
    /// difference over the block lengths.
    pub per_hour_95: Option<(f64, f64)>,
    pub by_block_length: BTreeMap<usize, Option<(f64, f64)>>,
}

/// Interpretation boundary for results; public-only queue simulations are
/// never reported as reproductions of an account's original execution.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayProvenance {
    RecordedPublicCounterfactual,
    GeneratedSyntheticMarket,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report_ {
    pub provenance: ReplayProvenance,
    pub options: Options,
    pub release_artifact_hash: Option<String>,
    pub seconds_replayed: f64,
    pub public_records: u64,
    pub market_records: u64,
    pub runs: Vec<RunReport>,
    pub paired: Vec<Paired>,
    pub reader: exchange_connectors::binance_recording::ReaderReport,
    pub market_refused: BTreeMap<String, u64>,
    pub assumptions: Vec<String>,
}
pub type SimReport = Report_;

/// The whole replay: the release (if given) and the fixed-spread baseline
/// under each queue bound, the no-trade baseline, on one pass over the
/// recording.
#[allow(clippy::too_many_arguments)]
pub fn run(
    binding: Binding,
    mut config: Config,
    release: Option<ModelRelease>,
    gate: Option<mm_core::joint::adverse_selection::GateTable>,
    options: Options,
    public: impl std::io::BufRead,
    market: impl std::io::BufRead,
    symbol: &str,
    scratch: &std::path::Path,
) -> Result<SimReport> {
    options.validate()?;
    let mut binding = binding;
    if let Some(r) = &release {
        config.contract = r
            .program
            .contract
            .clone()
            .ok_or("release program without a contract")?;
        binding.contract = config.contract.clone();
    }
    if let Some(g) = gate {
        config.fee_gate.adverse_selection = Some(g);
    }
    let contract = ContractSpec::from_contract(&config.contract)?;
    let units = *config.contract.units();
    let lot = units.lot;
    let usdc = 10f64.powi(i32::from(config.contract.money_decimals));
    std::fs::create_dir(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    let _scratch = tempdir::Dir(scratch.to_path_buf());
    // The market session: the production book every baseline reads.
    let mut market_engine = Engine::create(&scratch.join("market.wal"), config.clone(), 1 << 26)?;
    market_engine.set_journal_maximum_bytes(u64::MAX / 4)?;
    market_engine.set_group_commit(Some(mm_core::journal::GroupCommit {
        maximum_records: 65536,
        maximum_bytes: 64 << 20,
        maximum_age: std::time::Duration::from_secs(3600),
    }))?;
    let mut market_session = Session::new(binding.clone(), &market_engine)?;
    let mut runs: Vec<Run> = vec![];
    for (i, &queue) in options.queues.iter().enumerate() {
        if let Some(r) = &release {
            let variants = std::iter::once(("release", None)).chain(
                options
                    .release_recovery
                    .clone()
                    .map(|c| ("release_with_recovery", Some(c))),
            );
            for (j, (name, recovery)) in variants.enumerate() {
                let mut r = r.clone();
                if recovery.is_some() {
                    r.recovery = recovery.clone();
                }
                let mut state = ReleaseState::new(
                    binding.clone(),
                    config.clone(),
                    r,
                    &scratch.join(format!("release-{i}-{j}")),
                )?;
                state.stats.recovery = recovery;
                runs.push(Run {
                    name: name.into(),
                    venue: Venue::new(queue, contract.clone(), &options)?,
                    kind: Kind::Release(Box::new(state)),
                    tracker: None,
                    commands: BTreeMap::new(),
                });
            }
        }
        runs.push(Run {
            name: "fixed_spread".into(),
            venue: Venue::new(queue, contract.clone(), &options)?,
            kind: Kind::Fixed(Fixed::default()),
            tracker: None,
            commands: BTreeMap::new(),
        });
    }
    let fixed_lots = options
        .fixed_lots
        .checked_mul(lot)
        .ok_or("fixed-spread quantity overflow")?;
    let fixed_max = options
        .fixed_maximum_inventory_lots
        .checked_mul(lot)
        .ok_or("fixed-spread inventory overflow")?;
    let mut reader = Reader::new(public, market, symbol);
    let mut clocks: Vec<Clock> = runs.iter().map(|_| Clock { now: 0 }).collect();
    let mut market_refused = BTreeMap::new();
    let mut last_valid_book: Option<mm_core::facts::Book> = None;
    let mut last_trade = 0u64;
    let mut start = None;
    let mut last_t = 0u64;
    let mut public_records = 0u64;
    let mut market_records = 0u64;
    loop {
        let invalid = market_engine.state().book.invalid.is_some();
        let Some(record) = reader.next(invalid)? else {
            break;
        };
        match record {
            Record::Public {
                source,
                raw,
                receive_ns,
            } => {
                match source {
                    Source::Public => {
                        public_records = public_records
                            .checked_add(1)
                            .ok_or("public record count overflow")?;
                    }
                    Source::Market => {
                        market_records = market_records
                            .checked_add(1)
                            .ok_or("market record count overflow")?;
                    }
                }
                let t = receive_ns;
                last_t = t;
                let start_t = *start.get_or_insert(t);
                // The production book for the baselines.
                if let Err(e) = market_session.public_at(&mut market_engine, &raw, t, t) {
                    count(&mut market_refused, &e)?;
                }
                let book = market_engine.state().book.clone();
                if book.invalid.is_none() && book.coverage.is_some() {
                    last_valid_book = Some(book.clone());
                }
                // A new public trade (one aggregate trade per frame).
                let trade = market_engine
                    .state()
                    .last_public_trade
                    .clone()
                    .filter(|p| p.trade_id > last_trade);
                let trade = trade.map(|p| {
                    last_trade = p.trade_id;
                    let quantity = protocol::AggTrade::parse(&raw)
                        .ok()
                        .and_then(|a| a.normal_quantity)
                        .map(|n| {
                            let d = i32::from(units.quantity_decimals) - i32::from(n.scale);
                            if d >= 0 {
                                n.atoms * 10i128.pow(d as u32)
                            } else {
                                n.atoms / 10i128.pow((-d) as u32)
                            }
                        })
                        .and_then(|q| i64::try_from(q).ok())
                        .unwrap_or(p.quantity);
                    (if p.side > 0 { 1i8 } else { -1 }, p.price, quantity)
                });
                for (run, clock) in runs.iter_mut().zip(clocks.iter_mut()) {
                    if run.tracker.is_none() {
                        run.tracker = Some(Tracker::new(
                            start_t,
                            options
                                .block_ms
                                .checked_mul(1_000_000)
                                .ok_or("replay tracker block duration overflow")?,
                        )?);
                    }
                    let tracker = run.tracker.as_mut().ok_or("replay tracker missing")?;
                    match &mut run.kind {
                        Kind::Release(r) => {
                            deliver_release(
                                r,
                                &mut run.venue,
                                clock,
                                t.saturating_sub(1),
                                &mut run.commands,
                            )?;
                            let now = clock.at(t)?;
                            // The private connection's keepalive (the
                            // service's user-data stream stays open).
                            if now >= r.private_transport_ns.saturating_add(1_000_000_000) {
                                r.session.transport_at(&mut r.engine, true, now, now)?;
                                r.private_transport_ns = now;
                            }
                            service(r, &mut run.venue, clock, &mut run.commands)?;
                            let now = clock.at(now)?;
                            let before =
                                r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                            if let Err(e) = r.session.public_at(&mut r.engine, &raw, now, now) {
                                count(&mut r.stats.refused, &format!("public: {e}"))?;
                            }
                            let after = r.engine.state().last_continuous.as_ref().map(|l| l.now_ns);
                            if before != after {
                                r.stats.decisions = r
                                    .stats
                                    .decisions
                                    .checked_add(1)
                                    .ok_or("replay decision count overflow")?;
                                r.note_decision()?;
                            }
                            if r.stats.fault_after_s.is_none()
                                && r.engine.state().model_fault.is_some()
                            {
                                r.stats.fault_after_s = Some((now - start_t) as f64 * 1e-9);
                            }
                            let own_book = r.engine.state().book.clone();
                            if let Some((taker, price, q)) = trade {
                                run.venue.trade(now, taker, price, q)?;
                            }
                            run.venue.cross(now, &own_book)?;
                            clock.tick()?;
                            service(r, &mut run.venue, clock, &mut run.commands)?;
                            tracker.observe(t, &run.venue, mid2(&own_book), lot, usdc)?;
                        }
                        Kind::Fixed(f) => {
                            deliver_fixed(f, &mut run.venue, &book, t.saturating_sub(1))?;
                            if let Some((taker, price, q)) = trade {
                                run.venue.trade(t, taker, price, q)?;
                            }
                            run.venue.cross(t, &book)?;
                            fixed_rule(
                                f,
                                &mut run.venue,
                                &book,
                                t,
                                fixed_lots,
                                fixed_max,
                                &mut run.commands,
                            )?;
                            tracker.observe(t, &run.venue, mid2(&book), lot, usdc)?;
                        }
                    }
                }
            }
            Record::Disconnect { .. } => {
                market_session.disconnect(&mut market_engine, false)?;
                for run in &mut runs {
                    if let Kind::Release(r) = &mut run.kind {
                        r.session.disconnect(&mut r.engine, false)?;
                    }
                }
            }
            Record::MarketGap { receive_ns, reason } => {
                count(&mut market_refused, &format!("market_gap_{reason}"))?;
                for (run, clock) in runs.iter_mut().zip(clocks.iter_mut()) {
                    if let Kind::Release(r) = &mut run.kind
                        && r.engine.state().continuous_state.is_some()
                    {
                        let now = clock.at(receive_ns)?;
                        r.engine.apply(Event::ModelUnavailable {
                            reason: format!("recorded_market_gap:{reason}"),
                            now_ns: now,
                        })?;
                    }
                }
            }
        }
    }
    let start = start.ok_or("empty recording")?;
    let close_book = last_valid_book.ok_or("no valid book in the recording")?;
    let mut reports = vec![];
    for run in &mut runs {
        // Reports still in flight reach the venue's account already; the
        // position is the venue's.
        if run.tracker.is_none() {
            run.tracker = Some(Tracker::new(
                start,
                options
                    .block_ms
                    .checked_mul(1_000_000)
                    .ok_or("replay tracker block duration overflow")?,
            )?);
        }
        let tracker = run.tracker.as_mut().ok_or("replay tracker missing")?;
        let m2 = mid2(&close_book);
        tracker.observe(last_t, &run.venue, m2, lot, usdc)?;
        let final_elapsed = last_t
            .checked_sub(tracker.last_t)
            .ok_or("replay tracker final elapsed time underflow")?;
        let final_time = tracker.time_at.entry(tracker.last_pos).or_default();
        *final_time = final_time
            .checked_add(final_elapsed)
            .ok_or("replay final inventory time overflow")?;
        let before = run.venue.wealth(m2)?;
        let close = liquidation(
            &close_book,
            &contract,
            run.venue.position(),
            options.taker_fee_millibp,
        )?;
        let close_covered = close.is_some();
        let close_marked = match (close, m2) {
            (Some(close), Some(mid2)) => {
                let mark_adjustment = contract
                    .notional_atoms(i128::from(mid2), i128::from(run.venue.position()))?
                    .checked_div(-2)
                    .ok_or("simulated marked close overflow")?;
                Some(
                    close
                        .checked_add(mark_adjustment)
                        .ok_or("simulated marked close overflow")?,
                )
            }
            _ => None,
        };
        let net = if let Some(close) = close {
            Some(
                run.venue
                    .cash()?
                    .checked_add(close)
                    .ok_or("simulated net cash overflow")?,
            )
        } else {
            None
        };
        let mut mark_blocks = tracker.blocks.clone();
        let mark_tail = if tracker.mark_unavailable {
            None
        } else {
            before
                .map(|wealth| {
                    wealth
                        .checked_sub(tracker.last_wealth)
                        .ok_or("simulated mark wealth delta overflow")
                        .map(|delta| delta as f64 / usdc)
                })
                .transpose()?
        };
        if mark_tail.is_some_and(|value| !value.is_finite()) {
            return Err("simulated mark wealth is not finite".into());
        }
        mark_blocks.push(mark_tail);
        let mut blocks = mark_blocks.clone();
        if let Some(tail) = blocks.last_mut() {
            *tail = tail
                .zip(close_marked.map(|close| close as f64 / usdc))
                .map(|(mark, close)| mark + close);
        }
        if blocks.iter().flatten().any(|value| !value.is_finite()) {
            return Err("simulated close wealth is not finite".into());
        }
        let total = tracker.time_at.values().try_fold(0u64, |sum, value| {
            sum.checked_add(*value)
                .ok_or("replay inventory time total overflow")
        })?;
        let release = match &mut run.kind {
            Kind::Release(r) => {
                let wal_replay = verify_wal_replay(&mut r.engine, &r._dir.0.join("core.wal"))?;
                let state = r.engine.state();
                let mut stats = r.stats.clone();
                stats.wal_replay = Some(wal_replay);
                stats.engine_wealth_usdc = state.official_mark.as_ref().and_then(|m| {
                    state
                        .ledger
                        .trading_wealth(m.price_atoms, state.config.contract.money_decimals)
                        .ok()
                        .map(|w| (w - state.config.initial_cash) as f64 / usdc)
                });
                stats.engine_position_lots = state.ledger.position as f64 / lot as f64;
                stats.halts = state.halted.iter().cloned().collect();
                stats.model_fault = state.model_fault.clone();
                stats.model_outages = state.model_outages;
                Some(stats)
            }
            Kind::Fixed(_) => None,
        };
        reports.push(RunReport {
            strategy: run.name.clone(),
            queue: run.venue.queue,
            net_usdc: net.map(|value| value as f64 / usdc),
            net_before_close_usdc: before.map(|value| value as f64 / usdc),
            close_usdc: close_marked.map(|value| value as f64 / usdc),
            close_covered,
            fees_usdc: run.venue.fees_fine()? as f64 / 1e18,
            maker_fills: run.venue.maker_fills,
            taker_fills: run.venue.taker_fills,
            volume_lots: run.venue.volume as f64 / lot as f64,
            rejected_posts: run.venue.rejected_posts,
            final_position_lots: run.venue.position() as f64 / lot as f64,
            inventory_time_share: tracker
                .time_at
                .iter()
                .map(|(k, v)| ((k / lot).to_string(), *v as f64 / total.max(1) as f64))
                .collect(),
            inventory_path: tracker.path.clone(),
            hourly_wealth_usdc: tracker.hourly.clone(),
            blocks,
            mark_blocks,
            commands: run.commands.clone(),
            release,
        });
    }
    // No trade: zero in every block, by construction.
    let nblocks = reports.iter().map(|r| r.blocks.len()).max().unwrap_or(0);
    for &queue in &options.queues {
        reports.push(RunReport {
            strategy: "no_trade".into(),
            queue,
            net_usdc: Some(0.0),
            close_usdc: Some(0.0),
            blocks: vec![Some(0.0); nblocks],
            mark_blocks: vec![Some(0.0); nblocks],
            close_covered: true,
            ..Default::default()
        });
    }
    let blocks_per_hour = 3_600_000.0 / options.block_ms as f64;
    let mut paired = vec![];
    for &queue in &options.queues {
        let find = |s: &str| reports.iter().find(|r| r.strategy == s && r.queue == queue);
        let pairs = [
            ("release", "no_trade"),
            ("release", "fixed_spread"),
            ("release_with_recovery", "no_trade"),
            ("release_with_recovery", "fixed_spread"),
            ("fixed_spread", "no_trade"),
        ];
        for (a, b) in pairs {
            let (Some(ra), Some(rb)) = (find(a), find(b)) else {
                continue;
            };
            let n = ra.mark_blocks.len().max(rb.mark_blocks.len());
            let marked_diff: Vec<f64> = (0..n)
                .filter_map(|i| {
                    Some(ra.mark_blocks.get(i).copied()?? - rb.mark_blocks.get(i).copied()??)
                })
                .collect();
            let unknown_mark_blocks = n.saturating_sub(marked_diff.len());
            let marked_mean = (n > 0 && unknown_mark_blocks == 0)
                .then(|| marked_diff.iter().sum::<f64>() / n as f64);
            let diff: Vec<f64> = (0..n)
                .filter_map(|i| Some(ra.blocks.get(i).copied()?? - rb.blocks.get(i).copied()??))
                .collect();
            let resolved = n > 0 && ra.close_covered && rb.close_covered && diff.len() == n;
            let mean = resolved.then(|| diff.iter().sum::<f64>() / n as f64);
            let mut by = BTreeMap::new();
            let mut widest: Option<(f64, f64)> = None;
            for &l in &options.bootstrap_block_lengths {
                let ci = resolved
                    .then(|| {
                        passive_replay::circular_block_bootstrap_95(
                            &diff,
                            l,
                            options.bootstrap,
                            options.seed,
                        )
                    })
                    .flatten()
                    .map(|(lo, hi)| (lo * blocks_per_hour, hi * blocks_per_hour));
                if let Some((lo, hi)) = ci {
                    widest = Some(match widest {
                        Some((a, b)) if b - a >= hi - lo => (a, b),
                        _ => (lo, hi),
                    });
                }
                by.insert(l, ci);
            }
            paired.push(Paired {
                a: a.into(),
                b: b.into(),
                queue,
                unknown_mark_blocks,
                blocks: n,
                per_hour_marked_usdc: marked_mean.map(|value| value * blocks_per_hour),
                per_hour_usdc: mean.map(|value| value * blocks_per_hour),
                per_hour_95: widest,
                by_block_length: by,
            });
        }
    }
    Ok(Report_ {
        provenance: ReplayProvenance::RecordedPublicCounterfactual,
        options,
        release_artifact_hash: release.as_ref().map(|r| r.artifact_hash.clone()),
        seconds_replayed: (last_t - start) as f64 * 1e-9,
        public_records,
        market_records,
        runs: reports,
        paired,
        reader: reader.report.clone(),
        market_refused,
        assumptions: vec![
            "hypothetical own orders: no market impact; queue position bracketed by front/back".into(),
            "account health is supplied by the replay (equity = engine ledger wealth at the mark) whenever the scheduler asks and no command is in flight; deadman renewals are confirmed at once; one complete reconciliation of an empty account at the start".into(),
            "fees: maker and taker rates are inputs, not account rates".into(),
            "the closing sweep takes the last valid book at the end with the taker fee; if visible L2 depth cannot resolve the position, terminal value and resolved net are omitted rather than extrapolated".into(),
            "model structural error is not estimated by replay; only the release's declared error budget is reported".into(),
            "public data cannot identify own queue position, cancel races or actual fees; a restricted live experiment is needed (FINAL_SYSTEM_DESIGN 16.4)".into(),
        ],
    })
}

/// The same production replay fed by a deterministic high-frequency market
/// generated from the simulation process. Recorded and generated public wire
/// payloads enter `Session::public_at`; generated L3 execution evidence returns
/// through the session's private decoder before it reaches Core.
#[derive(Debug, Clone, Serialize)]
pub struct GeneratedReport {
    pub generator: crate::recording::Report,
    pub public_sha256: String,
    pub market_sha256: String,
    pub simulation: SimReport,
}

fn generated_payloads(bytes: &[u8]) -> Result<Vec<(Vec<u8>, u64)>> {
    let mut frames = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let envelope: Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        let receive_ns = envelope["m"]
            .as_u64()
            .ok_or("generated frame lacks receive time")?;
        let raw = if envelope["mk"] == "snapshot" {
            envelope["body"]
                .as_str()
                .ok_or("generated snapshot lacks raw body")?
                .as_bytes()
                .to_vec()
        } else {
            serde_json::to_vec(
                envelope["r"]["data"]
                    .as_object()
                    .ok_or("generated frame lacks Binance data object")?,
            )
            .map_err(|e| e.to_string())?
        };
        frames.push((raw, receive_ns));
    }
    Ok(frames)
}

#[allow(clippy::too_many_arguments)]
fn feed_generated_stream(
    state: &mut ReleaseState,
    execution: &mut crate::l3_execution::L3Execution,
    clock: &mut Clock,
    commands: &mut BTreeMap<String, u64>,
    bytes: &[u8],
    source: &str,
    start_ns: u64,
) -> Result<u64> {
    let mut delivered = 0;
    for (raw, receive_ns) in generated_payloads(bytes)? {
        let now = clock.at(receive_ns)?;
        let before = state
            .engine
            .state()
            .last_continuous
            .as_ref()
            .map(|l| l.now_ns);
        state
            .session
            .public_at(&mut state.engine, &raw, now, now)
            .map_err(|error| {
                format!("generated {source} frame rejected by production Session: {error}")
            })?;
        let after = state
            .engine
            .state()
            .last_continuous
            .as_ref()
            .map(|l| l.now_ns);
        if before != after {
            add_counter(
                &mut state.stats.decisions,
                1,
                "replay decision count overflow",
            )?;
            state.note_decision()?;
        }
        if state.stats.fault_after_s.is_none() && state.engine.state().model_fault.is_some() {
            state.stats.fault_after_s = Some(now.saturating_sub(start_ns) as f64 * 1e-9);
        }
        if now >= state.private_transport_ns.saturating_add(1_000_000_000) {
            state
                .session
                .transport_at(&mut state.engine, true, now, now)?;
            state.private_transport_ns = now;
        }
        service(state, execution, clock, commands)?;
        add_counter(
            &mut delivered,
            1,
            "generated delivered frame count overflow",
        )?;
    }
    Ok(delivered)
}

fn deliver_l3_reports(
    state: &mut ReleaseState,
    execution: &mut crate::l3_execution::L3Execution,
    world: &crate::venue::Venue,
    clock: &mut Clock,
    commands: &mut BTreeMap<String, u64>,
    until: u64,
) -> Result<()> {
    for (at, report) in execution.due(until) {
        let now = clock.at(at)?;
        match report {
            Report::L3Fill { .. } => {
                if let Report::L3Fill { trade_id, .. } = &report
                    && execution.fill_was_recovered(*trade_id)
                {
                    continue;
                }
                let raw = l3_private_fill(&state.session.binding, &report, now)?;
                state
                    .session
                    .private_at(&mut state.engine, raw.as_bytes(), now, now)?;
                let evidence_hash = hash(raw.as_bytes());
                reconcile_l3(state, execution, world, now, evidence_hash)?;
                state
                    .session
                    .transport_at(&mut state.engine, true, now, now)?;
            }
            Report::L3OrderUpdate { .. } => {
                let raw = l3_private_order_update(&state.session.binding, &report, now)?;
                state
                    .session
                    .private_at(&mut state.engine, raw.as_bytes(), now, now)?;
                let evidence_hash = hash(raw.as_bytes());
                reconcile_l3(state, execution, world, now, evidence_hash)?;
            }
            report @ Report::Receipt(_) => {
                let Report::Receipt(receipt) = report else {
                    unreachable!()
                };
                if !receipt.accepted {
                    return Err(
                        "L3 command rejection must arrive as a Binance REST response".into(),
                    );
                }
                let evidence_hash = hash(receipt.evidence.as_bytes());
                // The simulated venue answers the same production order
                // status query and parser used after an uncertain write.
                confirmable_l3_receipt(state, receipt.command_id, &receipt, now)?;
                reconcile_l3(state, execution, world, now, evidence_hash)?;
            }
            Report::Timeout { command_id } => {
                state.engine.apply(Event::Timeout { command_id })?;
            }
            Report::Response {
                command_id,
                status,
                body,
            } => {
                let evidence_hash = hash(&body);
                let amend_gtx_cancel = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value["code"].as_i64())
                    == Some(-5022)
                    && state
                        .engine
                        .state()
                        .commands
                        .get(&command_id)
                        .is_some_and(|intent| {
                            matches!(intent.command.action, Action::Amend { .. })
                        });
                let response = exchange_connectors::rest::Response {
                    complete: true,
                    status,
                    body,
                    retry_after_seconds: None,
                    counters: Default::default(),
                };
                let _uncertainty =
                    state
                        .session
                        .order_response(&mut state.engine, command_id, &response)?;
                if !amend_gtx_cancel {
                    reconcile_l3(state, execution, world, now, evidence_hash)?;
                }
            }
            Report::Fill { .. } => {
                return Err(
                    "L3 execution returned an L2 fill without Binance private evidence".into(),
                );
            }
        }
        clock.tick()?;
        service(state, execution, clock, commands)?;
    }
    Ok(())
}

/// Stop admitting risk at the generated-market horizon, then settle every
/// command through Core and the virtual venue before valuing the final
/// position. The simulator must not silently erase Core-owned orders.
#[allow(clippy::too_many_arguments)]
fn drain_generated_tail(
    state: &mut ReleaseState,
    execution: &mut crate::l3_execution::L3Execution,
    market: &mut crate::recording::GeneratedMarket,
    clock: &mut Clock,
    commands: &mut BTreeMap<String, u64>,
    public_records: &mut u64,
    market_records: &mut u64,
    start_ns: u64,
) -> Result<()> {
    state.engine.apply(Event::Trip {
        reason: mm_core::engine::SHUTDOWN_HALT.into(),
    })?;
    service(state, execution, clock, commands)?;

    // The bound protects offline runs from a simulator/controller livelock;
    // reaching it is a failed replay, never a successful close.
    for _ in 0..100_000 {
        let Some(next) = execution.next_event() else {
            service(state, execution, clock, commands)?;
            let core = state.engine.state();
            let unresolved = core.commands.values().any(|intent| {
                matches!(
                    intent.status,
                    CommandStatus::Prepared
                        | CommandStatus::Waiting
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
            });
            if unresolved
                || core.orders.values().any(|order| !order.order.terminal)
                || !market.venue.book.own_orders().is_empty()
            {
                return Err("generated replay ended with unsettled Core or L3 orders".into());
            }
            return Ok(());
        };

        let at = next.max(clock.now).max(market.venue.time.0);
        clock.at(at)?;
        let own_fills = execution.arrive(&mut market.venue, at)?;
        if let Some(depth) = market.capture_own_book_change(at)? {
            add_counter(
                public_records,
                feed_generated_stream(
                    state,
                    execution,
                    clock,
                    commands,
                    &depth,
                    "public_shutdown",
                    start_ns,
                )?,
                "generated public record count overflow",
            )?;
        }
        let own_trades = market.capture_own_fills(at, &own_fills)?;
        if !own_trades.is_empty() {
            add_counter(
                market_records,
                feed_generated_stream(
                    state,
                    execution,
                    clock,
                    commands,
                    &own_trades,
                    "market_shutdown",
                    start_ns,
                )?,
                "generated market record count overflow",
            )?;
        }
        deliver_l3_reports(state, execution, &market.venue, clock, commands, at)?;
        service(state, execution, clock, commands)?;
    }
    Err("generated replay did not settle within the shutdown event bound".into())
}

fn confirmable_l3_receipt(
    state: &mut ReleaseState,
    command_id: u64,
    receipt: &mm_core::engine::Receipt,
    now: u64,
) -> Result<()> {
    let intent = state
        .engine
        .state()
        .commands
        .get(&command_id)
        .ok_or("L3 receipt has no durable command")?;
    let units = state.session.binding.contract.units();
    let (order_id, side, price) = match &intent.command.action {
        Action::Post {
            key, side, price, ..
        } => (key.id, *side, *price),
        Action::Cancel { key } => {
            let order = state
                .engine
                .state()
                .orders
                .get(&key.id)
                .ok_or("L3 cancel receipt has no managed order")?;
            (
                key.id,
                i8::try_from(order.order.side).map_err(|_| "managed order side overflow")?,
                order.price,
            )
        }
        Action::Amend { key, price, .. } => {
            let order = state
                .engine
                .state()
                .orders
                .get(&key.id)
                .ok_or("L3 amend receipt has no managed order")?;
            (
                key.id,
                i8::try_from(order.order.side).map_err(|_| "managed order side overflow")?,
                *price,
            )
        }
        Action::Reduce { side, limit, .. } => {
            state
                .engine
                .state()
                .orders
                .get(&command_id)
                .ok_or("L3 reduce receipt has no managed order")?;
            // The mark stored on a market Reduce is Core bookkeeping only;
            // Binance reports p=0 for MARKET orders.
            (command_id, *side, limit.unwrap_or(0))
        }
    };
    let status = if receipt.terminal {
        if receipt.filled == receipt.total {
            "FILLED"
        } else if matches!(&intent.command.action, Action::Reduce { .. }) {
            "EXPIRED"
        } else {
            "CANCELED"
        }
    } else if receipt.filled > 0 {
        "PARTIALLY_FILLED"
    } else {
        "NEW"
    };
    let raw = serde_json::json!({
        "symbol": state.session.binding.contract.identity.instrument,
        "positionSide": "BOTH",
        "status": status,
        "clientOrderId": state.session.binding.client_id(order_id)?,
        "orderId": order_id,
        "price": scaled_decimal(i128::from(price), units.price_decimals)?,
        "side": if side > 0 { "BUY" } else { "SELL" },
        "origQty": scaled_decimal(i128::from(receipt.total), units.quantity_decimals)?,
        "executedQty": scaled_decimal(i128::from(receipt.filled), units.quantity_decimals)?,
    });
    let bytes = serde_json::to_vec(&raw).map_err(|error| error.to_string())?;
    state
        .session
        .confirm_order(&mut state.engine, command_id, &bytes, now, now)?;
    Ok(())
}

fn scaled_decimal(value: i128, decimals: u8) -> Result<String> {
    let negative = value < 0;
    let magnitude = value.checked_abs().ok_or("decimal magnitude overflow")?;
    let scale = 10i128
        .checked_pow(u32::from(decimals))
        .ok_or("decimal scale overflow")?;
    let whole = magnitude / scale;
    if decimals == 0 {
        return Ok(format!("{}{whole}", if negative { "-" } else { "" }));
    }
    let fraction = magnitude % scale;
    Ok(format!(
        "{}{whole}.{fraction:0width$}",
        if negative { "-" } else { "" },
        width = usize::from(decimals)
    ))
}

fn l3_private_fill(binding: &Binding, report: &Report, receive_ns: u64) -> Result<String> {
    let Report::L3Fill {
        order_id,
        trade_id,
        side,
        quantity,
        price,
        order_price,
        order_type,
        time_in_force,
        reduce_only,
        maker,
        fee,
        fee_residual,
        total,
        cumulative,
        terminal,
    } = report
    else {
        return Err("L3 private fill encoder received a non-fill report".into());
    };
    let units = binding.contract.units();
    let client_id = binding.client_id(*order_id)?;
    let event_ms = receive_ns / 1_000_000;
    let fee_precision = 18u8
        .checked_sub(binding.contract.money_decimals)
        .ok_or("contract money precision exceeds private fee precision")?;
    let fee_scale = 10i128
        .checked_pow(u32::from(fee_precision))
        .ok_or("private fee scale overflow")?;
    let fee_fine = fee
        .checked_mul(fee_scale)
        .and_then(|value| value.checked_add(*fee_residual))
        .ok_or("private fee amount overflow")?;
    if *price <= 0 || units.tick <= 0 || *price % units.tick != 0 {
        return Err("private fill price does not align to contract tick".into());
    }
    let order_price_ticks = order_price / units.tick;
    let expiry_reason = if *terminal && *cumulative < *total {
        if *order_type == "MARKET" { 9 } else { 2 }
    } else {
        0
    };
    let payload = serde_json::json!({
        "e": "ORDER_TRADE_UPDATE",
        "E": event_ms,
        "T": event_ms,
        "o": {
            "s": binding.contract.identity.instrument,
            "c": client_id,
            "S": if *side > 0 { "BUY" } else { "SELL" },
            "o": order_type,
            "f": time_in_force,
            "q": scaled_decimal(i128::from(*total), units.quantity_decimals)?,
            "p": scaled_decimal(i128::from(order_price_ticks), units.price_decimals)?,
            "ap": "0",
            "sp": "0",
            "x": "TRADE",
            "X": if *cumulative >= *total {
                "FILLED"
            } else if *terminal {
                "EXPIRED"
            } else {
                "PARTIALLY_FILLED"
            },
            "i": order_id.to_string(),
            "l": scaled_decimal(i128::from(*quantity), units.quantity_decimals)?,
            "z": scaled_decimal(i128::from(*cumulative), units.quantity_decimals)?,
            "L": scaled_decimal(i128::from(*price), units.price_decimals)?,
            "N": binding.contract.identity.settlement_currency,
            "n": scaled_decimal(fee_fine, 18)?,
            "T": event_ms,
            "t": trade_id.to_string(),
            "b": "0",
            "a": "0",
            "m": maker,
            "R": reduce_only,
            "ot": order_type,
            "wt": "CONTRACT_PRICE",
            "ps": "BOTH",
            "cp": false,
            "rp": "0",
            "V": "NONE",
            "er": expiry_reason.to_string()
        }
    });
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn l3_private_order_update(binding: &Binding, report: &Report, receive_ns: u64) -> Result<String> {
    let Report::L3OrderUpdate {
        order_id,
        side,
        price,
        total,
        filled,
        status,
        execution_type,
    } = report
    else {
        return Err("L3 private order encoder received a non-order report".into());
    };
    let units = binding.contract.units();
    if ![-1, 1].contains(side)
        || *price <= 0
        || *total <= 0
        || *filled < 0
        || *filled > *total
        || !matches!((*status, *execution_type), ("CANCELED", "CANCELED"))
    {
        return Err("invalid L3 terminal order update".into());
    }
    let event_ms = receive_ns / 1_000_000;
    let payload = serde_json::json!({
        "e": "ORDER_TRADE_UPDATE",
        "E": event_ms,
        "T": event_ms,
        "o": {
            "s": binding.contract.identity.instrument,
            "c": binding.client_id(*order_id)?,
            "S": if *side > 0 { "BUY" } else { "SELL" },
            "o": "LIMIT",
            "f": "GTX",
            "q": scaled_decimal(i128::from(*total), units.quantity_decimals)?,
            "p": scaled_decimal(i128::from(*price), units.price_decimals)?,
            "ap": "0",
            "sp": "0",
            "x": execution_type,
            "X": status,
            "i": order_id.to_string(),
            "l": "0",
            "z": scaled_decimal(i128::from(*filled), units.quantity_decimals)?,
            "L": "0",
            "N": binding.contract.identity.settlement_currency,
            "n": "0",
            "t": 0,
            "m": false,
            "R": false,
            "wt": "CONTRACT_PRICE",
            "ot": "LIMIT",
            "ps": "BOTH",
            "cp": false,
            "rp": "0",
            "V": "NONE",
            "er": "0"
        }
    });
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn report_fact(symbol: String, report: Report) -> Result<Fact> {
    Ok(match report {
        Report::Fill {
            order_id,
            trade_id,
            side,
            quantity,
            price,
            fee,
            fee_residual,
        } => Fact::Fill {
            order_id,
            trade: mm_core::ledger::Trade {
                symbol,
                id: trade_id,
                side: i64::from(side),
                quantity,
                price,
                fee: Some(fee),
                fee_residual,
            },
        },
        Report::L3Fill {
            order_id,
            trade_id,
            side,
            quantity,
            price,
            fee,
            fee_residual,
            ..
        } => Fact::Fill {
            order_id,
            trade: mm_core::ledger::Trade {
                symbol,
                id: trade_id,
                side: i64::from(side),
                quantity,
                price,
                fee: Some(fee),
                fee_residual,
            },
        },
        Report::Receipt(receipt) => Fact::Receipt(receipt),
        Report::Response { .. } => {
            return Err("raw exchange response is not a canonical fact".into());
        }
        Report::L3OrderUpdate { .. } => {
            return Err("simulated private order update is not a canonical fact".into());
        }
        Report::Timeout { .. } => {
            return Err("simulated client timeout is not a canonical venue fact".into());
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn run_generated(
    mut binding: Binding,
    mut config: Config,
    release: Option<ModelRelease>,
    gate: Option<mm_core::joint::adverse_selection::GateTable>,
    options: Options,
    generated_spec: &crate::recording::Spec,
    symbol: &str,
    scratch: &std::path::Path,
) -> Result<GeneratedReport> {
    options.validate()?;
    let mut release =
        release.ok_or("generated production replay requires a frozen model release")?;
    config.contract = release
        .program
        .contract
        .clone()
        .ok_or("release program without a contract")?;
    if generated_spec.units != *config.contract.units() {
        return Err("generated market units differ from the effective service contract".into());
    }
    if let Some(gate) = gate {
        config.fee_gate.adverse_selection = Some(gate);
    }
    if let Some(recovery) = options.release_recovery.clone() {
        release.recovery = Some(recovery);
    }
    let release_sha256 = release.artifact_hash.clone();
    let contract = ContractSpec::from_contract(&config.contract)?;
    let units = config.contract.units();
    let lot = units.lot;
    let usdc = 10f64.powi(i32::from(config.contract.money_decimals));
    std::fs::create_dir(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    let _scratch = tempdir::Dir(scratch.to_path_buf());
    let mut market = crate::recording::GeneratedMarket::new(generated_spec, symbol)?;
    let end_ns = market.end_ns()?;
    binding.contract = config.contract.clone();
    let initial_cash = config.initial_cash;
    let mut state = ReleaseState::new(
        binding,
        config.clone(),
        release,
        &scratch.join("production-l3"),
    )?;
    let mut execution = crate::l3_execution::L3Execution::new(contract, &options, initial_cash)?;
    let mut clock = Clock { now: 0 };
    let mut commands = BTreeMap::new();
    let mut public_bytes = Vec::new();
    let mut market_bytes = Vec::new();
    let mut generated_bytes = 0u64;
    let maximum_generated_bytes = generated_spec.maximum_bytes;
    let start_ns = generated_spec.warmup_ns;
    let (initial_public, initial_market) = market
        .take_initial()
        .ok_or("generated market initial frames missing")?;
    append_generated_bytes(
        &mut public_bytes,
        &mut generated_bytes,
        &initial_public,
        maximum_generated_bytes,
    )?;
    append_generated_bytes(
        &mut market_bytes,
        &mut generated_bytes,
        &initial_market,
        maximum_generated_bytes,
    )?;
    let mut public_records = feed_generated_stream(
        &mut state,
        &mut execution,
        &mut clock,
        &mut commands,
        &initial_public,
        "public",
        start_ns,
    )?;
    let mut market_records = feed_generated_stream(
        &mut state,
        &mut execution,
        &mut clock,
        &mut commands,
        &initial_market,
        "market",
        start_ns,
    )?;
    service(&mut state, &mut execution, &mut clock, &mut commands)?;

    loop {
        let now = clock.now.max(market.venue.time.0);
        let next_external = execution.next_event().unwrap_or(end_ns);
        let deadline = next_external.max(now).min(end_ns);
        if let Some(event) = market.step_until(deadline)? {
            execution.market_event(&event.applied)?;
            append_generated_bytes(
                &mut public_bytes,
                &mut generated_bytes,
                &event.public,
                maximum_generated_bytes,
            )?;
            append_generated_bytes(
                &mut market_bytes,
                &mut generated_bytes,
                &event.market,
                maximum_generated_bytes,
            )?;
            add_counter(
                &mut public_records,
                feed_generated_stream(
                    &mut state,
                    &mut execution,
                    &mut clock,
                    &mut commands,
                    &event.public,
                    "public",
                    start_ns,
                )?,
                "generated public record count overflow",
            )?;
            add_counter(
                &mut market_records,
                feed_generated_stream(
                    &mut state,
                    &mut execution,
                    &mut clock,
                    &mut commands,
                    &event.market,
                    "market",
                    start_ns,
                )?,
                "generated market record count overflow",
            )?;
            deliver_l3_reports(
                &mut state,
                &mut execution,
                &market.venue,
                &mut clock,
                &mut commands,
                event.applied.time.0,
            )?;
            continue;
        }

        if deadline < market.venue.time.0 {
            return Err("generated scheduler deadline precedes virtual clock".into());
        }
        let own_fills = execution.arrive(&mut market.venue, deadline)?;
        if let Some(depth) = market.capture_own_book_change(deadline)? {
            append_generated_bytes(
                &mut public_bytes,
                &mut generated_bytes,
                &depth,
                maximum_generated_bytes,
            )?;
            add_counter(
                &mut public_records,
                feed_generated_stream(
                    &mut state,
                    &mut execution,
                    &mut clock,
                    &mut commands,
                    &depth,
                    "public",
                    start_ns,
                )?,
                "generated public record count overflow",
            )?;
        }
        let own_trades = market.capture_own_fills(deadline, &own_fills)?;
        if !own_trades.is_empty() {
            append_generated_bytes(
                &mut market_bytes,
                &mut generated_bytes,
                &own_trades,
                maximum_generated_bytes,
            )?;
            add_counter(
                &mut market_records,
                feed_generated_stream(
                    &mut state,
                    &mut execution,
                    &mut clock,
                    &mut commands,
                    &own_trades,
                    "market",
                    start_ns,
                )?,
                "generated market record count overflow",
            )?;
        }
        deliver_l3_reports(
            &mut state,
            &mut execution,
            &market.venue,
            &mut clock,
            &mut commands,
            deadline,
        )?;
        if deadline >= end_ns {
            break;
        }
    }

    drain_generated_tail(
        &mut state,
        &mut execution,
        &mut market,
        &mut clock,
        &mut commands,
        &mut public_records,
        &mut market_records,
        start_ns,
    )?;

    let wealth_agreement = verify_l3_wealth_agreement(&state, &execution)?;

    let end_position = execution.position();
    let before_close = execution.wealth(market.venue.mark)? - initial_cash;
    let close_ns = end_ns.max(clock.now).max(market.venue.time.0);
    let net = execution
        .close(&mut market.venue, close_ns)?
        .ok_or("generated L3 world lacks enough external depth to close position")?;
    let wal_replay = verify_wal_replay(&mut state.engine, &state._dir.0.join("core.wal"))?;
    let state_snapshot = state.engine.state();
    let mut release_stats = state.stats.clone();
    release_stats.wal_replay = Some(wal_replay);
    release_stats.wealth_agreement = Some(wealth_agreement);
    release_stats.engine_wealth_usdc = state_snapshot.official_mark.as_ref().and_then(|mark| {
        state_snapshot
            .ledger
            .trading_wealth(
                mark.price_atoms,
                state_snapshot.config.contract.money_decimals,
            )
            .ok()
            .map(|wealth| (wealth - state_snapshot.config.initial_cash) as f64 / usdc)
    });
    release_stats.engine_position_lots = state_snapshot.ledger.position as f64 / lot as f64;
    release_stats.halts = state_snapshot.halted.iter().cloned().collect();
    release_stats.model_fault = state_snapshot.model_fault.clone();
    release_stats.model_outages = state_snapshot.model_outages;
    let report = RunReport {
        strategy: "production_l3".into(),
        queue: options.queues[0],
        net_usdc: Some((net - initial_cash) as f64 / usdc),
        net_before_close_usdc: Some(before_close as f64 / usdc),
        close_usdc: Some((net - initial_cash - before_close) as f64 / usdc),
        close_covered: true,
        fees_usdc: execution.fees_fine()? as f64 / 1e18,
        maker_fills: execution.maker_fills,
        taker_fills: execution.taker_fills,
        volume_lots: execution.volume_lots as f64 / lot as f64,
        rejected_posts: execution.rejected_posts,
        final_position_lots: end_position as f64 / lot as f64,
        commands,
        release: Some(release_stats),
        ..Default::default()
    };
    let simulation = Report_ {
        provenance: ReplayProvenance::GeneratedSyntheticMarket,
        options: options.clone(),
        release_artifact_hash: Some(release_sha256),
        seconds_replayed: (end_ns - start_ns) as f64 * 1e-9,
        public_records,
        market_records,
        runs: vec![report],
        paired: vec![],
        reader: Default::default(),
        market_refused: BTreeMap::new(),
        assumptions: vec![
            "generated market and own orders share one L3 price-time matching book; public L2 is delivered through the production Session and Core".into(),
            "private receipts and fills are scheduled after configured report latency and enter Core through Session::canonical".into(),
            "maker and taker fees use the explicit replay fee inputs; the closing sweep uses actual external L3 depth and fails if it cannot flatten".into(),
            "at the market horizon Core stops new risk, issues required cancels, and the replay drains delayed execution evidence before closing; unsettled commands fail the run".into(),
            "L3 queue priority is simulator truth under the selected generated process; it is not calibrated evidence of Binance hidden liquidity".into(),
        ],
    };
    Ok(GeneratedReport {
        generator: market.report().clone(),
        public_sha256: hash(&public_bytes),
        market_sha256: hash(&market_bytes),
        simulation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        book::CancelLaw, process::qr_hawkes::QrHawkesSpec, runner::ProcessSpec, venue::VenueConfig,
    };

    #[test]
    fn generated_market_runs_release_decisions_through_the_production_l3_loop() {
        let service: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let binding: Binding = serde_json::from_value(service["binding"].clone()).unwrap();
        let mut config: Config = serde_json::from_value(service["core"].clone()).unwrap();
        let release = crate::test_release_fixture::tests::replay_release();
        // The engineering release fixture books the synthetic estimate whose
        // identity is `a…a`; production Engine requires the quote admission
        // table to name the exact same estimate.
        config.fee_gate.adverse_selection = Some(mm_core::joint::adverse_selection::GateTable {
            estimate_sha256: "a".repeat(64),
            bins: mm_core::joint::adverse_selection::GateBins {
                imbalance_permille: vec![],
                spread_cap: 10,
            },
            cells: [-1, 1]
                .into_iter()
                .flat_map(|side| {
                    (1..=10).map(
                        move |spread_ticks| mm_core::joint::adverse_selection::GateCell {
                            side,
                            level_ticks: 0,
                            spread_ticks,
                            imbalance_bin: 0,
                            lower_millibp: 0,
                        },
                    )
                })
                .collect(),
        });
        let spec = crate::recording::Spec {
            process: ProcessSpec::ModelConsistent(QrHawkesSpec::default()),
            venue: VenueConfig {
                reference: 200,
                best_bid: 199,
                best_ask: 201,
                levels: 4,
                lots_per_level: 100,
                window: 20,
                cancel_law: CancelLaw::Uniform,
            },
            units: *release.program.contract.as_ref().unwrap().units(),
            warmup_ns: 0,
            duration_ns: 400_000_000,
            maximum_events: 1_000,
            maximum_bytes: 2 << 20,
            seed: 7,
        };
        let options = Options {
            place_latency_ms: 20.0,
            cancel_latency_ms: 100.0,
            report_latency_ms: 50.0,
            maker_fee_millibp: 0,
            taker_fee_millibp: 4_000,
            fixed_lots: 1,
            fixed_maximum_inventory_lots: 1,
            block_ms: 100,
            bootstrap: 100,
            bootstrap_block_lengths: vec![1, 2],
            seed: 7,
            queues: vec![QueueBound::Front],
            release_recovery: None,
            unknown_receipt_every: 0,
            receipt_timeout_ms: 250,
        };
        let scratch = std::env::temp_dir().join(format!(
            "production-replay-{}-{}",
            std::process::id(),
            hash(format!("{:?}", std::time::SystemTime::now()).as_bytes())
        ));
        let report = run_generated(
            binding,
            config,
            Some(release),
            None,
            options,
            &spec,
            "BTCUSDC",
            &scratch,
        )
        .unwrap();
        assert!(
            report.generator.events > 1 && report.generator.public_frames > 1,
            "generated recording must contain multiple exogenous market events: {:?}",
            report.generator
        );
        let live = report
            .simulation
            .runs
            .iter()
            .filter(|r| r.strategy == "production_l3")
            .collect::<Vec<_>>();
        assert_eq!(live.len(), 1, "one production L3 closed loop");
        let release = live[0].release.as_ref().expect("production release report");
        assert!(
            release.decisions > 0
                && release.engine_wealth_usdc.is_some()
                && release.model_fault.is_none(),
            "the production Engine must decide and retain its accounted state: {live:?}"
        );
        assert_eq!(
            release.choices.values().sum::<u64>(),
            release.decisions,
            "every production decision must have one recorded choice"
        );
        assert_eq!(
            release.virtual_submissions,
            live[0].commands.values().sum::<u64>(),
            "every virtual submission must be the result of the production command path"
        );
        assert!(
            release.virtual_submissions > 0,
            "at least one continuous production Engine decision must reach the virtual L3 venue"
        );
        assert!(
            release.wal_replay.is_some(),
            "the production decision WAL must replay deterministically"
        );
        assert!(
            live[0]
                .release
                .as_ref()
                .is_some_and(|x| x.wealth_agreement.is_some()),
            "independent L3 account wealth must reconcile with Core"
        );
        assert!(live[0].net_usdc.is_some_and(f64::is_finite));
        assert!(live[0].net_before_close_usdc.is_some_and(f64::is_finite));
        assert!(live[0].fees_usdc.is_finite());
        assert!(live[0].close_covered);
        assert!(
            report
                .simulation
                .assumptions
                .iter()
                .any(|x| x.contains("L3 queue priority is simulator truth"))
        );
    }
}
