//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    contracts::{self, ModelRecovery, SupportDomain},
    engine::{CommandStatus, Engine, Event, Receipt, ReceiptOutcome, Work},
    handoff::{MonotonicClock, Outcome},
    input::Frame,
    joint::control::Action,
    observation,
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeMap};
/// A canonical batch whose signature the release gives no observation law.
const UNRELEASED_BATCH: &str = "canonical batch outside released observation schema";
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub binding: Binding,
    #[serde(default)]
    last_private_transport_ns: u64,
    #[serde(default)]
    last_public_transport_ns: u64,
    #[serde(default)]
    last_public_connection: Option<u32>,
    /// The public transport epoch the journal held when this session began.
    public_epoch: u64,
    private_epoch: u64,
    last_private_connection: Option<u32>,
    market: MarketAdapter,
    fills: FillRegistry,
    #[serde(skip)]
    last_managed_trade_ms: Option<u64>,
    #[serde(default)]
    model: Option<ModelIngress>,
    /// Set only by the dedicated daemon entry point, never by service JSON.
    #[serde(skip)]
    decision_shadow: bool,
    account_observation: bool,
    /// Drained by the daemon after each ingress record or timer review.
    #[serde(skip)]
    shadow_evaluations: RefCell<Vec<ShadowEvaluation>>,
    #[serde(skip)]
    shadow_jobs: RefCell<ShadowJobs>,
    /// The next timer review on the local receive clock. New causal frames
    /// still trigger a decision irrespective of this deadline.
    #[serde(skip)]
    shadow_review_ns: std::cell::Cell<Option<u64>>,
    /// Kernel time of the last Shadow attempt to reactivate retained
    /// statistics (`observe_model`).
    reactivation_attempt_ns: std::cell::Cell<u64>,
    /// Decisions that ended in ComputeDeadline (no proposal, no new risk).
    compute_deadlines: std::cell::Cell<u64>,
    /// Decision evaluations attempted, and those that produced a proposal.
    decisions: std::cell::Cell<u64>,
    decision_opportunities: std::cell::Cell<u64>,
    superseded_snapshots: std::cell::Cell<u64>,
    proposals: std::cell::Cell<u64>,
    /// Let the kernel refresh derived health from each public frame, so
    /// `HealthSystem` is logged only when the derivation here differs.
    #[serde(skip, default = "enabled")]
    pub(crate) kernel_health: bool,
    /// The previous run stopped cleanly: a complete reconciliation also
    /// clears the `shutdown_requested` halt it left. Set at startup only,
    /// and dropped when this run's own shutdown begins.
    #[serde(skip)]
    clear_shutdown_on_reconcile: bool,
    /// Whether a complete reconciliation also clears the server clock halt
    /// (`clock_check::SERVER_CLOCK_HALT`). Off by default; the driver turns
    /// it on only in a run that measured the clock in bounds at its start
    /// and has not latched the halt itself.
    #[serde(skip)]
    clear_clock_halt_on_reconcile: bool,
    /// The bound fee schedule expired during this run
    /// (`expire_fee_schedule`): no quote is decided again until a restart.
    #[serde(skip)]
    fee_schedule_expired: Option<String>,
    /// Offline training export only (`training_export`): records the
    /// signature and content of every committed batch. Read-only: it never
    /// changes what is applied or decided.
    #[serde(skip)]
    tap: Option<ObservationTap>,
}
#[derive(Clone)]
pub(crate) struct ShadowFrame {
    pub source: String,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub evidence_hash: String,
}
#[derive(Clone)]
pub(crate) struct ShadowEvaluation {
    pub artifact_hash: String,
    pub frame: Option<ShadowFrame>,
    pub input_cut: (u64, [u8; 32]),
    pub model_epoch: u64,
    pub sequence: u64,
    pub evaluated_ns: u64,
    pub decision_elapsed_ns: u64,
    /// What the decision's Bellman work consisted of (`qvi::profile`).
    pub work: mm_core::joint::qvi::profile::Counters,
    /// Inclusive wall time by stage (`qvi::profile::Stage`).
    pub stages: Vec<(mm_core::joint::qvi::profile::Stage, mm_core::joint::qvi::profile::StageTime)>,
    pub prior_review_ns: Option<u64>,
    pub scheduled_review_ns: Option<u64>,
    pub proposal: Result<mm_core::joint::qvi_runtime::Proposal>,
}

struct ShadowJob {
    state: std::sync::Arc<mm_core::engine::State>,
    delivered: mm_core::joint::control::Delivered,
    frame: Option<ShadowFrame>,
    input_cut: (u64, [u8; 32]),
    now_ns: u64,
    prior_review_ns: Option<u64>,
}

impl ShadowJob {
    fn evaluate(self) -> Result<ShadowEvaluation> {
        let artifact = self.state.continuous.as_ref().ok_or("Shadow job lacks a release")?;
        let (artifact_hash, _) = artifact.identity()?;
        mm_core::joint::qvi::profile::reset();
        mm_core::joint::qvi::profile::reset_stages();
        let started = std::time::Instant::now();
        let proposal = self.state.observe_continuous(&self.delivered, self.now_ns);
        let elapsed = started.elapsed();
        let scheduled_review_ns = proposal.as_ref().ok()
            .map(|p| artifact.model_deadline_ns(p.decision.next_review)).transpose()?;
        Ok(ShadowEvaluation {
            artifact_hash,
            frame: self.frame,
            input_cut: self.input_cut,
            model_epoch: self.state.model_epoch,
            sequence: self.state.sequence,
            evaluated_ns: self.now_ns,
            decision_elapsed_ns: elapsed.as_nanos().min(u64::MAX as u128) as u64,
            work: mm_core::joint::qvi::profile::take(),
            stages: mm_core::joint::qvi::profile::take_stages(),
            prior_review_ns: self.prior_review_ns,
            scheduled_review_ns,
            proposal,
        })
    }
}

#[derive(Default)]
struct ShadowJobs {
    worker: Option<ShadowWorker>,
    busy: bool,
    latest: Option<ShadowJob>,
}

struct ShadowWorker {
    input: Option<std::sync::mpsc::SyncSender<ShadowJob>>,
    results: std::sync::mpsc::Receiver<Result<ShadowEvaluation>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ShadowWorker {
    fn start() -> Result<Self> {
        let (input, jobs) = std::sync::mpsc::sync_channel::<ShadowJob>(1);
        let (output, results) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("shadow-qvi".into())
            .spawn(move || {
                // Background refinement ranks below the single writer, its
                // ingress and the real-time filter (final design §12): at
                // nice 19 and on the last processor, as the model fits.
                crate::model_lifecycle::lower_priority();
                while let Ok(job) = jobs.recv() {
                    if output.send(job.evaluate()).is_err() {
                        break;
                    }
                }
            }).map_err(|e| e.to_string())?;
        Ok(Self { input: Some(input), results, thread: Some(thread) })
    }
}

impl Clone for ShadowJobs {
    fn clone(&self) -> Self { Self::default() }
}

impl Drop for ShadowWorker {
    fn drop(&mut self) {
        self.input.take();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

/// Signature and content of each batch the session committed, in order, as
/// the model would have been handed them (audit A2). The schema is the one
/// a release declares; a missing schema cannot become a fact-kind signature.
#[derive(Clone, Debug)]
pub struct ObservationTap {
    pub schema: mm_core::observation::Schema,
    pub batches: Vec<TappedBatch>,
}
#[derive(Clone, Debug)]
pub struct TappedBatch {
    /// State immediately after this exact EvidenceApplied WAL record.
    pub applied_state: Box<mm_core::engine::State>,
    /// The actual canonical packet that produced this observation. Training
    /// must retain its source/receive/coverage identity alongside the features.
    pub frame: mm_core::input::Frame,
    pub training_exclusion: Option<String>,
    pub signature: String,
    /// None when the batch content could not be quantized.
    pub content: Option<mm_core::observation::Content>,
    pub apply_ns: u64,
    pub causal_gap: Option<String>,
    /// The Core journal record of this batch's `EvidenceApplied`.
    pub record_sequence: u64,
    /// The last journal record `applied_state` includes and the chain hash
    /// after it: where a reader of the committed journal continues from
    /// this state. Usually the batch's own record; later when applying it
    /// made the kernel append another (a latched halt).
    pub wal_sequence: u64,
    pub chain_hash: [u8; 32],
}
/// Signature and content of a batch as the model is handed them: read from
/// the canonical state before the batch (the book its trades hit, the queue
/// its fills came from). A batch whose content cannot be quantized keeps a
/// signature outside every released schema. Private source names are part
/// of the event kind, because account and order events can carry no
/// canonical market or fill fact and must not collapse to one empty
/// signature.
fn batch_content(
    schema: &mm_core::observation::Schema,
    before: &mm_core::engine::State,
    frame: &Frame,
) -> (String, Option<mm_core::observation::Content>) {
    observation::content(before, &frame.facts)
        .map(|mut content| {
            if frame.source.starts_with("private/") {
                content.kinds = if content.kinds.is_empty() {
                    frame.source.clone()
                } else {
                    format!("{}+{}", frame.source, content.kinds)
                };
            }
            let signature = schema.signature(&content);
            (signature, Some(content))
        })
        .unwrap_or_else(|e| (format!("unquantized:{e}"), None))
}
/// The batch carries no new model sample: a reconstruction of depth already
/// seen, a historical observation, or nothing but source metadata.
fn metadata_only(before: &mm_core::engine::State, frame: &Frame) -> Result<bool> {
    Ok(before.public_reconstruction(frame)?
        || frame.facts.iter().any(|fact| {
            matches!(fact,
                mm_core::input::Fact::PublicObservation(observation) if observation.historical)
        })
        || frame.facts.iter().all(|f| {
            matches!(
                f,
                mm_core::input::Fact::PublicObservation(_)
                    | mm_core::input::Fact::AuthorityObservation(_)
            )
        }))
}
fn training_exclusion(unsupported_query: bool, metadata_only: bool) -> Option<String> {
    if unsupported_query {
        Some("historical query lacks a joint observation contract".into())
    } else if metadata_only {
        Some("metadata or historical reconstruction is not a new model sample".into())
    } else {
        None
    }
}
fn causal_gap(after: &mm_core::engine::State) -> Option<String> {
    after
        .public_sources
        .iter()
        .find(|(_, cursor)| cursor.identified_gap())
        .map(|(source, cursor)| format!("{source}: {:?}", cursor.gap))
}
impl TappedBatch {
    /// The batch the observation tap recorded for one committed
    /// `EvidenceApplied` record, rebuilt from the journal: the states around
    /// the record, its frame and its application time. The same functions
    /// the live session calls, on the same inputs. None for the session's
    /// own transport markers, which it never taps.
    pub(crate) fn from_history(
        schema: &mm_core::observation::Schema,
        before: &mm_core::engine::State,
        frame: &Frame,
        apply_ns: u64,
        after: &mm_core::engine::State,
        wal: (u64, [u8; 32]),
    ) -> Result<Option<Self>> {
        if matches!(frame.source.as_str(), "private/transport" | "public/transport") {
            return Ok(None);
        }
        let (signature, content) = batch_content(schema, before, frame);
        Ok(Some(Self {
            applied_state: Box::new(after.clone()),
            frame: frame.clone(),
            training_exclusion: training_exclusion(
                unsupported_query(before, frame),
                metadata_only(before, frame)?,
            ),
            signature,
            content,
            apply_ns,
            causal_gap: causal_gap(after),
            record_sequence: wal.0,
            wal_sequence: wal.0,
            chain_hash: wal.1,
        }))
    }
}
/// Halt of a Binance MARGIN_CALL. Not cleared by reconciliation.
pub const MARGIN_CALL_HALT: &str = "margin_call";
/// The venue closed (part of) the position by auto-deleveraging this
/// account as the profitable counterparty of a bankrupt position: settled
/// at that position's bankruptcy price, possibly outside the normal market
/// range (#58). Never an own decision; the position and cash changed
/// outside the kernel.
pub const ADL_EXECUTION_HALT: &str = "adl_execution";
/// The venue liquidated (part of) this account's position.
pub const LIQUIDATION_EXECUTION_HALT: &str = "liquidation_execution";
/// The venue settled the position at delivery or delisting.
pub const SETTLEMENT_EXECUTION_HALT: &str = "settlement_execution";
/// The forced close a venue client id names (Binance documents the
/// `adl_autoclose`, `autoclose-` and `settlement_autoclose-` prefixes).
pub fn forced_close_halt(client_id: &str) -> Option<&'static str> {
    if client_id.starts_with("adl_autoclose") {
        Some(ADL_EXECUTION_HALT)
    } else if client_id.starts_with("settlement_autoclose-") {
        Some(SETTLEMENT_EXECUTION_HALT)
    } else if client_id.starts_with("autoclose-") {
        Some(LIQUIDATION_EXECUTION_HALT)
    } else {
        None
    }
}
/// Halt of a Binance ACCOUNT_CONFIG_UPDATE: account modes unproven.
pub const ACCOUNT_MODE_HALT: &str = "account_mode_unproven";
/// Halt of a Binance ALGO_UPDATE, STRATEGY_UPDATE, GRID_UPDATE or
/// CONDITIONAL_ORDER_TRIGGER_REJECT: orders this system never places, which
/// the open-order reads cannot see. Not cleared by reconciliation.
pub const EXTERNAL_ALGO_HALT: &str = "external_algo_order";
/// Private source of Binance ACCOUNT_CONFIG_UPDATE frames.
pub const ACCOUNT_CONFIG_SOURCE: &str = "private/ACCOUNT_CONFIG_UPDATE";
fn enabled() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
struct ModelIngress {
    initial: mm_core::joint::qvi::State,
    prior_evidence_hash: String,
    support: SupportDomain,
    batch_labels: BTreeMap<String, Option<String>>,
    initial_flow: String,
    maximum_market_age_ns: u64,
    #[serde(default)]
    recovery: Option<ModelRecovery>,
    observation_schema: mm_core::observation::Schema,
}
/// Positive queried fills have a reconciliation likelihood. Other query
/// results need a coverage/status contract before they can condition belief.
fn history_fill_observation(facts: &[mm_core::input::Fact]) -> bool {
    !facts.is_empty()
        && facts
            .iter()
            .all(|fact| matches!(fact, mm_core::input::Fact::Fill { .. }))
}
/// A positive immutable terminal is query evidence. Nonterminal snapshots
/// and empty pages do not establish absence of unseen execution.
fn terminal_query_observation(
    state: &mm_core::engine::State,
    facts: &[mm_core::input::Fact],
) -> bool {
    !facts.is_empty()
        && facts.iter().all(|fact| match fact {
            mm_core::input::Fact::Fill { .. } => true,
            mm_core::input::Fact::OrderTerminal { order, .. } => {
                state.orders.get(&order.id).is_some_and(|managed| {
                    managed.reduce_only && managed.generation == order.generation
                })
            }
            _ => false,
        })
        && facts
            .iter()
            .any(|fact| matches!(fact, mm_core::input::Fact::OrderTerminal { .. }))
}
fn unsupported_query(state: &mm_core::engine::State, frame: &Frame) -> bool {
    match frame.source.as_str() {
        "private/order-query" => !terminal_query_observation(state, &frame.facts),
        "private/history" => {
            !history_fill_observation(&frame.facts)
                && !terminal_query_observation(state, &frame.facts)
        }
        _ => false,
    }
}

/// Audit the entire suffix before calling the survival/event filter. A fresh
/// snapshot or a cleared halt describes current health; neither fills an older
/// interval in which the source was not observed. The current recovery path
/// has no qualified observation law for those intervals.
fn recovery_history_problem(
    engine: &mut Engine,
    base_state_sequence: u64,
    joint_filter: bool,
) -> Result<Option<String>> {
    let mut problem = None;
    engine.visit_state_history_after(base_state_sequence, |sequence, before, event, after| {
        if problem.is_some() {
            return Ok(());
        }
        let source_problem = match event {
            Event::Restart => Some("process restart leaves an unobserved interval"),
            Event::SafeExit { exit, .. } if exit.disposal.is_none() => {
                Some("protective exit has no verified joint intervention")
            }
            Event::ClockDiscontinuity { .. } => Some("physical observation clock is discontinuous"),
            Event::BookInvalid { .. } => {
                Some("public observation transport or book was interrupted")
            }
            Event::Trip { reason } | Event::TripReduce { reason }
                if matches!(
                    reason.as_str(),
                    "private_connection_lost"
                        | "private_stream_gap"
                        | "private_sequence_unanchored"
                        | "private_evidence_invalid"
                ) =>
            {
                Some("private observation history was interrupted")
            }
            _ if before.book.invalid.is_none() && after.book.invalid.is_some() => {
                Some("canonical depth continuity was lost")
            }
            _ if before
                .public_sources
                .values()
                .any(|source| source.identified_gap())
                || after
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap()) =>
            {
                Some("public source history contains an identified gap")
            }
            _ if after.public_sources.iter().any(|(name, next)| {
                before.public_sources.get(name).is_some_and(|previous| {
                    previous.epoch != 0
                        && next.epoch != previous.epoch
                        && !(next.last.as_ref().is_some_and(|last| {
                            last.stream == mm_core::input::PublicStream::AggregateTrade
                        }) && previous
                            .native_sequence
                            .zip(next.native_sequence)
                            .is_some_and(|(old, new)| old.checked_add(1) == Some(new)))
                })
            }) =>
            {
                Some("public source epoch changed without complete observation continuity")
            }
            _ => None,
        };
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
            _ => None,
        };
        if frame.is_some_and(|frame| {
            unsupported_query(before, frame)
        }) {
            problem = Some(format!(
                "recovery event {sequence}: authoritative query lacks a complete joint query observation contract"
            ));
            return Ok(());
        }
        let frame_interrupted = frame.is_some_and(|frame| {
            frame
                .facts
                .iter()
                .any(|fact| matches!(fact, mm_core::input::Fact::BookInvalid(_)))
        });
        if let Some(reason) = source_problem.or(frame_interrupted
            .then_some("canonical frame records an interrupted public observation source"))
        {
            problem = Some(format!("recovery event {sequence}: {reason}"));
            return Ok(());
        }
        // Only canonical frames carry the batch and availability contract
        // this refilter implements. Giving an ignored direct event the current
        // watermark would silently turn its missing likelihood into silence.
        let direct_kind = match event {
            Event::FundingForecast(_) => Some("FundingForecast"),
            Event::OfficialMark(_) => Some("OfficialMark"),
            Event::ReferencePrice(_) => Some("ReferencePrice"),
            Event::PublicTrade(_) => Some("PublicTrade"),
            Event::HistoricalPublicTrade(_) => Some("HistoricalPublicTrade"),
            Event::Ticker(_) => Some("Ticker"),
            Event::BookSnapshot(_) => Some("BookSnapshot"),
            Event::BookDelta(_) => Some("BookDelta"),
            Event::Fill { .. } => Some("Fill"),
            Event::Cash { .. } => Some("Cash"),
            Event::Receipt(_) => Some("Receipt"),
            Event::OrderClosed { .. } => Some("OrderClosed"),
            _ => None,
        };
        if let Some(kind) = direct_kind {
            problem = Some(format!(
                "recovery event {sequence}: direct {kind} has no implemented canonical batch refilter"
            ));
            return Ok(());
        }
        if joint_filter && before.continuous.is_some() && let Some(frame) = frame
            && !frame.facts.iter().all(|fact| matches!(fact,
                mm_core::input::Fact::PublicObservation(_) |
                mm_core::input::Fact::AuthorityObservation(_)))
            && !matches!(event, Event::EvidenceApplied { joint: Some(_), .. })
        {
            problem = Some(format!("recovery event {sequence}: canonical observation lacks its durable joint input"));
        }
        Ok(())
    })?;
    Ok(problem)
}

impl Session {
    /// Create the Binance-to-Core session boundary. Model support belongs to
    /// the installed release and is validated when that release is configured.
    pub fn new(binding: Binding, engine: &Engine) -> Result<Self> {
        binding.check_state(engine.state())?;
        let identity = binding.contract.identity.clone();
        let mut market = MarketAdapter::new(
            binding.venue,
            identity.clone(),
            *binding.contract.units(),
            engine.state().config.maximum_book_levels,
        )?;
        market.seed_sources(engine.state())?;
        Ok(Self {
            binding,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            last_public_connection: None,
            public_epoch: engine
                .state()
                .source_epochs
                .get("public/transport")
                .copied()
                .unwrap_or(0),
            private_epoch: engine
                .state()
                .source_epochs
                .iter()
                .filter(|(source, _)| source.starts_with("private/"))
                .map(|(_, epoch)| *epoch)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("private ingress epoch overflow")?,
            last_private_connection: None,
            market,
            fills: FillRegistry::default(),
            last_managed_trade_ms: None,
            model: None,
            decision_shadow: false,
            account_observation: false,
            shadow_evaluations: RefCell::new(Vec::new()),
            shadow_jobs: RefCell::default(),
            shadow_review_ns: std::cell::Cell::new(None),
            reactivation_attempt_ns: std::cell::Cell::new(0),
            compute_deadlines: std::cell::Cell::new(0),
            decisions: std::cell::Cell::new(0),
            decision_opportunities: std::cell::Cell::new(0),
            superseded_snapshots: std::cell::Cell::new(0),
            proposals: std::cell::Cell::new(0),
            kernel_health: true,
            clear_shutdown_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            fee_schedule_expired: None,
            tap: None,
        })
    }
    fn public_shadow(&self) -> bool {
        self.decision_shadow && !self.account_observation
    }

    pub(crate) fn enable_decision_shadow(&mut self, account_observation: bool) {
        self.decision_shadow = true;
        self.account_observation = account_observation;
    }
    pub(crate) fn take_shadow_evaluations(&mut self) -> impl Iterator<Item = ShadowEvaluation> + '_ {
        self.shadow_evaluations.get_mut().drain(..)
    }

    pub(crate) fn poll_shadow(&mut self, engine: &mut Engine) -> Result<()> {
        let jobs = self.shadow_jobs.get_mut();
        if jobs.busy {
            let worker = jobs.worker.as_ref().ok_or("missing active Shadow worker")?;
            let result = match worker.results.try_recv() {
                Ok(result) => result?,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err("Shadow evaluation worker exited without a result".into()),
            };
            jobs.busy = false;
            let current = engine.state().model_epoch == result.model_epoch
                && engine.state().sequence == result.sequence && self.model.is_some();
            if current {
                self.shadow_review_ns.set(result.scheduled_review_ns);
            }
            match &result.proposal {
                Ok(_) => self.proposals.set(self.proposals.get() + 1),
                Err(reason) if mm_core::joint::qvi::compute_deadline(reason) => {
                    self.compute_deadlines.set(self.compute_deadlines.get() + 1);
                }
                Err(reason) if current => {
                    if mm_core::joint::qvi::outside_value_support(reason) {
                        engine.apply(Event::ModelUnavailable { reason: reason.clone(), now_ns: engine.state().clock_ns })?;
                    } else {
                        engine.apply(Event::ModelFault { reason: reason.clone() })?;
                    }
                }
                Err(_) => {}
            }
            self.shadow_evaluations.get_mut().push(result);
        }
        if let Some(job) = jobs.latest.take()
            && job.state.model_epoch == engine.state().model_epoch && self.model.is_some()
            && engine.state().model_fault.is_none() && engine.state().model_unavailable.is_none()
        {
            let worker = match &mut jobs.worker {
                Some(worker) => worker,
                None => jobs.worker.insert(ShadowWorker::start()?),
            };
            worker.input.as_ref().ok_or("Shadow worker input closed")?.try_send(job)
                .map_err(|e| format!("Shadow worker could not accept job: {e}"))?;
            jobs.busy = true;
            self.decisions.set(self.decisions.get() + 1);
        }
        Ok(())
    }

    /// Load only a precomputed release. No compile/fit/solve call is reachable here.
    /// Takes the release by reference: only the artifact (for the journaled
    /// installation) and the observation law are copied, never the program.
    pub fn configure_model(
        &mut self,
        engine: &mut Engine,
        release: &mm_core::contracts::CheckedRelease,
    ) -> Result<()> {
        self.require_mode(release)?;
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        release
            .support
            .validate_release(&release.artifact, Some(&engine.state().config.contract))?;
        if let Some(active) = &engine.state().continuous
            && active.identity()?.0 != release.artifact_hash
        {
            return Err("resume release differs from WAL model".into());
        }
        self.binding.bind_engine(engine)?;
        if engine.state().continuous.is_none() {
            engine.install_continuous(release.artifact.clone(), release.risk_resources.clone())?;
        }
        self.model = Some(ModelIngress {
            initial: release.initial.clone(),
            prior_evidence_hash: release.prior_evidence_hash.clone(),
            support: release.support.clone(),
            batch_labels: release.batch_labels.clone(),
            initial_flow: release.initial_flow.clone(),
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery.clone(),
            observation_schema: release.observation_schema.clone(),
        });
        Ok(())
    }

    /// Only daemon::run_shadow can enable decision_shadow, after the process
    /// rejects private feeds, execution and control sockets. Real always
    /// requires production admission; no-send Shadow can inspect a
    /// structurally valid model with explicit Unknown errors. The release's
    /// own validation ran when it was checked (`CheckedRelease`), off the
    /// single writer for one the lifecycle built.
    fn require_mode(&self, release: &mm_core::contracts::CheckedRelease) -> Result<()> {
        if !self.decision_shadow && !release.is_admitted() {
            return Err("a sending session requires a production-admitted release".into());
        }
        Ok(())
    }
    /// The installed model epoch was retired (`Event::RetireContinuous`):
    /// this session no longer reads any release's observation law.
    pub(crate) fn has_model(&self) -> bool {
        self.model.is_some()
    }
    pub(crate) fn clear_model(&mut self) {
        self.model = None;
        self.shadow_review_ns.set(None);
    }

    /// Replaces the running model by an admitted `release` (final design
    /// §7.6): the kernel refilters the recorded causal history with it
    /// (`Engine::replace_model_refiltered`) and activates model and
    /// posterior atomically, then this session reads the new release's
    /// observation law. Refused (nothing changes: model, posterior, orders,
    /// account, WAL) when the release is not admitted, belongs to another
    /// contract, the history holds a decision under the previous model, or
    /// an order or command is live.
    pub fn replace_model(
        &mut self,
        engine: &mut Engine,
        release: mm_core::contracts::ModelRelease,
        now_ns: u64,
    ) -> Result<u64> {
        if self.decision_shadow {
            release.validate()?;
        } else {
            release.admit()?;
        }
        if let Some(old) = &self.model
            && (mm_core::joint::controller::fingerprint(&old.observation_schema)?
                != mm_core::joint::controller::fingerprint(&release.observation_schema)?
                || old.batch_labels != release.batch_labels)
        {
            return Err("changed observation encoding needs canonical history relabeling".into());
        }
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        release
            .support
            .validate_release(&release.artifact, Some(&engine.state().config.contract))?;
        self.binding.bind_engine(engine)?;
        let sequence = engine.replace_model_refiltered(
            release.artifact.clone(),
            release.initial.clone(),
            release.initial_flow.clone(),
            now_ns,
            &release.support,
            release.maximum_market_age_ns,
        )?;
        self.model = Some(ModelIngress {
            initial: release.initial,
            prior_evidence_hash: release.prior_evidence_hash,
            support: release.support,
            batch_labels: release.batch_labels,
            initial_flow: release.initial_flow,
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery,
            observation_schema: release.observation_schema,
        });
        Ok(sequence)
    }
    /// The checks `replace_model` makes before the kernel is asked: the
    /// release's admission for this mode, an unchanged observation encoding
    /// and the bound contract.
    pub(crate) fn check_replacement(
        &self,
        engine: &Engine,
        release: &mm_core::contracts::CheckedRelease,
    ) -> Result<()> {
        self.require_mode(release)?;
        if let Some(old) = &self.model
            && (mm_core::joint::controller::fingerprint(&old.observation_schema)?
                != mm_core::joint::controller::fingerprint(&release.observation_schema)?
                || old.batch_labels != release.batch_labels)
        {
            return Err("changed observation encoding needs canonical history relabeling".into());
        }
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        release
            .support
            .validate_release(&release.artifact, Some(&engine.state().config.contract))
    }
    /// `replace_model` with the historical refilter computed outside the
    /// single writer (`Engine::refilter_through`) and continued over every
    /// record committed since: the kernel installs model and refiltered
    /// posterior atomically without replaying its journal here. Every
    /// proposal and review plan of the previous model ends with it.
    pub(crate) fn replace_model_prepared(
        &mut self,
        engine: &mut Engine,
        release: &mm_core::contracts::CheckedRelease,
        refilter: mm_core::engine::Refilter,
        now_ns: u64,
    ) -> Result<u64> {
        self.check_replacement(engine, release)?;
        if refilter.artifact_hash()? != release.artifact_hash {
            return Err("prepared refilter belongs to another candidate".into());
        }
        self.binding.bind_engine(engine)?;
        let sequence = engine.replace_model_prepared(refilter, now_ns)?;
        self.model = Some(ModelIngress {
            initial: release.initial.clone(),
            prior_evidence_hash: release.prior_evidence_hash.clone(),
            support: release.support.clone(),
            batch_labels: release.batch_labels.clone(),
            initial_flow: release.initial_flow.clone(),
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery.clone(),
            observation_schema: release.observation_schema.clone(),
        });
        self.shadow_review_ns.set(None);
        Ok(sequence)
    }
    /// Binance: the private transport is up.
    pub fn private_ready(&self) -> bool {
        self.last_private_transport_ns != 0
    }
    /// Derive health only from committed facts and proven transport state.
    /// This method never manufactures account reconciliation or posterior state.
    pub fn refresh_health(&self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.binding.bind_engine(engine)?;
        use mm_core::health::{FeedHealth, SystemHealth};
        let state = engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("health ttl overflow")?;
        let (book, trade, reference) =
            mm_core::health::public(state, self.last_public_transport_ns, ttl, now_ns)?;
        let private_invalid = state.halted.iter().find(|r| {
            matches!(
                r.as_str(),
                "private_evidence_invalid"
                    | "private_stream_gap"
                    | "private_sequence_unanchored"
                    | "private_connection_lost"
            )
        });
        let private = if let Some(reason) = private_invalid {
            FeedHealth::invalid(reason.clone())
        } else if self.private_ready() {
            mm_core::health::received(Some(self.last_private_transport_ns), None, ttl, now_ns)?
        } else {
            FeedHealth::missing()
        };
        let account = mm_core::health::account(state, ttl, now_ns)?;
        let model = mm_core::health::model(state, ttl, now_ns)?;
        let health = SystemHealth {
            book,
            trade,
            reference,
            private,
            account,
            model,
        };
        if state.system_health.as_ref() != Some(&health) {
            engine.apply(Event::HealthSystem {
                health,
                receive_ns: now_ns,
            })?;
        }
        Ok(())
    }
    pub fn tick_model(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.refresh_health(engine, now_ns)?;
        self.observe_model(engine, None, None, now_ns)?;
        self.refresh_health(engine, now_ns)
    }
    /// Filtering is atomic with Canonical facts. Timers supply verified
    /// no-message evidence; this layer never delays or invents an own Fill.
    fn observe_model(
        &self,
        engine: &mut Engine,
        signature: Option<&str>,
        shadow_frame: Option<ShadowFrame>,
        now_ns: u64,
    ) -> Result<()> {
        let Some(config) = &self.model else {
            return Ok(());
        };
        engine.configure_feedback_protection(Self::cancel_ttl_ns(engine, config)?, now_ns)?;
        if engine.state().model_fault.is_some() {
            if !self.decision_shadow {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
            return Ok(());
        }
        // A persisted posterior is evidence, not an authorization to reuse
        // old time/queue/parameters or to throw it away and wait a fixed
        // period from the prior. One recovery transition: verify identity
        // and causal coverage, reconcile the actual state, refilter the
        // recorded evidence, then reactivate atomically
        // (`reactivate_retained`). Public Shadow can attempt it on the
        // public stream. Account-observing and execution runs first reconcile
        // the private history through `recover`.
        // An interrupted retained posterior can never be reactivated (its
        // causal history is incomplete). Public Shadow keeps the installed
        // model and forms a new prior from current facts (final design §12:
        // the gap is re-identified online, the rest kept), instead of
        // staying unavailable until a new model is fitted.
        if self.public_shadow()
            && engine.state().model_unavailable.is_some()
            && engine.state().retained_continuous.as_ref().is_some_and(|r| r.observation_interrupted)
            && engine.state().authority_faults.is_empty()
        {
            let reason = engine.state().model_unavailable.clone()
                .unwrap_or_else(|| "observation interrupted".into());
            if let Err(error) = engine.apply(Event::RestartContinuousPosterior { reason, now_ns }) {
                // Kept visible: the outage reason names why it persists.
                let reason = format!("interrupted posterior cannot restart: {error}");
                if engine.state().model_unavailable.as_deref() != Some(reason.as_str()) {
                    engine.apply(Event::ModelUnavailable { reason, now_ns })?;
                }
            }
        }
        if engine.state().retained_continuous.is_some() && engine.state().continuous_state.is_none()
        {
            // The refilter walks the journal after the retained watermark:
            // attempted at most once per second of kernel time, not on every
            // market message. A failure is a reason to stay frozen (recorded
            // as ModelUnavailable), not an error of the market feed.
            let due = now_ns.saturating_sub(self.reactivation_attempt_ns.get()) >= 1_000_000_000;
            let reactivated =
                if self.public_shadow() && due && engine.state().authority_faults.is_empty() {
                    self.reactivation_attempt_ns.set(now_ns);
                    match self.reactivate_retained(engine, now_ns) {
                        Ok(reactivated) => reactivated,
                        Err(reason) => {
                            if engine.state().model_unavailable.is_none() {
                                engine.apply(Event::ModelUnavailable {
                                    reason: format!(
                                        "retained statistics cannot be reactivated: {reason}"
                                    ),
                                    now_ns,
                                })?;
                            }
                            false
                        }
                    }
                } else {
                    false
                };
            if !reactivated {
                return if self.decision_shadow {
                    Ok(())
                } else {
                    engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)
                };
            }
        }
        if self.fee_schedule_expired.is_some() {
            // No decision and no rewarm; resting quotes are withdrawn.
            return if self.decision_shadow {
                Ok(())
            } else {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        if engine.state().continuous_state.is_some()
            && engine
                .state()
                .public_sources
                .values()
                .any(|s| s.identified_gap())
            && engine.state().model_unavailable.is_none()
        {
            engine.apply(Event::ModelUnavailable {
                reason: "identified public history gap; conditional reconstruction required".into(),
                now_ns,
            })?;
        }
        if engine.state().model_unavailable.is_some() {
            let recoverable = engine.state().retained_continuous.is_some()
                && (!self.account_observation
                    || engine.state().system_health.as_ref().is_some_and(|h| h.private.is_healthy(now_ns))
                        && engine.state().health.as_ref().is_some_and(|h| now_ns < h.valid_until_ns))
                && engine.state().authority_faults.is_empty()
                && !engine
                    .state()
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap());
            if !(recoverable && self.reactivate_retained(engine, now_ns)?) {
                // Missing causal history is not a fresh prior. A verified
                // reconstruction must reactivate the retained posterior
                // before normal filtering.
                return if self.decision_shadow {
                    Ok(())
                } else {
                    engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)
                };
            }
        }
        // Bootstrap lacks a book/reference/mark by construction. This is not a
        // likelihood event and must not initialize a fictional posterior.
        let inputs = engine.state().reference_price.is_some()
            && engine.state().official_mark.is_some()
            && match &engine.state().system_health {
                Some(h) => h.book.is_healthy(now_ns),
                None => engine.state().book.invalid.is_none(),
            };
        if !inputs {
            if engine.state().continuous_state.is_some() {
                engine.apply(Event::ModelUnavailable {
                    reason: "required observations missing: gap is not survival evidence".into(),
                    now_ns,
                })?;
            }
            // Without them the model cannot be confirmed usable: a resting
            // quote is withdrawn whatever the model's own state.
            return if self.decision_shadow {
                Ok(())
            } else {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        let result = (|| -> Result<()> {
            // On a frame nothing below consumes the delivered market state
            // unless the frame lands on the posterior's own time: the prior
            // is formed and silence is claimed by the drained-queue timer.
            // Building it copies the whole book, so a frame only checks that
            // it could be built.
            if signature.is_some() {
                let origin = engine
                    .state()
                    .continuous
                    .as_ref()
                    .ok_or("fixed model absent")?
                    .time_origin_ns;
                let frame_time = mm_core::joint::belief_qvi::model_time(origin, now_ns)?;
                if engine.state().continuous_state.is_none()
                    || engine.state().continuous_time != Some(frame_time)
                {
                    return contracts::deliverable(
                        engine.state(),
                        now_ns,
                        &config.support,
                        config.maximum_market_age_ns,
                    );
                }
            }
            let received = contracts::delivered(
                engine.state(),
                engine
                    .state()
                    .continuous
                    .as_ref()
                    .ok_or("fixed model absent")?
                    .time_origin_ns,
                now_ns,
                &config.support,
                config.maximum_market_age_ns,
            )?;
            let artifact = engine
                .state()
                .continuous
                .as_ref()
                .ok_or("fixed model absent")?;
            if engine.state().continuous_state.is_none() {
                // The prior is formed at the kernel clock, and a frame is
                // applied later than it was received. Formed on a frame, the
                // prior would be dated after frames still queued behind it,
                // and their receipts would precede it. The drained-queue
                // timer forms it instead (frames returned above): no
                // received frame is then unapplied.
                let initial = artifact.condition(engine.state(), &config.initial, &received)?;
                engine.apply(Event::ObservedPrior {
                    initial: Box::new(initial),
                    flow_id: config.initial_flow.clone(),
                    model_hash: artifact.identity()?.1,
                    evidence_hash: config.prior_evidence_hash.clone(),
                    received: Box::new(received.clone()),
                    now_ns,
                })?;
            } else {
                // A drained frame retains its receipt time. Do not claim
                // silence through queue residence while later receipts may
                // still be waiting; the drained-queue timer advances belief.
                if signature.is_none()
                    && engine
                        .state()
                        .continuous_time
                        .is_some_and(|last| last < received.time)
                {
                    let flow_id = artifact.evidence_flow(engine.state(), &config.initial_flow);
                    let coverage_complete =
                        engine.state().system_health.as_ref().is_some_and(|health| {
                            health.book.is_healthy(now_ns)
                                && health.trade.is_healthy(now_ns)
                                && (self.public_shadow() || health.private.is_healthy(now_ns))
                        });
                    engine.apply(Event::JointEvidence {
                        observation: Box::new(mm_core::input::JointFrame {
                            observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                                receive_ns: now_ns,
                                coverage_complete,
                            },
                            flow_id,
                            support: config.support.clone(),
                            maximum_market_age_ns: config.maximum_market_age_ns,
                        }),
                        now_ns,
                    })?;
                }
            }
            if self.decision_shadow && signature.is_none()
                && self.shadow_review_ns.get().is_some_and(|deadline| now_ns < deadline)
            {
                return Ok(());
            }
            if now_ns >= engine.state().risk_send_deadline_ns()? {
                return Ok(());
            }
            let id = engine
                .state()
                .commands
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("command id overflow")?;
            // A scheduler that cannot plan (e.g. halted with a pending order) is
            // not model evidence; the driver surfaces it on its own call.
            if engine.state().authority_faults.is_empty()
                && (self.decision_shadow
                    || matches!(
                        engine.next_work(now_ns, id),
                        Ok(Work::DecideContinuous { .. })
                    ))
            {
                use crate::stage_marks::{Mark, stamp};
                self.decision_opportunities.set(self.decision_opportunities.get().saturating_add(1));
                if self.decision_shadow {
                    // A latched halt or emergency leaves a public-only Core
                    // nothing to value; a refused job would fault the model
                    // and be retried on every event.
                    if self.public_shadow() && !engine.state().public_shadow_halts_clear() {
                        return Ok(());
                    }
                    let (next, chain_hash) = engine.chain_head();
                    let replaced = self.shadow_jobs.borrow_mut().latest.replace(ShadowJob {
                        state: engine.state_snapshot(),
                        delivered: received,
                        frame: shadow_frame,
                        input_cut: (next.checked_sub(1).ok_or("missing Shadow input WAL cut")?, chain_hash),
                        now_ns,
                        prior_review_ns: self.shadow_review_ns.get(),
                    });
                    if replaced.is_some() {
                        self.superseded_snapshots.set(self.superseded_snapshots.get().saturating_add(1));
                    }
                } else {
                    self.decisions.set(self.decisions.get() + 1);
                    let assessment = engine.state_snapshot().assess_continuous(received, now_ns)?;
                    stamp(Mark::Qvi);
                    let admits_send = assessment.admits_send();
                    let deadline = assessment.compute_deadline();
                    engine.commit_assessment(assessment)?;
                    if deadline {
                        self.compute_deadlines.set(self.compute_deadlines.get() + 1);
                    }
                    if admits_send {
                        self.proposals.set(self.proposals.get() + 1);
                        stamp(Mark::Proposal);
                        stamp(Mark::Admit);
                    } else {
                        engine.prepare_protective_cancels(
                            Self::cancel_ttl_ns(engine, config)?,
                            now_ns,
                        )?;
                    }
                }
            }
            Ok(())
        })();
        if !engine.state().authority_faults.is_empty() {
            if !self.decision_shadow {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
        }
        if let Err(reason) = result {
            if mm_core::joint::qvi::compute_deadline(&reason) {
                self.compute_deadlines.set(self.compute_deadlines.get() + 1);
            } else if mm_core::joint::qvi::outside_value_support(&reason) {
                engine.apply(Event::ModelUnavailable { reason, now_ns })?;
            } else if mm_core::contracts::market_evidence_unavailable(&reason) {
                // Missing or stale market evidence is an observation gap:
                // freeze an active posterior; without one, wait for fresh
                // evidence to form the prior. Never a model fault.
                if engine.state().continuous_state.is_some() && engine.state().model_unavailable.is_none() {
                    engine.apply(Event::ModelUnavailable { reason, now_ns })?;
                }
            } else {
                engine.apply(Event::ModelFault { reason })?;
            }
            if !self.decision_shadow {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
        }
        Ok(())
    }
    /// Decisions that ended in ComputeDeadline since the session started.
    pub fn compute_deadlines(&self) -> u64 {
        self.compute_deadlines.get()
    }
    /// Decision evaluations and proposals since the session started.
    pub fn decisions(&self) -> (u64, u64) {
        (self.decisions.get(), self.proposals.get())
    }
    pub fn decision_opportunities(&self) -> u64 { self.decision_opportunities.get() }
    pub fn superseded_snapshots(&self) -> u64 { self.superseded_snapshots.get() }
    fn cancel_ttl_ns(engine: &Engine, config: &ModelIngress) -> Result<u64> {
        match &config.recovery {
            Some(policy) => Ok(policy.cancel_ttl_ns),
            None => engine
                .state()
                .config
                .safety_policy
                .health_ttl_ms
                .checked_mul(1_000_000)
                .ok_or_else(|| "health ttl overflow".into()),
        }
    }
    /// Starts (Some) or stops recording committed batches; returns the
    /// previous recorder with what it collected.
    pub fn set_observation_tap(&mut self, tap: Option<ObservationTap>) -> Option<ObservationTap> {
        std::mem::replace(&mut self.tap, tap)
    }
    /// Takes the batches recorded since the last call.
    pub fn take_tapped(&mut self) -> Vec<TappedBatch> {
        self.tap
            .as_mut()
            .map(|t| std::mem::take(&mut t.batches))
            .unwrap_or_default()
    }
    /// Production adapters use this shared boundary.
    pub fn canonical(&mut self, engine: &mut Engine, frame: Frame, apply_ns: u64) -> Result<u64> {
        // Canonical frames share the same persistent deployment identity as
        // decoded public/private input. Do not let this public entry point
        // apply evidence before the adapter binding has been checked and WALed.
        self.binding.bind_engine(engine)?;
        self.apply_frame(engine, frame, apply_ns, false)
    }
    fn joint_frame(
        &self,
        state: &mm_core::engine::State,
        frame: &Frame,
        signature: Option<&str>,
    ) -> Result<mm_core::input::JointFrame> {
        use mm_core::joint::belief_qvi::{
            CommandCompletionKind, DeliveredCommandCompletion, DeliveredFillLeg, JointObservation,
            ObservationIdentity,
        };
        let config = self
            .model
            .as_ref()
            .ok_or("joint input lacks release ingress")?;
        let artifact = state.continuous.as_ref().ok_or("joint artifact missing")?;
        let identity = ObservationIdentity {
            source: format!("{}/{}", frame.run_id, frame.source),
            epoch: frame.epoch,
            sequence: frame.sequence,
            receive_ns: frame.receive_ns,
            evidence_sha256: frame.evidence_hash.clone(),
        };
        let funding_ids: Vec<&str> = frame
            .facts
            .iter()
            .filter_map(|fact| match fact {
                mm_core::input::Fact::Cash { id, .. }
                    if id.contains(":income:FUNDING_FEE:")
                        || id.contains(":income:SPECIAL_FUNDING_FEE:") =>
                {
                    Some(id.as_str())
                }
                _ => None,
            })
            .collect();
        let funding = if funding_ids.is_empty() {
            None
        } else {
            if funding_ids.len() != 1 {
                return Err("one evidence frame cannot contain multiple funding settlements".into());
            }
            let forecast = state
                .funding_forecast
                .as_ref()
                .ok_or("funding settlement lacks an authoritative funding forecast")?;
            let mark = state
                .official_mark
                .as_ref()
                .ok_or("funding settlement lacks an authoritative mark price")?;
            let scale = 10_f64.powi(i32::from(forecast.rate_scale));
            let rate = forecast.rate_atoms as f64 / scale;
            let tick_lot_value = artifact
                .joint
                .mark_wealth
                .as_ref()
                .ok_or("funding settlement lacks a mark-wealth contract")?
                .tick_lot_value;
            let cash_per_lot = mark.price_atoms as f64 * rate * tick_lot_value;
            if !cash_per_lot.is_finite() || !scale.is_finite() || scale <= 0.0 {
                return Err("funding settlement has a nonfinite cash contract".into());
            }
            Some((funding_ids[0].to_owned(), cash_per_lot))
        };
        let legs = frame
            .facts
            .iter()
            .filter_map(|fact| match fact {
                mm_core::input::Fact::Fill { order_id, trade } => Some((order_id, trade)),
                _ => None,
            })
            .map(|(id, trade)| {
                let order = state
                    .orders
                    .get(id)
                    .ok_or("delivered fill lacks stable canonical order")?;
                Ok(DeliveredFillLeg {
                    order: mm_core::joint::market::OrderKey {
                        id: *id,
                        generation: order.generation,
                    },
                    trade_id: trade.id,
                    quantity_atoms: trade.quantity,
                    price_atoms: trade.price,
                    fee_atoms: trade.fee,
                    fee_residual: trade.fee_residual,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if unsupported_query(state, frame) {
            return Err(
                "historical query is not a live notification or a no-fill observation".into(),
            );
        }
        let completions = frame
            .facts
            .iter()
            .filter_map(|fact| {
                let mm_core::input::Fact::OrderTerminal {
                    order,
                    total,
                    filled,
                    status,
                    receipt,
                } = fact
                else {
                    return None;
                };
                let amend_cancelled = receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.outcome == ReceiptOutcome::AmendCancelled);
                if amend_cancelled {
                    // The outcome is correlated to the old target, never the
                    // amendment's uninstalled result generation. The model
                    // supplies the observation label; does not infer a generic ACK.
                    let labels: std::collections::BTreeSet<_> = artifact
                        .joint
                        .law
                        .events
                        .iter()
                        .filter_map(|event| event.completion.as_ref())
                        .filter(|completion| {
                            matches!(completion.kind, CommandCompletionKind::AmendCancelled)
                        })
                        .map(|completion| completion.label.as_str())
                        .collect();
                    if labels.len() != 1 {
                        return Some(Err(
                            "amend cancellation lacks a unique released completion label".into(),
                        ));
                    }
                    return Some(Ok(DeliveredCommandCompletion {
                        order: order.clone(),
                        label: (*labels.first().expect("one completion label")).to_owned(),
                        total_atoms: *total,
                        filled_atoms: *filled,
                    }));
                }
                state
                    .orders
                    .get(&order.id)
                    .filter(|managed| managed.reduce_only)
                    .map(|_| {
                        Ok(DeliveredCommandCompletion {
                            order: order.clone(),
                            label: status.clone(),
                            total_atoms: *total,
                            filled_atoms: *filled,
                        })
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let observation = if let Some((settlement_id, cash_per_lot)) = funding {
            if !legs.is_empty() || !completions.is_empty() {
                return Err("funding settlement frame cannot contain execution evidence".into());
            }
            JointObservation::Funding {
                identity,
                settlement_id,
                cash_per_lot,
            }
        } else if !legs.is_empty() || !completions.is_empty() {
            if matches!(
                frame.source.as_str(),
                "private/history" | "private/order-query"
            ) {
                JointObservation::Reconciliation {
                    identity,
                    legs,
                    completions,
                }
            } else {
                JointObservation::Private {
                    identity,
                    legs,
                    completions,
                }
            }
        } else {
            let base = config
                .batch_labels
                .get(signature.ok_or("joint batch lacks observation signature")?)
                .ok_or(UNRELEASED_BATCH)?;
            match base {
                None => JointObservation::Side { identity },
                Some(label) if let Some(trade) = frame.joint_aggregate_trade()? => {
                    JointObservation::Public {
                        identity,
                        label: label.clone(),
                        trade: trade.clone(),
                    }
                }
                Some(label) => JointObservation::Other {
                    identity,
                    label: label.clone(),
                },
            }
        };
        Ok(mm_core::input::JointFrame {
            observation,
            flow_id: artifact.evidence_flow(state, &config.initial_flow),
            support: config.support.clone(),
            maximum_market_age_ns: config.maximum_market_age_ns,
        })
    }
    fn apply_frame(
        &mut self,
        engine: &mut Engine,
        frame: Frame,
        apply_ns: u64,
        public_transport: bool,
    ) -> Result<u64> {
        crate::stage_marks::stamp(crate::stage_marks::Mark::Decode);
        let private_frame = frame.source.starts_with("private/");
        let repeated = engine.state().public_duplicate(&frame)?
            || engine
                .state()
                .source_sequences
                .get(&frame.source)
                .is_some_and(|(seq, hash)| *seq == frame.sequence && *hash == frame.evidence_hash);
        if repeated {
            return Ok(engine.state().sequence);
        }
        // Historical query arrival is exogenous. Only positive fill records
        // have an implemented reconciliation likelihood; an empty page, cash
        // or order snapshot does not certify absence of unreported fills.
        let unsupported_query = unsupported_query(engine.state(), &frame);
        if unsupported_query {
            Self::suspend_query_model(
                engine,
                "historical account query lacks a joint observation contract",
            )?;
        }
        // Content is read from the canonical state before the batch: the
        // book its trades hit and the queue its fills came from.
        // A batch whose content cannot be quantized still reaches the core;
        // its signature is then outside every released schema (refused).
        // Compute content once from pre-batch canonical state. Private source
        // names are part of the event kind because account/order user-stream
        // events can carry no canonical market or fill facts; they must not
        // collapse to the same empty signature.
        let schema = self.model.as_ref().map(|m| &m.observation_schema);
        let schema = schema.or_else(|| self.tap.as_ref().map(|t| &t.schema));
        let (signature, _content) = schema
            .map(|schema| batch_content(schema, engine.state(), &frame))
            .map_or((None, None), |(signature, content)| {
                (Some(signature), content)
            });
        let metadata_only = metadata_only(engine.state(), &frame)?;
        let joint = if !unsupported_query
            && !metadata_only
            && (engine.state().continuous_joint.is_some()
                || engine
                    .state()
                    .retained_continuous
                    .as_ref()
                    .is_some_and(|retained| retained.joint.is_some()))
            && engine.state().model_fault.is_none()
        {
            match self.joint_frame(engine.state(), &frame, signature.as_deref()) {
                Ok(input) => Some(Box::new(input)),
                // A batch the release has no observation law for (a book
                // snapshot after a reconnect, an invalid book, a historical
                // trade): the release's own contract is that the posterior
                // freezes and is re-filtered, not that the model is broken.
                Err(reason) if reason == UNRELEASED_BATCH => {
                    if engine.state().model_unavailable.is_none() {
                        engine.apply(Event::ModelUnavailable {
                            reason,
                            now_ns: frame.receive_ns.max(engine.state().clock_ns),
                        })?;
                    }
                    None
                }
                Err(reason) => {
                    engine.apply(Event::ModelFault { reason })?;
                    None
                }
            }
        } else {
            None
        };
        let tapped_frame = self.tap.as_ref().map(|_| frame.clone());
        let shadow_frame = (self.decision_shadow && self.model.is_some() && !metadata_only && !unsupported_query)
            .then(|| ShadowFrame {
                source: frame.source.clone(),
                epoch: frame.epoch,
                sequence: frame.sequence,
                receive_ns: frame.receive_ns,
                evidence_hash: frame.evidence_hash.clone(),
            });
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
            joint,
        })?;
        crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
        if private_frame {
            crate::stage_marks::stamp(crate::stage_marks::Mark::Private);
        }
        if let Some(tap) = &mut self.tap {
            tap.batches.push(TappedBatch {
                applied_state: Box::new(engine.state().clone()),
                frame: tapped_frame.ok_or("observation tap frame missing")?,
                training_exclusion: training_exclusion(unsupported_query, metadata_only),
                signature: signature.clone().ok_or("observation tap schema missing")?,
                content: _content,
                apply_ns,
                causal_gap: causal_gap(engine.state()),
                record_sequence: sequence,
                // Read with the state above: both are the kernel after its
                // last accepted record.
                wal_sequence: engine.chain_head().0.saturating_sub(1),
                chain_hash: engine.chain_head().1,
            });
        }
        if metadata_only || unsupported_query {
            self.refresh_health(engine, apply_ns)?;
            return Ok(sequence);
        }
        self.refresh_health(engine, apply_ns)?;
        self.observe_model(engine, signature.as_deref(), shadow_frame, apply_ns)?;
        self.refresh_health(engine, apply_ns)?;
        Ok(sequence)
    }
    /// Validity is supplied by the actual request/freshness contract. An
    /// unbounded or unknown expiry is recorded as unknown, never permission
    /// to quote. The two endpoints keep separate canonical source identities.
    #[allow(clippy::too_many_arguments)]
    pub fn official_at_with_validity(
        &mut self,
        engine: &mut Engine,
        endpoint: &str,
        raw: &[u8],
        receive_ns: u64,
        wall_time_ns: Option<u64>,
        clock_offset_ms: Option<(i64, i64)>,
        valid_until_ns: Option<u64>,
    ) -> Result<u64> {
        let rate_limits = if endpoint == "/fapi/v1/exchangeInfo" {
            let validated = (|| {
                crate::instrument::validate_orders(
                    &self.binding,
                    raw,
                    engine.state().config.maximum_orders,
                )?;
                if valid_until_ns.is_some_and(|until| until <= receive_ns) {
                    return Err("official rules validity already expired at receipt".into());
                }
                crate::binance_request_load::parse_limits(raw)
            })();
            match validated {
                Ok(limits) => limits,
                Err(reason) => {
                    engine.apply(Event::Trip {
                        reason: "exchange_rules_changed".into(),
                    })?;
                    return Err(reason);
                }
            }
        } else if endpoint == "/fapi/v1/time" && clock_offset_ms.is_some() {
            BTreeMap::new()
        } else {
            return Err("unsupported or unmeasured official response".into());
        };
        let source = format!("official{endpoint}");
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |(s, _)| {
                s.checked_add(1).ok_or("official source sequence overflow")
            })?;
        let evidence_hash = crate::hash(raw);
        let observation = mm_core::input::AuthorityObservation {
            endpoint: endpoint.into(),
            evidence_hash: evidence_hash.clone(),
            contract_sha256: mm_core::joint::controller::fingerprint(&self.binding.contract)?,
            receive_ns,
            wall_time_ns,
            valid_until_ns,
            clock_offset_ms,
            accounting_time_policy: None,
            rate_limits,
        };
        self.canonical(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![mm_core::input::Fact::AuthorityObservation(observation)],
                delivered: None,
            },
            receive_ns.max(engine.state().clock_ns),
        )
    }
    pub fn public(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
    ) -> Result<Option<u64>> {
        self.public_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn public_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<Option<u64>> {
        self.public_provenance_at(engine, raw, receive_ns, apply_ns, None, None)
    }
    pub fn public_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        connection: Option<u32>,
        wall_time_ns: Option<u64>,
    ) -> Result<Option<u64>> {
        self.binding.bind_engine(engine)?;
        if let Some(connection) = connection {
            if self
                .last_public_connection
                .is_some_and(|old| connection < old)
            {
                engine.apply(Event::ModelFault {
                    reason: "backward public connection".into(),
                })?;
                return Err("backward public connection".into());
            }
            if self
                .last_public_connection
                .is_some_and(|old| connection != old)
            {
                self.disconnect_public(engine, "public connection epoch changed")?;
            }
            self.last_public_connection = Some(connection);
        }
        // Connection transitions are transport evidence even when the first
        // packet on the new connection repeats an exchange event.
        let packet = crate::market::PublicPacket::new(raw);
        let observation = self.market.observation(&packet);
        if let Ok(observation) = &observation {
            match engine
                .state()
                .public_sources
                .get(observation.stream.source())
                .map_or(Ok(false), |cursor| -> Result<bool> {
                    Ok(cursor.duplicate(observation)? && !cursor.reconstructs_depth(observation))
                }) {
                Ok(true) => return Ok(None),
                Err(reason) => {
                    engine.apply(Event::ModelFault {
                        reason: reason.clone(),
                    })?;
                    return Err(reason);
                }
                Ok(false) => {}
            }
        }
        if let Ok(mut observation) = observation.clone()
            && observation.stream == mm_core::input::PublicStream::AggregateTrade
            && engine
                .state()
                .public_sources
                .get(observation.stream.source())
                .and_then(|cursor| cursor.native_sequence)
                .zip(observation.native_sequence)
                .is_some_and(|(high, id)| id < high)
        {
            // Late missing public evidence is not replayed into today's BBO,
            // trade or past policy. Preserve the complete observed trade so a
            // verified conditional reconstruction has price/quantity/side,
            // not only an identity hash.
            let historical_trade = self.market.decode_historical_trade(&packet, receive_ns)?;
            observation.historical = true;
            observation.connection = connection;
            observation.environment = connection.map(|_| {
                match self.binding.environment {
                    crate::Environment::Live => "live",
                    crate::Environment::Demo => "demo",
                }
                .into()
            });
            let source = observation.stream.source().to_owned();
            let sequence = engine
                .state()
                .source_sequences
                .get(&source)
                .map_or(Ok(1), |(s, _)| {
                    s.checked_add(1).ok_or("public source sequence overflow")
                })?;
            let exchange_time_ns = crate::market::exchange_time_ns(&observation)?;
            let evidence_hash = observation.raw_sha256.clone();
            let frame = Frame {
                epoch: observation.epoch,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns,
                evidence_hash,
                facts: vec![
                    mm_core::input::Fact::PublicObservation(observation),
                    historical_trade,
                ],
                delivered: None,
            };
            let result = self.apply_frame(engine, frame, apply_ns, false);
            if let Err(reason) = &result {
                engine.apply(Event::ModelFault {
                    reason: reason.clone(),
                })?;
            } else if engine.state().continuous_state.is_some()
                && engine.state().model_unavailable.is_none()
                // A print older than the source's declared history origin
                // (`PublicCursor::rebase_origin`) precedes the posterior's
                // own prior: it is history evidence, not a hole in what the
                // posterior was conditioned on.
                && engine
                    .state()
                    .public_sources
                    .get(mm_core::input::PublicStream::AggregateTrade.source())
                    .is_none_or(|cursor| {
                        cursor.gap != Some(mm_core::input::PublicGap::InitialHistory)
                    })
            {
                engine.apply(Event::ModelUnavailable {
                    reason: "late historical evidence requires conditional reconstruction".into(),
                    now_ns: apply_ns,
                })?;
            }
            return result.map(Some);
        }
        let mut next = self.market.clone();
        next.sync_sequences(engine.state());
        let mut facts_committed = false;
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let committed = (|| {
            let Some(mut frame) = next.decode_canonical_packet(
                &packet,
                observation,
                receive_ns,
                &engine.state().book,
            )?
            else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(None);
            };
            frame.wall_time_ns = wall_time_ns.unwrap_or(0);
            for fact in &mut frame.facts {
                if let mm_core::input::Fact::PublicObservation(observation) = fact {
                    observation.connection = connection;
                    observation.environment = connection.map(|_| {
                        match self.binding.environment {
                            crate::Environment::Live => "live",
                            crate::Environment::Demo => "demo",
                        }
                        .into()
                    });
                }
            }
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when the statistical observation is unsupported. A
            // frame without Delivered remains a canonical-only frame.
            // Commit adapter cursors only after the core accepts the frame.
            let kernel_health = self.kernel_health;
            let (source, sequence, hash) = (
                frame.source.clone(),
                frame.sequence,
                frame.evidence_hash.clone(),
            );
            let result = self.apply_frame(engine, frame, apply_ns, kernel_health);
            facts_committed = engine
                .state()
                .source_sequences
                .get(&source)
                .is_some_and(|(seq, h)| *seq == sequence && *h == hash);
            result.map(Some)
        })();
        match committed {
            // A frame without facts leaves the book unchanged but may still
            // advance adapter cursors (the Binance snapshot bridge).
            Ok(sequence) => {
                self.market = next;
                Ok(sequence)
            }
            Err(reason) => {
                if facts_committed {
                    self.market = next;
                } else {
                    self.last_public_transport_ns = previous;
                }
                // A rejected source event cannot leave a previously usable
                // model quoting through an unidentified gap or conflict.
                engine.apply(Event::ModelFault {
                    reason: format!("public evidence rejected: {reason}"),
                })?;
                Err(reason)
            }
        }
    }
    pub fn private(&mut self, engine: &mut Engine, raw: &[u8], receive_ns: u64) -> Result<u64> {
        self.private_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn private_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.private_provenance_at(engine, raw, receive_ns, apply_ns, None, None)
    }
    pub fn private_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
        connection: Option<u32>,
    ) -> Result<u64> {
        self.binding.check_state(engine.state())?;
        if let Some(connection) = connection {
            if self
                .last_private_connection
                .is_some_and(|old| connection < old)
            {
                return Err("backward private connection".into());
            }
            if self
                .last_private_connection
                .is_some_and(|old| old != connection)
            {
                self.disconnect(engine, true)?;
                self.private_epoch = self
                    .private_epoch
                    .checked_add(1)
                    .ok_or("private epoch overflow")?;
            }
            self.last_private_connection = Some(connection);
        }
        let result = self.private_inner(engine, raw, receive_ns, apply_ns, wall_time_ns);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    fn private_facts(
        &mut self,
        state: &mm_core::engine::State,
        evidence: &private::PrivateEvidence,
        receive_ns: u64,
    ) -> Result<(Vec<mm_core::input::Fact>, usize)> {
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let (mut facts, external) = self.fills.facts(&self.binding, state, evidence)?;
        // Keep the terminal in the very same canonical/WAL transaction as
        // its last TRADE. The joint law consumes one notification, not two
        // independent hazards; the ledger still books only the actual fill.
        if v["e"] == "ORDER_TRADE_UPDATE" {
            let status = v["o"]["X"].as_str().ok_or("private order status absent")?;
            if matches!(
                status,
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            ) {
                for observed in &evidence.orders {
                    let Some(id) = observed
                        .client_id
                        .as_deref()
                        .and_then(|id| self.binding.order_id(id).ok())
                    else {
                        continue;
                    };
                    let managed = state
                        .orders
                        .get(&id)
                        .ok_or("terminal for unknown managed order")?;
                    if observed.side != managed.order.side {
                        return Err("terminal side conflicts with managed order".into());
                    }
                    let mut receipts = state.commands.iter().filter_map(|(&command_id, intent)| {
                        if !matches!(
                            intent.command.action,
                            Action::Reduce { .. } | Action::Post { .. } | Action::Cancel { .. }
                        ) {
                            return None;
                        }
                        crate::reconcile::private_terminal_receipt(
                            &self.binding,
                            state,
                            command_id,
                            observed,
                            receive_ns,
                        )
                        .ok()
                    });
                    let mut receipt = receipts.next();
                    if receipts.next().is_some() {
                        return Err("ambiguous private terminal command".into());
                    }
                    if receipt.is_none() {
                        if let Some((command_id, total, filled)) = correlated_cancelled_amendment(
                            &self.binding,
                            state,
                            receive_ns,
                            evidence,
                        )? {
                            receipt = Some(Receipt {
                                command_id,
                                outcome: ReceiptOutcome::AmendCancelled,
                                total,
                                filled,
                                terminal: true,
                                evidence: evidence.evidence_hash.clone(),
                            });
                        }
                    }
                    if status == "REJECTED" {
                        if let Some(receipt) = &mut receipt {
                            receipt.outcome = ReceiptOutcome::Rejected;
                        }
                    }
                    facts.push(mm_core::input::Fact::OrderTerminal {
                        order: mm_core::joint::market::OrderKey {
                            id,
                            generation: managed.generation,
                        },
                        total: observed.total,
                        filled: observed.filled,
                        status: status.into(),
                        receipt,
                    });
                }
            }
        }
        Ok((facts, external))
    }
    fn private_inner(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = v["e"].as_str().ok_or("missing private event")?;
        let source = format!("private/{}", source.trim_end_matches("_snapshot"));
        let mut next = self.clone();
        let (facts, external) = next.private_facts(engine.state(), &evidence, receive_ns)?;
        let event = v["e"].as_str();
        let paired_account = event == Some("ACCOUNT_UPDATE")
            && v["T"].as_u64().is_some_and(|t| Some(t) == next.last_managed_trade_ms)
            && crate::binance_account::corroborates_fill(&self.binding, engine.state(), v).unwrap_or(false);
        next.last_managed_trade_ms = evidence.fills.first()
            .filter(|f| external == 0 && f.fee.is_some() && evidence.fills.len() == 1)
            .map(|f| f.event_ms);
        // The fill classifier cannot see an external resting order before its
        // first execution. A namespace match alone is not proof of ownership.
        let unknown_order = evidence.orders.iter().any(|order| {
            order.client_id.as_deref()
                .and_then(|client| self.binding.order_id(client).ok())
                .is_none_or(|id| !engine.state().orders.contains_key(&id))
        });
        let requires_account_refresh = external > 0 || unknown_order
            // Fully identified managed-order updates are applied through the
            // same frame and do not require a full account read. A removal
            // carries no quantities or executions, so recovery must verify it.
            || !evidence.removed.is_empty()
            || matches!(
                event,
                Some("MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            ) || (event == Some("ACCOUNT_UPDATE") && !paired_account);
        // Commit the risk lock before this private frame can advance the
        // model. Otherwise a stale account health snapshot could authorize a
        // decision in between observing the event and applying its halt.
        if requires_account_refresh {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        let halt = match event {
            Some("MARGIN_CALL") => Some(MARGIN_CALL_HALT),
            Some("ACCOUNT_CONFIG_UPDATE") => Some(ACCOUNT_MODE_HALT),
            Some("listenKeyExpired") => Some("private_connection_lost"),
            Some(
                "ALGO_UPDATE"
                | "STRATEGY_UPDATE"
                | "GRID_UPDATE"
                | "CONDITIONAL_ORDER_TRIGGER_REJECT",
            ) => Some(EXTERNAL_ALGO_HALT),
            _ => None,
        };
        if let Some(reason) = halt {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        // A venue forced close (ADL, liquidation, settlement) is a fact of its
        // own: it halts new risk with its cause, not only an account refresh.
        let mut forced: Vec<&'static str> = evidence
            .fills
            .iter()
            .filter_map(|f| f.client_id.as_deref())
            .chain(
                evidence
                    .orders
                    .iter()
                    .filter_map(|o| o.client_id.as_deref()),
            )
            .filter_map(forced_close_halt)
            .chain(
                evidence
                    .removed
                    .iter()
                    .filter(|r| r.reason.as_deref() == Some("liquidation"))
                    .map(|_| LIQUIDATION_EXECUTION_HALT),
            )
            .collect();
        forced.sort_unstable();
        forced.dedup();
        for reason in forced {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("private source sequence overflow")
            })?;
        let frame = Frame {
            epoch: self.private_epoch,
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: wall_time_ns.unwrap_or(0),
            exchange_time_ns: v["T"]
                .as_u64()
                .or(v["E"].as_u64())
                .map(|ms| {
                    ms.checked_mul(1_000_000)
                        .ok_or("private exchange timestamp overflow")
                })
                .transpose()?,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
            delivered: None,
        };
        let source = frame.source.clone();
        let evidence_hash = frame.evidence_hash.clone();
        let result = next.canonical(engine, frame, apply_ns);
        let committed = engine
            .state()
            .source_sequences
            .get(&source)
            .is_some_and(|(s, h)| *s == sequence && *h == evidence_hash);
        if committed {
            next.last_private_transport_ns = receive_ns;
            *self = next.clone();
        }
        let seq = result?;
        // Account/order changes and event-specific halts were risk-locked
        // before the model-facing canonical frame.
        next.last_private_transport_ns = receive_ns;
        *self = next;
        Ok(seq)
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        self.binding.bind_engine(engine)?;
        if private {
            self.last_managed_trade_ms = None;
            engine.apply(Event::Trip {
                reason: "private_connection_lost".into(),
            })?;
            self.last_private_transport_ns = 0;
        } else {
            self.disconnect_public(engine, "public_connection_lost")?;
        }
        Ok(())
    }
    /// The public connection's evidence ends here: the book is invalid until
    /// a fresh snapshot, for `reason`.
    pub fn disconnect_public(&mut self, engine: &mut Engine, reason: &str) -> Result<()> {
        self.binding.bind_engine(engine)?;
        engine.apply(Event::BookInvalid {
            reason: reason.into(),
        })?;
        self.last_public_transport_ns = 0;
        self.market.disconnect()?;
        if engine.state().continuous_state.is_some() && engine.state().model_unavailable.is_none() {
            engine.apply(Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: engine.state().clock_ns,
            })?;
        }
        Ok(())
    }
    pub fn transport_deadlines(&self, ttl_ns: u64) -> Option<(u64, u64)> {
        if self.last_private_transport_ns == 0 || self.last_public_transport_ns == 0 {
            return None;
        }
        Some((
            self.last_public_transport_ns.checked_add(ttl_ns)?,
            self.last_private_transport_ns.checked_add(ttl_ns)?,
        ))
    }
    pub fn transport(&mut self, engine: &mut Engine, private: bool, now_ns: u64) -> Result<u64> {
        self.transport_at(engine, private, now_ns, now_ns)
    }
    pub fn transport_at(
        &mut self,
        engine: &mut Engine,
        private: bool,
        now_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let source = if private {
            "private/transport"
        } else {
            "public/transport"
        };
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("transport sequence overflow")
            })?;
        let evidence_hash = crate::hash(format!("{source}:{sequence}:{now_ns}").as_bytes());
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(Frame {
                epoch: if private {
                    self.private_epoch
                } else {
                    // Connection numbers restart with the process; the
                    // epoch continues above the one the journal holds.
                    self.public_epoch
                        .checked_add(self.last_public_connection.map_or(0, |c| u64::from(c) + 1))
                        .ok_or("public transport epoch overflow")?
                        .max(1)
                },
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![],
                delivered: None,
            }),
            applied_ns: apply_ns,
            public_transport: false,
            joint: None,
        })?;
        if private {
            self.last_private_transport_ns = now_ns;
        } else {
            self.last_public_transport_ns = now_ns;
        }
        Ok(sequence)
    }
    pub fn apply_history(
        &mut self,
        engine: &mut Engine,
        evidence: &crate::private::PrivateEvidence,
        extra: Vec<mm_core::input::Fact>,
        now_ns: u64,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let mut registry = self.fills.clone();
        let (mut facts, external) = registry.facts(&self.binding, engine.state(), evidence)?;
        facts.extend(extra);
        let source = "private/history";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("history sequence overflow")
            })?;
        let sequence = self.apply_frame(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash: evidence.evidence_hash.clone(),
                facts,
                delivered: None,
            },
            now_ns,
            false,
        )?;
        // As on the stream: the reconciliation that follows decides whether
        // the account still agrees with the ledger.
        let sequence = if external > 0 {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?
        } else {
            sequence
        };
        self.fills = registry;
        Ok(sequence)
    }
    /// Preserve the original posterior before a query changes canonical facts.
    /// Query timing is neither a spontaneous notification hazard nor proof
    /// of no fill; a later timer cannot repair that missing observation law.
    fn suspend_query_model(engine: &mut Engine, reason: &str) -> Result<()> {
        if engine.state().continuous_state.is_some()
            && engine.state().model_fault.is_none()
            && engine.state().model_unavailable.is_none()
        {
            engine.apply(Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: engine.state().clock_ns,
            })?;
        }
        Ok(())
    }
    /// See `clear_shutdown_on_reconcile`.
    pub fn set_clear_shutdown_on_reconcile(&mut self, clear: bool) {
        self.clear_shutdown_on_reconcile = clear;
    }
    /// The bound fee schedule is no longer in effect (wall clock, checked by
    /// the service): the fee gate cannot judge quotes any more. Takes the
    /// model-outage path once (`Event::ModelUnavailable` with `reason`, which
    /// abandons unsent posts and amends), then holds every new decision and
    /// withdraws resting quotes through the cancel lane for the rest of the
    /// run: model inputs do not rewarm it. A restart refuses to start until
    /// the configuration carries a schedule in effect. Returns whether this
    /// call latched it.
    pub fn expire_fee_schedule(
        &mut self,
        engine: &mut Engine,
        reason: &str,
        now_ns: u64,
    ) -> Result<bool> {
        self.binding.bind_engine(engine)?;
        if self.fee_schedule_expired.is_some() {
            return Ok(false);
        }
        self.fee_schedule_expired = Some(reason.to_owned());
        let state = engine.state();
        if state.model_fault.is_none()
            && state.continuous.is_some()
            && state.continuous_state.is_some()
        {
            engine.apply(Event::ModelUnavailable {
                reason: reason.to_owned(),
                now_ns,
            })?;
        }
        Ok(true)
    }
    /// See `expire_fee_schedule`.
    pub fn fee_schedule_expired(&self) -> Option<&str> {
        self.fee_schedule_expired.as_deref()
    }
    /// See `clear_clock_halt_on_reconcile`.
    pub fn set_clear_clock_halt_on_reconcile(&mut self, clear: bool) {
        self.clear_clock_halt_on_reconcile = clear;
    }
    /// Halts a complete reconciliation clears.
    pub(crate) fn reconcile_clears(&self) -> Vec<&'static str> {
        let mut halts = vec![
            "private_evidence_invalid",
            "private_stream_gap",
            // A delta before its snapshot: a complete reconciliation covers
            // whatever the unanchored stream could have missed.
            "private_sequence_unanchored",
            "private_snapshot_missing",
            "private_connection_lost",
            "account_refresh_required",
            // Recovery reads accountConfig and symbolConfig again, and does
            // not commit if a config update arrived after that read.
            ACCOUNT_MODE_HALT,
            // Latched after too many unconverged cycles; a clean one is the
            // convergence it waited for.
            crate::driver::RECOVERY_NOT_CONVERGING_HALT,
        ];
        if self.clear_shutdown_on_reconcile {
            halts.push(mm_core::engine::SHUTDOWN_HALT);
        }
        if self.clear_clock_halt_on_reconcile {
            halts.push(crate::clock_check::SERVER_CLOCK_HALT);
        }
        halts
    }
    /// Rebuild the retained information state from the exact Core journal
    /// suffix and reactivate it only when that suffix contains no unresolved
    /// causal gap. This is a deterministic recovery path, not a time-based
    /// rewarm and not a reset to the release prior.
    fn reactivate_retained(&self, engine: &mut Engine, now_ns: u64) -> Result<bool> {
        if engine.state().model_fault.is_some() {
            return Ok(false);
        }
        let Some(retained) = engine.state().retained_continuous.clone() else {
            return Ok(false);
        };
        if retained.observation_interrupted {
            return Ok(false);
        }
        let Some(config) = self.model.clone() else {
            return Ok(false);
        };
        let Some(filtered) = retained.filtered_sources.clone() else {
            return Ok(false);
        };
        if engine
            .state()
            .public_sources
            .values()
            .any(|source| source.identified_gap())
        {
            return Ok(false);
        }
        let artifact = engine
            .state()
            .continuous
            .clone()
            .ok_or("retained statistics lack installed artifact")?;
        if artifact.identity()?.0 != retained.artifact_sha256 {
            return Err("retained statistics belong to another artifact".into());
        }
        let base_state_sequence = filtered.core_sequence;
        // This pass must finish before the first receive: otherwise even a
        // later refusal has already treated a missing interval as survival.
        if recovery_history_problem(engine, base_state_sequence, true)?.is_some() {
            if !self.decision_shadow {
                engine.prepare_protective_cancels(Self::cancel_ttl_ns(engine, &config)?, now_ns)?;
            }
            return Ok(false);
        }
        self.reactivate_joint(engine, &retained, &config, now_ns)
    }

    fn reactivate_joint(
        &self,
        engine: &mut Engine,
        retained: &mm_core::engine::RetainedContinuous,
        config: &ModelIngress,
        now_ns: u64,
    ) -> Result<bool> {
        let filtered = retained
            .filtered_sources
            .as_ref()
            .ok_or("joint recovery lacks watermark")?;
        let original = retained
            .joint
            .clone()
            .ok_or("joint recovery lost latent delivery state")?;
        let mut scratch: Option<mm_core::engine::State> = None;
        let base = engine.visit_state_history_after(
            filtered.core_sequence,
            |_, before, event, after| {
                let mut context = after.clone();
                let (posterior, information, time, flow, likelihood, batch_time, resources) = match &scratch {
                    Some(old) => (
                        old.continuous_joint.clone(),
                        old.continuous_state.clone(),
                        old.continuous_time,
                        old.continuous_flow.clone(),
                        old.continuous_likelihood.clone(),
                        old.continuous_batch_time,
                        old.continuous_resources.clone(),
                    ),
                    None => (
                        Some(original.clone()),
                        Some(retained.information.clone()),
                        Some(retained.model_time),
                        retained.active_flow.clone(),
                        retained.likelihood.clone(),
                        retained.batch_time,
                        retained.risk_resources.clone(),
                    ),
                };
                context.continuous_joint = posterior;
                context.continuous_state = information;
                context.continuous_time = time;
                context.continuous_flow = flow;
                context.continuous_likelihood = likelihood;
                context.continuous_batch_time = batch_time;
                context.continuous_resources = resources;
                context.model_unavailable = None;
                context.model_fault = None;
                context.retained_continuous = None;
                match event {
                    Event::EvidenceApplied {
                        frame,
                        joint: Some(input),
                        ..
                    } => {
                        context.apply_joint_evidence(input, frame.receive_ns)?;
                    }
                    Event::EvidenceApplied {
                        frame, joint: None, ..
                    }
                    | Event::EvidenceFrame(frame) => {
                        if !frame.facts.iter().all(|f| {
                            matches!(
                                f,
                                mm_core::input::Fact::PublicObservation(_)
                                    | mm_core::input::Fact::AuthorityObservation(_)
                            )
                        }) {
                            let mut content = observation::content(before, &frame.facts)?;
                            if frame.source.starts_with("private/") {
                                content.kinds = if content.kinds.is_empty() {
                                    frame.source.clone()
                                } else {
                                    format!("{}+{}", frame.source, content.kinds)
                                };
                            }
                            let signature = config.observation_schema.signature(&content);
                            let input = self.joint_frame(before, frame, Some(&signature))?;
                            context.apply_joint_evidence(&input, frame.receive_ns)?;
                        }
                    }
                    Event::JointEvidence {
                        observation,
                        now_ns,
                    } => context.apply_joint_evidence(observation, *now_ns)?,
                    Event::ContinuousDecision { .. } | Event::SafeExit { .. } => {
                        // A recorded reset includes its conditioned measure,
                        // wealth and resources. Reuse the complete result only
                        // from the identical same-release filtering prefix.
                        use mm_core::joint::controller::fingerprint;
                        let recorded_prefix = (
                            &before.continuous_joint,
                            &before.continuous_state,
                            before.continuous_time,
                            &before.continuous_flow,
                            &before.continuous_likelihood,
                            &before.continuous_resources,
                            before.continuous_batch_time,
                        );
                        let rebuilt_prefix = (
                            &context.continuous_joint,
                            &context.continuous_state,
                            context.continuous_time,
                            &context.continuous_flow,
                            &context.continuous_likelihood,
                            &context.continuous_resources,
                            context.continuous_batch_time,
                        );
                        if matches!(event, Event::SafeExit { exit, .. } if exit.disposal.is_none())
                            || fingerprint(&recorded_prefix)? != fingerprint(&rebuilt_prefix)?
                        {
                            return Err(
                                "retained recovery changes the recorded action's filtered measure or resources".into(),
                            );
                        }
                        context.continuous_joint = after.continuous_joint.clone();
                        context.continuous_state = after.continuous_state.clone();
                        context.continuous_time = after.continuous_time;
                        context.continuous_flow = after.continuous_flow.clone();
                        context.continuous_likelihood = after.continuous_likelihood.clone();
                        context.continuous_resources = after.continuous_resources.clone();
                        context.continuous_batch_time = after.continuous_batch_time;
                        if context.continuous_joint.is_none() {
                            return Err("historical action loses joint state".into());
                        }
                    }
                    _ => {}
                }
                scratch = Some(context);
                Ok(())
            },
        )?;
        if mm_core::joint::controller::fingerprint(&base.continuous_joint)?
            != mm_core::joint::controller::fingerprint(&Some(original.clone()))?
        {
            return Err("joint recovery watermark does not name retained posterior".into());
        }
        let mut context = engine.state().clone();
        if let Some(filter) = scratch {
            context.continuous_joint = filter.continuous_joint;
            context.continuous_state = filter.continuous_state;
            context.continuous_time = filter.continuous_time;
            context.continuous_flow = filter.continuous_flow;
            context.continuous_likelihood = filter.continuous_likelihood;
            context.continuous_batch_time = filter.continuous_batch_time;
            context.continuous_resources = filter.continuous_resources;
        } else {
            context.continuous_joint = Some(original);
            context.continuous_state = Some(retained.information.clone());
            context.continuous_time = Some(retained.model_time);
            context.continuous_flow = retained.active_flow.clone();
            context.continuous_likelihood = retained.likelihood.clone();
            context.continuous_batch_time = retained.batch_time;
            context.continuous_resources = retained.risk_resources.clone();
        }
        context.model_unavailable = None;
        context.model_fault = None;
        context.retained_continuous = None;
        if context.continuous_time.is_some_and(|t| {
            context
                .continuous
                .as_ref()
                .is_some_and(|artifact| artifact.model_time(now_ns).is_ok_and(|now| t < now))
        }) {
            let coverage_complete = context.system_health.as_ref().is_some_and(|h| {
                h.book.is_healthy(now_ns)
                    && h.trade.is_healthy(now_ns)
                    && (self.public_shadow() || h.private.is_healthy(now_ns))
            });
            context.apply_joint_evidence(
                &mm_core::input::JointFrame {
                    observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                        receive_ns: now_ns,
                        coverage_complete,
                    },
                    flow_id: context
                        .continuous_flow
                        .clone()
                        .ok_or("recovery flow missing")?,
                    support: config.support.clone(),
                    maximum_market_age_ns: config.maximum_market_age_ns,
                },
                now_ns,
            )?;
        }
        let artifact = context
            .continuous
            .clone()
            .ok_or("recovery artifact absent")?;
        let information = context
            .continuous_state
            .clone()
            .ok_or("recovery information absent")?;
        let resources = artifact
            .model
            .risk_budgets
            .iter()
            .map(|b| information.coordinates[b.axis])
            .collect();
        let current = engine.state();
        engine.apply(Event::ReactivateContinuous {
            artifact_sha256: retained.artifact_sha256.clone(),
            information: Box::new(information),
            joint: context.continuous_joint.map(Box::new),
            model_time: context.continuous_time.ok_or("recovery time absent")?,
            batch_time: context.continuous_batch_time,
            filtered_sources: Box::new(mm_core::engine::FilteredSources {
                core_sequence: current.sequence,
                source_sequences: current.source_sequences.clone(),
                public_sources: current.public_sources.clone(),
            }),
            risk_resources: resources,
            likelihood: context.continuous_likelihood,
            active_flow: context.continuous_flow.ok_or("recovery flow absent")?,
            execution_signature: artifact.execution_signature(current)?,
            now_ns,
        })?;
        Ok(true)
    }

    pub fn recover(
        &self,
        engine: &mut Engine,
        coverage: crate::reconcile::Coverage,
        orders: &[crate::private::Order],
    ) -> Result<mm_core::recovery::Report> {
        let snapshot = crate::reconcile::snapshot(&self.binding, engine.state(), coverage, orders)?;
        let completed_ns = snapshot.completed_ns;
        self.binding.bind_engine(engine)?;
        engine.apply(Event::Reconciliation(Box::new(snapshot)))?;
        let report = engine
            .state()
            .recovery
            .clone()
            .ok_or("recovery report missing")?;
        if report.issues.is_empty() {
            for reason in self.reconcile_clears() {
                if engine.state().halted.contains(reason) {
                    engine.apply(Event::ClearTrip {
                        reason: reason.into(),
                        reconciliation_hash: report.snapshot_hash.clone(),
                    })?;
                }
            }
            self.reactivate_retained(engine, completed_ns)?;
        }
        Ok(report)
    }
    /// Confirm an order from a query begun after the durable attempt. The
    /// query-start time proves causal freshness; the separate receive time is
    /// when the returned evidence actually became available to Core.
    pub fn confirm_order(
        &mut self,
        engine: &mut Engine,
        command_id: u64,
        raw_status: &[u8],
        query_started_ns: u64,
        receive_ns: u64,
    ) -> Result<()> {
        self.binding.check_state(engine.state())?;
        // Reject impossible response timing before applying the receipt. The
        // query start proves freshness relative to the attempted command;
        // receipt arrival must also be causal and monotone relative to Core.
        if receive_ns < query_started_ns || receive_ns < engine.state().clock_ns {
            return Err("order status receipt has backward or impossible time".into());
        }
        self.binding.bind_engine(engine)?;
        // Preserve exact query bytes durably before parsing or deriving any
        // order facts, including responses that cannot resolve the command.
        engine.apply(Event::OrderQueryResponse {
            command_id,
            receive_ns,
            payload: raw_status.to_vec(),
        })?;
        let orders = crate::reconcile::order_status(&self.binding, raw_status)?;
        let mut receipt = None;
        for order in &orders {
            if let Ok(r) = crate::reconcile::receipt(
                &self.binding,
                engine.state(),
                command_id,
                order,
                query_started_ns,
            ) {
                if receipt.is_some() {
                    return Err("ambiguous duplicate order evidence".into());
                }
                receipt = Some(r);
            }
        }
        let receipt = receipt.ok_or("status does not prove command; UNKNOWN retained")?;
        let facts = if receipt.terminal {
            let intent = &engine.state().commands[&command_id];
            let id = match &intent.command.action {
                Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => {
                    key.id
                }
                Action::Reduce { .. } => command_id,
            };
            let managed = engine
                .state()
                .orders
                .get(&id)
                .ok_or("queried order is not managed")?;
            let status: serde_json::Value =
                serde_json::from_slice(raw_status).map_err(|e| e.to_string())?;
            vec![mm_core::input::Fact::OrderTerminal {
                order: mm_core::joint::market::OrderKey {
                    id,
                    generation: managed.generation,
                },
                total: receipt.total,
                filled: receipt.filled,
                status: status["status"]
                    .as_str()
                    .ok_or("terminal query has no status")?
                    .into(),
                receipt: Some(receipt),
            }]
        } else {
            vec![mm_core::input::Fact::Receipt(receipt)]
        };
        let source = "private/order-query";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("order query sequence overflow")
            })?;
        self.apply_frame(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash: crate::hash(raw_status),
                facts,
                delivered: None,
            },
            receive_ns,
            false,
        )?;
        self.refresh_health(engine, receive_ns)?;
        Ok(())
    }
    /// Executes at most one already-authorized core task. Caller refreshes
    /// account/model evidence for returned Reconcile/Refresh/Decide work.
    pub fn step(
        &self,
        engine: &mut Engine,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut impl MonotonicClock,
    ) -> Result<Step> {
        self.binding.bind_engine(engine)?;
        let now = clock.now_ns()?;
        let next_id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let safety_command = engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|id| engine.state().safety_sendable(*id, now));
        let work = if let Some(command_id) = safety_command {
            Work::Submit { command_id }
        } else {
            engine.next_work(now, next_id)?
        };
        match work {
            Work::Submit { command_id } => {
                let mut receipt_observed = false;
                let outcome = crate::execution::dispatch_with_observer(
                    engine,
                    &self.binding,
                    command_id,
                    client,
                    credentials,
                    options,
                    clock,
                    |_| {
                        receipt_observed = true;
                    },
                )?;
                if receipt_observed {
                    Self::suspend_query_model(
                        engine,
                        "order response lacks a durable joint receipt observation",
                    )?;
                }
                Ok(Step::Sent(outcome))
            }
            Work::RenewDeadman => {
                let id = engine
                    .state()
                    .last_service_id
                    .checked_add(1)
                    .ok_or("service id overflow")?;
                crate::service::renew_deadman(
                    engine,
                    &self.binding,
                    id,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                Ok(Step::Progress)
            }
            Work::CancelAllVenue { algo } => {
                let id = engine
                    .state()
                    .last_service_id
                    .checked_add(1)
                    .ok_or("service id overflow")?;
                crate::service::sweep_venue(
                    engine,
                    &self.binding,
                    id,
                    algo,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                Ok(Step::Progress)
            }
            Work::ProtectiveCancel { plan, expires_ns } => {
                engine.apply(Event::Prepare {
                    plan,
                    now_ns: now,
                    expires_ns,
                })?;
                Ok(Step::Progress)
            }
            Work::ExpireUnsent { at_ns } => {
                engine.apply(Event::ExpireUnsent { now_ns: at_ns })?;
                Ok(Step::Progress)
            }
            Work::Withdraw { command_id } => {
                engine.apply(Event::WithdrawUnsent {
                    command_id,
                    now_ns: now,
                })?;
                Ok(Step::Progress)
            }
            Work::Emergency { ref plan, ref exit }
                if !plan.commands.is_empty() || exit.disposal.is_some() => {
                let lifetime = options
                    .maximum_admission_ns
                    .checked_mul(3)
                    .ok_or("emergency lifetime overflow")?;
                engine.apply(Event::SafeExit {
                    exit: exit.clone(),
                    plan: plan.clone(),
                    now_ns: now,
                    expires_ns: now
                        .checked_add(lifetime)
                        .ok_or("emergency deadline overflow")?,
                })?;
                Ok(Step::Progress)
            }
            Work::FinishSession => {
                engine.apply(Event::CompleteSession)?;
                Ok(Step::Progress)
            }
            other => Ok(Step::NeedsEvidence(other)),
        }
    }
}

/// A Binance GTX amendment that would cross cancels the existing order while
/// rejecting the amendment. Correlate that side effect only when the private
/// cancellation exactly describes the pre-amend order and all its executions
/// are already in Core; otherwise leave the command unresolved for recovery.
fn correlated_cancelled_amendment(
    binding: &Binding,
    state: &mm_core::engine::State,
    receive_ns: u64,
    evidence: &private::PrivateEvidence,
) -> Result<Option<(u64, i64, i64)>> {
    let raw = evidence.raw.get("data").unwrap_or(&evidence.raw);
    let update = &raw["o"];
    if raw["e"] != "ORDER_TRADE_UPDATE"
        || update["x"] != "CANCELED"
        || update["X"] != "CANCELED"
        || evidence.orders.len() != 1
    {
        return Ok(None);
    }
    let Some(client_id) = evidence.orders[0].client_id.as_deref() else {
        return Ok(None);
    };
    let Ok(order_id) = binding.order_id(client_id) else {
        return Ok(None);
    };
    let Some(order) = state.orders.get(&order_id) else {
        return Ok(None);
    };
    let observed = &evidence.orders[0];
    if !observed.terminal
        || observed.symbol != binding.contract.identity.instrument
        || observed.side != order.order.side
        || observed.total != order.order.total
        || observed.filled != order.order.filled
    {
        return Ok(None);
    }
    let lot = binding.contract.units().lot;
    let tick = binding.contract.units().tick;
    let mut match_command = None;
    for (&command_id, intent) in &state.commands {
        if !matches!(
            intent.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || intent.request_serial.is_none()
            || receive_ns < intent.created_ns
            || intent
                .attempted_ns
                .is_none_or(|attempted| receive_ns < attempted)
        {
            continue;
        }
        let Action::Amend {
            key,
            new_generation,
            price,
            total_lots,
        } = &intent.command.action
        else {
            continue;
        };
        if key.id != order_id || key.generation != order.generation {
            continue;
        }
        let requested_total = total_lots
            .checked_mul(lot)
            .ok_or("amend cancellation quantity overflow")?;
        let requested_price = price
            .checked_mul(tick)
            .ok_or("amend cancellation price overflow")?;
        let pending_matches = matches!(
            order.order.pending,
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total }
                if new_total == requested_total
        );
        if !pending_matches
            || *new_generation
                != order
                    .generation
                    .checked_add(1)
                    .ok_or("order generation overflow")?
            || intent.previous_price.is_none()
            || observed.price != intent.previous_price
            || (requested_total == order.order.total
                && Some(requested_price) == intent.previous_price)
        {
            continue;
        }
        if match_command.is_some() {
            return Ok(None);
        }
        match_command = Some((command_id, order.order.total, order.order.filled));
    }
    Ok(match_command)
}

#[derive(Debug, Serialize)]
pub enum Step {
    Progress,
    Sent(Outcome),
    NeedsEvidence(Work),
}
