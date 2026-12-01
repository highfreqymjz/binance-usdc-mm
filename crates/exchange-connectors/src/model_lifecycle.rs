//! The Trader's model lifecycle (final design §10, §11): install the model
//! and the control snapshot the independent control Learner publishes,
//! retire a faulted epoch after its obligations settle, re-form the market
//! memory when coverage returns, and report the phase. The Trader evaluates
//! actions against the installed local continuation bound.
pub mod learner;
pub mod public_learner;
mod evidence_checkpoint;
pub(crate) mod resource_pressure;

use crate::{
    Result,
    execution::Binding,
    learning_window::Assembler,
    session::{LearningReceipt, Session},
};
use mm_core::engine::{Engine, Event, State};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreWatermark {
    pub sequence: u64,
    pub chain_hash: String,
}

impl CoreWatermark {
    pub(crate) fn publish(directory: &Path, engine: &Engine) -> Result<Self> {
        let (sequence, chain_hash) = engine.committed_watermark();
        let cut = Self { sequence, chain_hash };
        learner::publish_control(&directory.join("core-committed.json"), &cut, 256)?;
        Ok(cut)
    }

    fn read(config: &crate::daemon::ConfigFile) -> Result<Option<Self>> {
        let cut = learner::read::<Self>(&crate::daemon::state_dir(config).join("core-committed.json"))?;
        if cut.as_ref().is_some_and(|cut| {
            cut.sequence == 0 || mm_core::journal::parse_hex(&cut.chain_hash).is_none()
        }) {
            return Err("invalid committed Core WAL watermark".into());
        }
        Ok(cut)
    }
}

/// Protection while the model cannot decide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRecovery {
    /// Lifetime of cancel intents prepared while the model cannot decide (ns).
    pub cancel_ttl_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// State directory of the independent control Learner for this instance.
    pub learner_directory: PathBuf,
    /// Where installed models and snapshots are copied for audit. Default:
    /// `model/` next to the core WAL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ModelRecovery>,

}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        if !self.learner_directory.is_absolute() {
            return Err("model lifecycle requires an absolute Learner state directory".into());
        }
        if self.recovery.as_ref().is_some_and(|r| r.cancel_ttl_ns == 0) {
            return Err("model recovery cancel lifetime must be positive".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No model installed and no publication yet.
    Bootstrapping,
    /// A model is published or installed; its market memory is warming or
    /// no control snapshot binds it yet.
    Warming,
    /// Market state is covered and current local continuation is installed.
    Active,
    /// The installed model cannot decide (coverage lost or a fault latched).
    Degraded,
    /// The epoch was retired; a new publication is awaited.
    Recovering,
}

/// What the operator reads (`model_lifecycle.json`, run log).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub phase: Phase,
    pub epoch: u64,
    pub model_sha256: Option<String>,
    pub control_sha256: Option<String>,
    pub control_published_ns: Option<u64>,
    pub control_valid_until_ns: Option<u64>,
    pub continuation_evidence_sha256: Option<String>,
    pub published_model_sha256: Option<String>,
    pub published_control_sha256: Option<String>,
    pub installs: u64,
    pub control_installs: u64,
    pub last_control_cut_to_install_ns: Option<u64>,
    pub operating_continuation_samples: u64,
    pub applicable_continuation_samples: u64,
    pub retired_epochs: u64,
    pub market_recoveries: u64,
    pub refusal: Option<String>,
    pub bridge_trades: usize,
    pub bridge_oldest_age_ns: Option<u64>,
    pub appended_cuts: usize,
    pub oldest_appended_cut: Option<u64>,
    pub publication_lag_records: Option<u64>,
    pub installation_cut_refusals: u64,
    pub installation_history_refusals: u64,
}

/// One lifecycle transition, for the run log.
pub struct Note {
    pub phase: Phase,
    pub detail: String,
    pub model_sha256: Option<String>,
}

pub struct Lifecycle {
    policy: Policy,
    directory: PathBuf,
    status: Status,
    writer: StatusWriter,
    contract_sha256: String,
    adapter_binding: String,
    publications: learner::PublicationReader,
    observed_ns: u64,
}

/// `model_lifecycle.json` next to `status.json`, rewritten on change.
/// Counters and ages move on every Trader turn; rewriting the file each
/// turn (about 125 renames a second on Tokyo) contended with the Core WAL
/// fsyncs. A change of phase, epoch or identity is written at once, any
/// other change at most once per `STATUS_INTERVAL`.
struct StatusWriter {
    path: PathBuf,
    last: Option<String>,
    last_key: Option<String>,
    written: Option<std::time::Instant>,
}
const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
impl StatusWriter {
    fn open(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
        Ok(Self {
            path: state_dir.join("model_lifecycle.json"),
            last: None,
            last_key: None,
            written: None,
        })
    }
    fn publish(&mut self, status: &Status) {
        let Ok(text) = serde_json::to_string(status) else {
            return;
        };
        if self.last.as_deref() == Some(text.as_str()) {
            return;
        }
        let key = serde_json::to_string(&(
            &status.phase,
            status.epoch,
            &status.model_sha256,
            &status.control_sha256,
            &status.published_model_sha256,
            &status.published_control_sha256,
            &status.refusal,
        ))
        .ok();
        let due = self.written.is_none_or(|at| at.elapsed() >= STATUS_INTERVAL);
        if key == self.last_key && !due {
            return;
        }
        let tmp = self.path.with_extension("json.partial");
        if std::fs::write(&tmp, &text).is_ok() && std::fs::rename(&tmp, &self.path).is_ok() {
            self.last = Some(text);
            self.last_key = key;
            self.written = Some(std::time::Instant::now());
        }
    }
}

fn sync_directory(directory: &Path) -> Result<()> {
    std::fs::File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("{}: {e}", directory.display()))
}

pub(crate) fn lower_priority() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// One routine background job per WAL directory, across Trader and Learner.
/// Opening the stable directory for each attempt gives independent flock
/// handles and works with the Learner's read-only mount.
pub(crate) fn try_background_work(wal: &Path) -> Result<Option<std::fs::File>> {
    if resource_pressure::routine_work_should_wait() {
        return Ok(None);
    }
    let directory = wal.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let slot = std::fs::File::open(directory)
        .map_err(|error| format!("background work directory {}: {error}", directory.display()))?;
    match slot.try_lock() {
        Ok(()) => Ok(Some(slot)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(format!("background work lock: {error}")),
    }
}

#[cfg(test)]
#[test]
fn background_work_is_exclusive_for_independent_directory_handles() -> Result<()> {
    let directory = std::env::temp_dir().join(format!("mm-background-work-{}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let result = (|| {
        let wal = directory.join("core.wal");
        let held = try_background_work(&wal)?.ok_or("first background lock is busy")?;
        assert!(try_background_work(&wal)?.is_none());
        drop(held);
        assert!(try_background_work(&wal)?.is_some());
        Ok(())
    })();
    let removed = std::fs::remove_dir(&directory).map_err(|error| error.to_string());
    result.and(removed)
}

static LEARNER_DECODED_EVENTS: std::sync::LazyLock<mm_core::engine::DecodedWalEvents> =
    std::sync::LazyLock::new(mm_core::engine::DecodedWalEvents::default);

impl Lifecycle {
    pub fn start(policy: Policy, binding: &Binding, state_dir: &Path) -> Result<Self> {
        policy.validate()?;
        let directory = policy
            .directory
            .clone()
            .unwrap_or_else(|| state_dir.join("model"));
        std::fs::create_dir_all(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        Ok(Self {
            policy,
            directory,
            status: Status {
                phase: Phase::Bootstrapping,
                epoch: 0,
                model_sha256: None,
                control_sha256: None,
                control_published_ns: None,
                control_valid_until_ns: None,
                continuation_evidence_sha256: None,
                published_model_sha256: None,
                published_control_sha256: None,
                installs: 0,
                control_installs: 0,
                last_control_cut_to_install_ns: None,
                operating_continuation_samples: 0,
                applicable_continuation_samples: 0,
                retired_epochs: 0,
                market_recoveries: 0,
                refusal: None,
                bridge_trades: 0,
                bridge_oldest_age_ns: None,
                appended_cuts: 0,
                oldest_appended_cut: None,
                publication_lag_records: None,
                installation_cut_refusals: 0,
                installation_history_refusals: 0,
            },
            writer: StatusWriter::open(state_dir)?,
            contract_sha256: mm_core::joint::controller::fingerprint(&binding.contract)?,
            adapter_binding: binding.adapter_fingerprint()?,
            publications: learner::PublicationReader::default(),
            observed_ns: 0,
        })
    }
    pub fn status(&self) -> &Status {
        &self.status
    }
    pub fn policy(&self) -> &Policy {
        &self.policy
    }
    /// A resumed service: the installed model and snapshot are in the
    /// journaled state; the session reads its cancel policy from here.
    pub fn restore(&mut self, engine: &Engine, session: &mut Session) -> Result<()> {
        let state = engine.state();
        self.status.epoch = state.model_epoch;
        self.status.model_sha256 = state.model.as_ref().map(|m| m.sha256()).transpose()?;
        self.status.control_sha256 = state.control.as_ref().map(|c| c.sha256()).transpose()?;
        session.configure_model(&self.policy);
        Ok(())
    }
    fn phase(&self, state: &State) -> Phase {
        if state.model.is_none() {
            return if self.status.retired_epochs > 0 || state.model_epoch > 0 {
                Phase::Recovering
            } else if self.status.published_model_sha256.is_some() {
                Phase::Warming
            } else {
                Phase::Bootstrapping
            };
        }
        if state.model_fault.is_some() || state.model_unavailable.is_some() {
            return Phase::Degraded;
        }
        let covered = state
            .market
            .as_ref()
            .is_some_and(|market| market.degraded.is_none());
        if covered && Self::memory_readiness(state).is_ok()
            && state.model_cuts_verified() && state.control_cuts_verified()
            && state.applicable_installed_control(state.clock_ns).is_ok()
        {
            Phase::Active
        } else {
            Phase::Warming
        }
    }
    fn memory_readiness(state: &State) -> Result<()> {
        let model = state.model.as_ref().ok_or("no installed model")?;
        model.market.memory_error_at(state.model_since_ns, state.clock_ns)?;
        Ok(())
    }
    /// Whether the installed epoch needs retirement before learning can resume.
    fn unrecoverable(state: &State) -> Option<String> {
        state.model.as_ref()?;
        if let Some(reason) = &state.model_fault {
            return Some(format!("model fault: {reason}"));
        }
        // A resumed transport can establish a new history origin only after
        // retiring the posterior that spans its hole. Reconstruction states
        // remain gaps until the snapshot and its native bridge complete.
        let reason = state.model_unavailable.as_ref()?;
        let mut resumed = false;
        for source in state.public_sources.values() {
            let rebasable = source.can_rebase_origin();
            resumed |= rebasable;
            if source.identified_gap() && !rebasable {
                return None;
            }
        }
        resumed.then(|| format!("market history resumed after an outage: {reason}"))
    }
    /// Coverage is back after an outage: the book is healthy, the mark is
    /// fresh, no public source has an identified gap.
    fn coverage_returned(state: &State, now_ns: u64, maximum_market_age_ns: u64) -> bool {
        state.model_unavailable.is_some()
            && state.model_fault.is_none()
            && state.book.invalid.is_none()
            && state
                .system_health
                .as_ref()
                .is_none_or(|health| health.book.is_healthy(now_ns))
            && !state.public_sources.values().any(mm_core::input::PublicCursor::identified_gap)
            && state.official_mark.as_ref().is_some_and(|mark| {
                mark.receive_ns <= now_ns && now_ns - mark.receive_ns <= maximum_market_age_ns
            })
            && state.book.receive_ns <= now_ns
            && now_ns - state.book.receive_ns <= maximum_market_age_ns
    }
    /// One turn of the lifecycle on the single writer, at a quiet point of
    /// the loop. Every state change is a journaled Core event; a refused one
    /// leaves the kernel as it was and is reported.
    pub fn tick(&mut self, engine: &mut Engine, session: &mut Session, now_ns: u64) -> Result<Vec<Note>> {
        let mut notes = Vec::new();
        let now_ns = now_ns.max(engine.state().clock_ns);
        // An irrecoverable posterior ends the epoch once obligations settle.
        if let Some(reason) = Self::unrecoverable(engine.state()) {
            match engine
                .state()
                .check_model_retirement(now_ns)
                .and_then(|_| engine.retire_model(&reason, now_ns))
            {
                Ok(_) => {
                    session.clear_model();
                    self.status.retired_epochs += 1;
                    self.status.model_sha256 = None;
                    self.status.control_sha256 = None;
                    notes.push(Note {
                        phase: Phase::Recovering,
                        detail: format!("model epoch retired: {reason}"),
                        model_sha256: None,
                    });
                }
                Err(refused) => {
                    self.status.refusal = Some(format!("{reason}; epoch retirement refused: {refused}"));
                }
            }
        }
        // Coverage returned: re-form the memory from rest.
        if let Some(model) = engine.state().model.clone()
            && Self::coverage_returned(engine.state(), now_ns, model.support.maximum_market_age_ns)
        {
            match engine.recover_market(now_ns) {
                Ok(_) => {
                    self.status.market_recoveries += 1;
                    notes.push(Note {
                        phase: Phase::Warming,
                        detail: "market coverage returned: memory re-formed from rest".into(),
                        model_sha256: Some(model.sha256()?),
                    });
                }
                Err(refused) => self.status.refusal = Some(format!("market recovery refused: {refused}")),
            }
        }
        if engine.state().model.is_none()
            && engine.state().public_sources.values().any(mm_core::input::PublicCursor::can_rebase_origin)
        {
            engine.apply(Event::PublicHistoryOrigin { now_ns })?;
        }
        // The Learner's publication.
        match self.publications.read(&self.policy.learner_directory) {
            Ok(Some(publication)) => {
                self.status.published_model_sha256 = Some(publication.model_sha256.clone());
                self.status.published_control_sha256 = publication.snapshot_sha256.clone();
                self.consume(engine, session, &publication, now_ns, &mut notes)?;
            }
            Ok(None) => {}
            Err(reason) => self.status.refusal = Some(format!("learner publication unreadable: {reason}")),
        }
        self.finish(engine.state(), &mut notes);
        if now_ns.saturating_sub(self.observed_ns) >= 1_000_000_000 {
            self.observed_ns = now_ns;
            let state = engine.state();
            let mandate = &state.config.mandate;
            if mandate.operating.is_some()
                && state.operating_opening.as_ref().is_some_and(|opening| opening.completed_ns <= now_ns)
                && mandate.expires_ns.is_some_and(|end| now_ns < end)
            {
                self.status.operating_continuation_samples = self.status.operating_continuation_samples.saturating_add(1);
                if self.status.phase == Phase::Active
                    && state.applicable_installed_control(now_ns).is_ok()
                {
                    self.status.applicable_continuation_samples = self.status.applicable_continuation_samples.saturating_add(1);
                }
            }
            let bridge = &state.public_trade_bridge;
            self.status.bridge_trades = bridge.trades.len();
            self.status.bridge_oldest_age_ns = bridge.trades.front()
                .map(|(_, trade)| now_ns.saturating_sub(trade.receive_ns));
            (self.status.appended_cuts, self.status.oldest_appended_cut) = engine.installation_cut_coverage();
        }
        Ok(notes)
    }
    fn consume(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        publication: &learner::Publication,
        now_ns: u64,
        notes: &mut Vec<Note>,
    ) -> Result<()> {
        let learner::Publication {
            model,
            model_sha256,
            snapshot,
            snapshot_sha256,
            adapter_binding,
        } = publication;
        if adapter_binding != &self.adapter_binding {
            self.status.refusal = Some("published model belongs to another deployment or environment".into());
            return Ok(());
        }
        if model.contract_sha256 != self.contract_sha256 {
            self.status.refusal = Some("published model belongs to another contract".into());
            return Ok(());
        }
        if Some(model.expires_ns) != engine.state().config.mandate.expires_ns {
            self.status.refusal = Some("published model binds another authorization end".into());
            return Ok(());
        }
        self.status.publication_lag_records = engine.committed_watermark().0
            .checked_sub(model.built_through.sequence);
        let installed = engine.state().market.as_ref().map(|market| market.model_sha256.clone());
        // A Maker intent is certified against the installed model until it is
        // sent. Switching while one is in flight revokes it (Tokyo SOLUSDC: a
        // switch about every 5 s). Switch once it has its receipt.
        if installed.is_some() && engine.state().maker_write_in_flight() {
            self.status.refusal = Some("model switch waits for an in-flight Maker write".into());
            return Ok(());
        }
        match installed {
            None => {
                if engine.state().model_fault.is_some() {
                    return Ok(());
                }
                let Some(bound) = model.market.memory_initialization_bound.as_ref() else {
                    self.status.refusal = Some("market installation awaits initialization evidence".into());
                    return Ok(());
                };
                let through = model.market.memory_initialization.as_ref()
                    .map_or(&bound.through, |initialization| &initialization.through);
                self.status.publication_lag_records = engine.committed_watermark().0.checked_sub(through.sequence);
                // The live Core head has moved on since the Learner read its
                // cut. The publication is bound to this chain at that cut, and
                // the kernel replays the public trades applied since.
                let Some(memory_cut) = mm_core::journal::parse_hex(&through.chain_sha256)
                    .and_then(|hash| engine.state_sequence_at(through.sequence, &hash))
                else {
                    self.status.installation_cut_refusals = self.status.installation_cut_refusals.saturating_add(1);
                    self.status.refusal = Some("market installation awaits evidence at a Core cut of this run".into());
                    return Ok(());
                };
                if !engine.state().public_trade_bridge.covers(memory_cut) {
                    self.status.installation_history_refusals = self.status.installation_history_refusals.saturating_add(1);
                    self.status.refusal = Some("market installation awaits evidence after the public history origin".into());
                    return Ok(());
                }
                match engine.install_model(model.clone(), now_ns, Some(memory_cut)) {
                    Ok(_) => {
                        session.configure_model(&self.policy);
                        self.status.installs += 1;
                        self.status.model_sha256 = Some(model_sha256.clone());
                        self.status.refusal = None;
                        self.write_copy(engine.state(), notes,
                            format!("model-{:06}-{model_sha256}.json", engine.state().model_epoch),
                            model, learner::MAX_PUBLICATION_BYTES);
                        notes.push(Note {
                            phase: Phase::Warming,
                            detail: format!(
                                "model epoch {} installed from the Learner publication",
                                engine.state().model_epoch
                            ),
                            model_sha256: Some(model_sha256.clone()),
                        });
                    }
                    Err(reason) => {
                        self.status.refusal = Some(format!("model installation refused: {reason}"));
                        return Ok(());
                    }
                }
            }
            Some(current) if &current != model_sha256 || !engine.state().model_cuts_verified() => {
                let installed = engine.state().model.as_deref().ok_or("market state lacks its installed model")?;
                if !model.covers_model_evidence(installed) {
                    self.status.refusal = Some("published model has stale evidence".into());
                    return Ok(());
                }
                let same_basis = model.market.shares_memory_basis(&installed.market);
                if same_basis {
                    let installed_control = engine.state().applicable_installed_control(now_ns).ok();
                    let published_snapshot = snapshot.as_ref().filter(|snapshot| {
                        snapshot.active_model_sha256() == model_sha256.as_str()
                            && engine.state().check_control_publication_order(snapshot, now_ns).is_ok()
                    });
                    if published_snapshot.is_none()
                        && engine.state().model_cuts_verified()
                        && engine.state().control_cuts_verified()
                        && installed_control.is_some()
                    {
                        self.status.refusal = Some(
                            "new model awaits a matching applicable control snapshot; retaining the current bundle".into(),
                        );
                        return Ok(());
                    }
                    let control = if let Some(snapshot) = published_snapshot {
                        let sha = snapshot_sha256.clone().ok_or("published snapshot lacks an identity")?;
                        Some((snapshot.clone(), sha))
                    } else if &current == model_sha256 && let Some(snapshot) = installed_control {
                        Some((snapshot.clone(), snapshot.sha256()?))
                    } else {
                        None
                    };
                    match engine.switch_model(model.clone(), control.as_ref().map(|(snapshot, _)| snapshot.clone()), now_ns) {
                        Ok(_) => {
                            self.status.installs += 1;
                            self.status.control_installs += u64::from(control.is_some());
                            if let Some((snapshot, _)) = &control {
                                self.status.last_control_cut_to_install_ns = now_ns.checked_sub(snapshot.active_published_at_ns());
                            }
                            self.status.model_sha256 = Some(model_sha256.clone());
                            self.status.control_sha256 = control.as_ref().map(|(_, sha)| sha.clone());
                            self.status.refusal = None;
                            self.write_copy(engine.state(), notes,
                                format!("model-{:06}-{model_sha256}.json", engine.state().model_epoch),
                                model, learner::MAX_PUBLICATION_BYTES);
                            if let Some((snapshot, sha)) = control {
                                self.write_copy(engine.state(), notes, format!("control-{sha}.json"),
                                    &snapshot, learner::MAX_CONTROL_BYTES);
                            }
                            notes.push(Note {
                                phase: self.phase(engine.state()),
                                detail: "model switched on the current market memory basis".into(),
                                model_sha256: Some(model_sha256.clone()),
                            });
                        }
                        Err(reason) => {
                            self.status.refusal = Some(format!("compatible model switch refused: {reason}"));
                        }
                    }
                    return Ok(());
                }
                if engine.state().check_model_retirement(now_ns).is_ok()
                    && engine.state().active_orders().len() == 0
                    && engine.state().pending_commands().count() == 0
                {
                    match engine.retire_model_for_replacement(model, now_ns) {
                        Ok(_) => {
                            session.clear_model();
                            self.status.retired_epochs += 1;
                            self.status.model_sha256 = None;
                            self.status.control_sha256 = None;
                            notes.push(Note {
                                phase: Phase::Recovering,
                                detail: "model epoch retired for a newer publication".into(),
                                model_sha256: Some(current),
                            });
                        }
                        Err(refused) => {
                            self.status.refusal = Some(format!("model replacement deferred: {refused}"));
                        }
                    }
                } else {
                    self.status.refusal = Some("new market memory basis awaits settled execution and account reconciliation".into());
                }
                return Ok(());
            }
            Some(_) => {
                if snapshot.is_none() && let Some(installed) = engine.state().control.as_ref() {
                    let installed_bundle_is_valid = engine.state().model_cuts_verified()
                        && engine.state().control_cuts_verified()
                        && engine.state().applicable_installed_control(now_ns).is_ok();
                    if installed_bundle_is_valid {
                        self.status.refusal = Some(
                            "publication has no replacement control snapshot; retaining the current bundle".into(),
                        );
                        return Ok(());
                    }
                    let snapshot_sha256 = installed.sha256()?;
                    match engine.apply(Event::WithdrawControl { snapshot_sha256, now_ns }) {
                        Ok(_) => {
                            self.status.control_sha256 = None;
                            self.status.refusal = Some("learner withdrew operating control".into());
                            notes.push(Note {
                                phase: self.phase(engine.state()),
                                detail: "withdrawal of the control snapshot committed".into(),
                                model_sha256: Some(model_sha256.clone()),
                            });
                        }
                        Err(reason) => self.status.refusal = Some(format!("control withdrawal refused: {reason}")),
                    }
                    return Ok(());
                }
            }
        }
        // The control snapshot of the installed model.
        if let Some(snapshot) = snapshot {
            let sha = snapshot_sha256.as_ref().ok_or("published snapshot lacks an identity")?;
            if snapshot.active_model_sha256() != model_sha256.as_str()
                || (engine.state().control_cuts_verified() && self.status.control_sha256.as_ref() == Some(sha))
            {
                return Ok(());
            }
            if !snapshot.covers(now_ns) || snapshot.review_expired(now_ns) {
                self.status.refusal = Some("published control snapshot is outside its validity".into());
                return Ok(());
            }
            match engine.install_control(snapshot.clone(), now_ns) {
                Ok(_) => {
                    self.status.control_installs += 1;
                    self.status.last_control_cut_to_install_ns = now_ns.checked_sub(snapshot.active_published_at_ns());
                    self.status.control_sha256 = Some(sha.clone());
                    self.status.refusal = None;
                    self.write_copy(engine.state(), notes, format!("control-{sha}.json"),
                        snapshot, learner::MAX_CONTROL_BYTES);
                    notes.push(Note {
                        phase: self.phase(engine.state()),
                        detail: format!("control snapshot {sha} installed"),
                        model_sha256: Some(model_sha256.clone()),
                    });
                }
                Err(reason) => {
                    self.status.refusal = Some(format!("control snapshot refused: {reason}"));
                }
            }
        }
        Ok(())
    }
    fn write_copy(&self, state: &State, notes: &mut Vec<Note>, name: String,
        value: &impl serde::Serialize, maximum_bytes: u64,
    ) {
        // Core already committed the complete payload. An auxiliary copy
        // failure is observable without interrupting the committed epoch.
        if let Err(reason) = learner::publish_control(&self.directory.join(&name), value, maximum_bytes) {
            notes.push(Note {
                phase: self.phase(state),
                detail: format!("copy {name} failed: {reason}"),
                model_sha256: self.status.model_sha256.clone(),
            });
        }
    }
    fn finish(&mut self, state: &State, notes: &mut Vec<Note>) {
        let phase = self.phase(state);
        if phase != self.status.phase {
            notes.push(Note {
                phase,
                detail: format!("{:?} -> {:?}", self.status.phase, phase),
                model_sha256: self.status.model_sha256.clone(),
            });
            self.status.phase = phase;
        }
        self.status.epoch = state.model_epoch;
        if let Some(control) = &state.control {
            self.status.control_published_ns = Some(control.active_published_at_ns());
            self.status.control_valid_until_ns = Some(control.active_valid_until_ns());
            self.status.continuation_evidence_sha256 = (control.covers(state.clock_ns) && !control.review_expired(state.clock_ns))
                .then(|| control.active_continuation().evidence_sha256.clone());
        } else {
            self.status.control_published_ns = None;
            self.status.control_valid_until_ns = None;
            self.status.continuation_evidence_sha256 = None;
        }
        if phase == Phase::Active {
            self.status.refusal = None;
        } else if phase == Phase::Warming && state.model.is_some()
            && let Err(reason) = Self::memory_readiness(state)
        {
            self.status.refusal = Some(reason);
        }
    }
    pub fn publish_status(&mut self) {
        self.writer.publish(&self.status);
    }
    /// Recovery checkpoints and WAL install events contain the complete model
    /// and control payloads. Learners consume those events, never these JSON
    /// copies. Once a checkpoint is verified, only current copies are needed
    /// here. Retained WAL/checkpoints keep their own historical audit payloads.
    pub(crate) fn reclaim_copies(&self, state: &State) -> Result<u64> {
        let model = state.model.as_ref().map(|model| {
            model.sha256().map(|hash| format!("model-{:06}-{hash}.json", state.model_epoch))
        }).transpose()?;
        let control = state.control.as_ref().map(|control| control.sha256()).transpose()?;
        reclaim_copies(&self.directory, model.as_deref(), control.as_deref())
    }
}

fn reclaim_copies(directory: &Path, model_file: Option<&str>, control: Option<&str>) -> Result<u64> {
    let mut removed = 0;
    for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if !entry.file_type().map_err(|error| error.to_string())?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else { continue };
        let identity = if let Some(rest) = stem.strip_prefix("model-") {
            rest.split_once('-').filter(|(epoch, _)| {
                !epoch.is_empty() && epoch.bytes().all(|byte| byte.is_ascii_digit())
            }).map(|(_, hash)| (hash, name.to_str() == model_file))
        } else {
            stem.strip_prefix("control-").map(|hash| (hash, control == Some(hash)))
        };
        let Some((hash, keep)) = identity else { continue };
        if mm_core::journal::parse_hex(hash).is_some() && !keep {
            std::fs::remove_file(entry.path()).map_err(|error| error.to_string())?;
            removed += 1;
        }
    }
    if removed > 0 {
        sync_directory(directory)?;
    }
    Ok(removed)
}

#[cfg(test)]
#[test]
fn copy_retention_keeps_current_and_ignores_unrecognized_entries() -> Result<()> {
    let directory = std::env::temp_dir().join(format!("mm-model-copies-{}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let result = (|| {
        let current = "11".repeat(32);
        let previous = "22".repeat(32);
        let current_model = format!("model-000002-{current}.json");
        let current_control = format!("control-{current}.json");
        let ignored = [
            "model-1-invalid.json".to_owned(),
            format!("model-1-{previous}.json.tmp"),
            format!("model--{previous}.json"),
            format!("model-x-{previous}.json"),
            "publication.json".to_owned(),
        ];
        for name in ignored.iter().chain([&current_model, &current_control]) {
            std::fs::write(directory.join(name), b"audit copy").map_err(|error| error.to_string())?;
        }
        for name in [
            format!("model-000001-{previous}.json"), format!("control-{previous}.json"),
            format!("model-000001-{current}.json"),
        ] {
            std::fs::write(directory.join(name), b"old copy").map_err(|error| error.to_string())?;
        }
        let subdirectory = directory.join(format!("model-3-{previous}.json"));
        std::fs::create_dir(&subdirectory).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        let link = {
            let path = directory.join(format!("model-4-{previous}.json"));
            std::os::unix::fs::symlink(&current_model, &path).map_err(|error| error.to_string())?;
            path
        };
        assert_eq!(reclaim_copies(&directory, Some(&current_model), Some(&current))?, 3);
        assert_eq!(reclaim_copies(&directory, Some(&current_model), Some(&current))?, 0);
        for name in &ignored {
            assert!(directory.join(name).exists());
        }
        assert!(subdirectory.is_dir());
        #[cfg(unix)]
        assert!(link.is_symlink());
        assert_eq!(reclaim_copies(&directory, None, None)?, 2);
        Ok(())
    })();
    let removed = std::fs::remove_dir_all(&directory).map_err(|error| error.to_string());
    result.and(removed)
}
