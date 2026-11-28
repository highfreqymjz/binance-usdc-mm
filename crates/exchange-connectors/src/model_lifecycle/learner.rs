//! Trader publishes an exact WAL cut. The learner reconstructs the observations
//! at that cut, builds the candidate and returns its identity. Only the Trader
//! verifies admission and installs the resulting release.
pub(super) mod scoring;
pub(crate) mod economic_value;
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_store::{CoreWatermark, PendingIndex},
};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

const REQUEST: &str = "learner-request.json";
const RESPONSE: &str = "learner-response.json";
const FIT_PUBLIC_INPUT: &str = "learner-fit-public-input.json";
const PROGRESS: &str = "learner-progress.json";
const SNAPSHOT: &str = "window-v3.json.gz";
const MAX_CONTROL_BYTES: u64 = 1 << 20;

#[derive(Serialize, Deserialize)]
struct Request {
    #[serde(default)]
    release_schema: u32,
    contract: String,
    cut: CoreWatermark,
    epoch: u64,
    upgrade: bool,
    shadow: bool,
}
#[derive(Serialize, Deserialize)]
struct Answer {
    request: String,
    outcome: std::result::Result<BuildOutcome, String>,
}
#[derive(Serialize, Deserialize)]
struct FitPublicInput<C = super::public_learner::MarketCandidate> {
    contract: String,
    request: String,
    publication: super::public_learner::Committed<C>,
    #[serde(default)]
    request_bookmark: Option<(u64, mm_core::journal::ReadPosition)>,
}

#[derive(Default, Serialize, Deserialize)]
struct LearnerState {
    position: Option<(u64, [u8; 32], Arc<State>)>,
    /// Request budget readiness of the state at `position`: a state does
    /// not read it back from its own encoding, and a replay continued from
    /// one without it refuses the next exclusive-window record (seen on
    /// the first real restart of the public learner, 2026-11-23). Absent in
    /// snapshots written before this field.
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared_cut: Option<(u64, [u8; 32])>,
    #[serde(default)]
    wal_position: Option<mm_core::journal::ReadPosition>,
    #[serde(default)]
    prior: Option<Arc<PriorAnchor>>,
    collection: Collection,
    #[serde(default)]
    own_progress: crate::action_evidence::ExportProgress,
}

#[derive(Serialize, Deserialize)]
struct PriorAnchor {
    position: mm_core::journal::ReadPosition,
    sequence: u64,
    hash: [u8; 32],
    state: Box<State>,
    prior: Event,
    requests_ready: [bool; 2],
}

impl PriorAnchor {
    fn observe(
        anchor: &mut Option<Arc<Self>>,
        sequence: u64,
        hash: [u8; 32],
        position: mm_core::journal::ReadPosition,
        event: &Event,
        after: &State,
    ) {
        match event {
            Event::ObservedPrior { .. } => {
                *anchor = Some(Arc::new(Self {
                    position,
                    sequence,
                    hash,
                    state: Box::new(after.clone()),
                    prior: event.clone(),
                    requests_ready: replay_request_readiness(after),
                }));
            }
            _ if after.continuous_since_ns.is_none() => *anchor = None,
            _ => {}
        }
    }
}

pub(super) fn replay_request_readiness(state: &State) -> [bool; 2] {
    [state.requests.budget.ready, state.config.requests.budget.ready]
}

pub(super) fn restore_replay_request_readiness(state: &mut State, [live, configured]: [bool; 2]) {
    state.requests.budget.ready = live;
    Arc::make_mut(&mut state.config).requests.budget.ready = configured;
}

pub(super) fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    open_control(path, MAX_CONTROL_BYTES)?
        .map(|(file, _)| decode_control(&file, MAX_CONTROL_BYTES))
        .transpose()
}

fn open_control(path: &Path, maximum_bytes: u64) -> Result<Option<(fs::File, fs::Metadata)>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > maximum_bytes {
        return Err("invalid learner control file".into());
    }
    Ok(Some((file, meta)))
}

fn decode_control<T: serde::de::DeserializeOwned>(file: &fs::File, maximum_bytes: u64) -> Result<T> {
    let mut input = file.take(maximum_bytes.saturating_add(1));
    let value = serde_json::from_reader(std::io::BufReader::new(&mut input))
        .map_err(|e| e.to_string())?;
    if input.limit() == 0 {
        return Err("learner control file exceeds bound".into());
    }
    Ok(value)
}
fn publish(path: &Path, data: &impl Serialize) -> Result<()> {
    publish_control(path, data, MAX_CONTROL_BYTES)
}

fn publish_control(path: &Path, data: &impl Serialize, maximum_bytes: u64) -> Result<()> {
    let tmp = path.with_extension("json.partial");
    let file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer(super::evidence_checkpoint::LimitedWriter::new(&mut writer, maximum_bytes), data)
        .map_err(|e| e.to_string())?;
    writer.flush()
        .and_then(|_| writer.get_ref().sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(tmp, path).map_err(|e| e.to_string())?;
    sync_directory(path.parent().ok_or("learner control directory missing")?)
}
fn clear_control_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_directory(path.parent().ok_or("learner fit input directory missing")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

type Bookmark = (u64, [u8; 32], mm_core::journal::ReadPosition);
const RETENTION: &str = "retention-v2.json";

pub(super) fn acknowledge(
    directory: &Path,
    contract: &str,
    bookmark: Option<Bookmark>,
    refilter_floor: Option<u64>,
) -> Result<()> {
    publish(
        &directory.join(RETENTION),
        &(contract, bookmark, refilter_floor),
    )
}

#[derive(Default)]
pub(crate) struct ArchiveWatermarks {
    pub public_learner: Option<u64>,
    pub lifecycle_learner: Option<u64>,
    pub pending_release: Option<u64>,
}

impl ArchiveWatermarks {
    pub(crate) fn limit(&self) -> u64 {
        [self.public_learner, self.lifecycle_learner, self.pending_release]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(u64::MAX)
    }
}

fn release_retention_lock(directory: &Path) -> Result<std::fs::File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("release-retention.lock"))
        .map_err(|error| format!("public release retention lock: {error}"))
}

/// Hold through the archive operation so a new pin cannot acquire a dependency
/// on a segment after the archive watermarks have been read.
pub(crate) fn try_lock_archive(config: &ConfigFile) -> Result<Option<std::fs::File>> {
    let Some(policy) = &config.model_lifecycle else {
        return Ok(None);
    };
    let lock = release_retention_lock(&policy.learner_directory)?;
    lock.try_lock()
        .map_err(|error| format!("public release retention lock: {error}"))?;
    Ok(Some(lock))
}

pub(crate) fn archive_watermarks(config: &ConfigFile) -> Result<ArchiveWatermarks> {
    let mut watermarks = ArchiveWatermarks::default();
    if let Some(public) = &config.public_learning {
        watermarks.public_learner = Some(0);
        if let Some((contract, Some((sequence, hash, pos)), floor)) =
            read::<(String, Option<Bookmark>, Option<u64>)>(&public.directory.join(RETENTION))?
        {
            if contract != super::public_learner::identity(public, &config.binding)? {
                return Err("different public learner retention contract".into());
            }
            mm_core::journal::Journal::verify_read_position(
                &config.core_wal,
                config.maximum_record_bytes,
                pos,
                (sequence, hash),
            )?;
            // The cut is inclusive. Keep the segment containing the first
            // frame still needed by public checkpoint recovery.
            watermarks.public_learner =
                Some(floor.map_or(0, |floor| sequence.min(floor.saturating_sub(1))));
        }
    }
    let Some(policy) = &config.model_lifecycle else {
        return Ok(watermarks);
    };
    let dir = &policy.learner_directory;
    watermarks.lifecycle_learner = Some(0);
    let Some((contract, Some((sequence, hash, pos)), refilter_floor)) =
        read::<(String, Option<Bookmark>, Option<u64>)>(&dir.join(RETENTION))?
    else {
        return Ok(watermarks);
    };
    if contract != identity(policy, &config.binding)? {
        return Err("different learner retention contract".into());
    }
    mm_core::journal::Journal::verify_read_position(
        &config.core_wal,
        config.maximum_record_bytes,
        pos,
        (sequence, hash),
    )?;
    // Retain both the checkpoint frame and any earlier scoring prior.
    watermarks.lifecycle_learner = Some(sequence.min(refilter_floor.unwrap_or(sequence)).saturating_sub(1));
    if let Some(input) = read::<FitPublicInput<serde::de::IgnoredAny>>(
        &dir.join(FIT_PUBLIC_INPUT),
    )?
        && input.contract == contract
    {
        // The worker clears the pin after its answer is durable, including
        // on startup if it stopped between those steps.
        let request_sequence = input.request_bookmark.map(|(sequence, _)| sequence);
        watermarks.pending_release = Some(input.publication.retention_floor(request_sequence)?.saturating_sub(1));
    }
    Ok(watermarks)
}
pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    mm_core::joint::controller::fingerprint(&("wal-learner-v1", policy, binding))
}
pub(super) fn progress(directory: &Path, contract: &str) -> Result<Option<Progress>> {
    let Some((id, data)) = read::<(String, Progress)>(&directory.join(PROGRESS))? else {
        return Ok(None);
    };
    if id != contract {
        return Err("learner progress contract mismatch".into());
    }
    Ok(Some(data))
}
#[allow(clippy::too_many_arguments)]
pub(super) fn request(
    policy: &Policy,
    binding: &Binding,
    directory: &Path,
    trader: &Path,
    state: &State,
    cut: (u64, [u8; 32]),
    upgrade: bool,
    shadow: bool,
) -> Result<Candidate> {
    let req = Request {
        release_schema: mm_core::contracts::RELEASE_SCHEMA_VERSION,
        contract: identity(policy, binding)?,
        epoch: state.model_epoch,
        upgrade,
        shadow,
        cut: CoreWatermark {
            sequence: cut.0,
            chain_hash: mm_core::journal::hex(&cut.1),
        },
    };
    let id = mm_core::joint::controller::fingerprint(&req)?;
    publish(&trader.join(REQUEST), &req)?;
    let start = Instant::now();
    loop {
        if let Some(answer) = read::<Answer>(&directory.join(RESPONSE))?
            && answer.request == id
        {
            let outcome = answer.outcome?;
            let digest = outcome.dataset_sha256.clone();
            let mut candidate = load_candidate(directory, outcome, &digest, shadow, state)?;
            if candidate.release.program.contract.as_ref() != Some(&binding.contract)
                || candidate.release.artifact.expires_ns != policy.expires_ns()?
                || Some(candidate.release.artifact.time_origin_ns)
                    != policy
                        .mandate
                        .get("time_origin_ns")
                        .and_then(serde_json::Value::as_u64)
            {
                return Err("learner candidate changed contract or mandate clock".into());
            }
            if upgrade
                && let Some(current) = &state.continuous
                && candidate.release.artifact.approved_exit_policy_identity()?
                    != current.approved_exit_policy_identity()?
            {
                return Err("learner candidate changed the approved disposal policy".into());
            }
            // Promote only a Trader-owned copy of the fully checked content.
            candidate.staged = stage_release(trader, &candidate.release)?;
            return Ok(candidate);
        }
        if start.elapsed() >= Duration::from_secs(policy.builder_seconds.unwrap_or(300)) {
            return Err("learner candidate deadline elapsed".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
impl LearnerState {
    fn restore(directory: &Path, contract: &str) -> Result<Self> {
        let mut current = Self::default();
        if let Some(saved) = evidence_checkpoint::read_state(directory, SNAPSHOT, contract)? {
            current = saved;
        }
        if let Some(cut) = current.shared_cut.take() {
            if current.position.is_some() {
                return Err("ambiguous learner checkpoint position".into());
            }
            let state = current
                .own_progress
                .state_at(cut)
                .cloned()
                .ok_or("shared learner cut mismatch")?;
            current.position = Some((cut.0, cut.1, state));
        }
        if let (Some((_, _, state)), Some(readiness)) =
            (&mut current.position, current.requests_ready)
        {
            restore_replay_request_readiness(Arc::make_mut(state), readiness);
        }
        Ok(current)
    }
    fn save(&mut self, directory: &Path, policy: &Policy, contract: &str) -> Result<()> {
        self.requests_ready = self
            .position
            .as_ref()
            .map(|(_, _, state)| replay_request_readiness(state));
        // Encode the shared replay state once. Restore the in-memory pointer even
        // when publication fails, before advancing the retention watermark.
        self.shared_cut = self.position.as_ref().and_then(|(seq, hash, state)| {
            let cut = (*seq, *hash);
            self.own_progress
                .state_at(cut)
                .filter(|other| Arc::ptr_eq(state, other))
                .map(|_| cut)
        });
        let shared = self.shared_cut.and_then(|_| self.position.take());
        let saved = evidence_checkpoint::publish_state(directory, SNAPSHOT, contract, self);
        if let Some(position) = shared {
            self.position = Some(position);
        }
        self.shared_cut = None;
        saved?;
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        let bookmark = if policy.own_orders.is_some() {
            bookmark
                .zip(self.own_progress.bookmark())
                .map(|(a, b)| if a.0 < b.0 { a } else { b })
        } else {
            bookmark
        };
        let floor = self.prior.as_ref().map(|prior| prior.sequence);
        acknowledge(directory, contract, bookmark, floor)
    }
    fn advance(&mut self, config: &ConfigFile, policy: &Policy, cut: &CoreWatermark) -> Result<()> {
        let hash =
            mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid learner WAL hash")?;
        let schema = policy.schema()?;
        let position = self.position.take();
        let joint_maturity = policy.own_orders.as_ref().filter(|own| {
            let expected = position
                .as_ref()
                .map(|(sequence, hash, _)| (*sequence, *hash, own.maturity_ns));
            self.own_progress.cut() == expected
        });
        let mut prior = self.prior.clone();
        let mut visit = |sequence, chain_hash, position, before: &State, event: &Event, after: &State| {
            if policy.upgrade.is_some() {
                PriorAnchor::observe(&mut prior, sequence, chain_hash, position, event, after);
            }
            if let Event::EvidenceApplied {
                frame, applied_ns, ..
            } = event
                && let Some(batch) = TappedBatch::from_history(
                    &schema,
                    before,
                    frame,
                    *applied_ns,
                    after,
                    (sequence, chain_hash),
                )?
            {
                self.collection
                    .consume(policy, &config.binding, &batch, None);
            }
            Ok(())
        };
        let state = if let Some(own) = joint_maturity {
            drop(position);
            crate::action_evidence::advance_from_bookmarks(
                &config.core_wal,
                config.maximum_record_bytes,
                cut.sequence,
                hash,
                own.maturity_ns,
                own.command_capacity(),
                &mut self.own_progress,
                &mut visit,
            )?;
            self.wal_position = self.own_progress.bookmark().map(|(_, _, offset)| offset);
            self.own_progress
                .state_at((cut.sequence, hash))
                .cloned()
                .ok_or("missing shared evidence state")?
        } else if let Some((sequence, previous, state)) = position {
            if sequence > cut.sequence {
                return Err("learner has already passed requested cut".into());
            }
            let (state, actual) = Engine::inspect_history_after_bookmarks(
                &config.core_wal,
                config.maximum_record_bytes,
                Arc::unwrap_or_clone(state),
                (sequence, previous),
                cut.sequence,
                &mut self.wal_position,
                &mut visit,
            )?;
            if actual != hash {
                return Err("learner WAL chain diverged".into());
            }
            Arc::new(state)
        } else {
            Arc::new(Engine::inspect_history_through_bookmarks(
                &config.core_wal,
                config.maximum_record_bytes,
                cut.sequence,
                Some(hash),
                &mut self.wal_position,
                &mut visit,
            )?)
        };
        config.binding.check_state(&state)?;
        self.position = Some((cut.sequence, hash, state));
        self.prior = prior;
        Ok(())
    }
}

pub(super) fn migrate_pinned_public_input(
    config: &ConfigFile,
    public_policy: &super::public_learner::PublicLearning,
) -> Result<()> {
    let Some(policy) = &config.model_lifecycle else {
        return Ok(());
    };
    let directory = &policy.learner_directory;
    let _worker_lock = super::public_learner::lock_checkpoint(directory)?;
    let retention_lock = release_retention_lock(directory)?;
    retention_lock.lock().map_err(|error| error.to_string())?;
    let path = directory.join(FIT_PUBLIC_INPUT);
    let Some(mut pinned) = read::<FitPublicInput>(&path)? else {
        return Ok(());
    };
    let contract = identity(policy, &config.binding)?;
    if pinned.contract != contract
        || read::<Answer>(&directory.join(RESPONSE))?.is_some_and(|answer| answer.request == pinned.request)
        || pinned.publication.has_anchor() && pinned.request_bookmark.is_some()
    {
        return Ok(());
    }
    let trader = policy.directory.clone()
        .unwrap_or_else(|| crate::daemon::state_dir(config).join("model"));
    let Some(request) = read::<Request>(&trader.join(REQUEST))? else {
        return Ok(());
    };
    if request.contract != contract
        || request.release_schema != mm_core::contracts::RELEASE_SCHEMA_VERSION
        || mm_core::joint::controller::fingerprint(&request)? != pinned.request
    {
        return Ok(());
    }
    let saved = match pinned.request_bookmark {
        Some((sequence, position)) if sequence == request.cut.sequence => Some(position),
        Some(_) => return Err("pinned public release bookmark has a different sequence".into()),
        None => None,
    };
    let position = pinned.publication.migrate_release_anchor(config, public_policy, &request.cut, saved)?;
    pinned.request_bookmark = Some((request.cut.sequence, position));
    publish(&path, &pinned)
}

pub fn serve(config: &ConfigFile, poll: Duration) -> Result<()> {
    config.validate()?;
    let policy = config
        .model_lifecycle
        .as_ref()
        .ok_or("missing learner policy")?;
    let directory = &policy.learner_directory;
    let trader = policy
        .directory
        .clone()
        .unwrap_or_else(|| crate::daemon::state_dir(config).join("model"));
    if directory == &trader || poll.is_zero() {
        return Err("invalid learner directory or polling interval".into());
    }
    let _lock = super::public_learner::lock_checkpoint(directory)?;
    let contract = identity(policy, &config.binding)?;
    let mut current = LearnerState::restore(directory, &contract)?;
    let mut answered = read::<Answer>(&directory.join(RESPONSE))?.map(|a| a.request);
    let pin_path = directory.join(FIT_PUBLIC_INPUT);
    if let Some(pinned) = read::<FitPublicInput>(&pin_path)? {
        if pinned.contract != contract || answered.as_ref() == Some(&pinned.request) {
            clear_control_file(&pin_path)?;
        } else if (!pinned.publication.has_anchor() || pinned.request_bookmark.is_none())
            && let Some(request) = read::<Request>(&trader.join(REQUEST))?
            && request.contract == contract
            && request.release_schema == mm_core::contracts::RELEASE_SCHEMA_VERSION
            && mm_core::joint::controller::fingerprint(&request)? == pinned.request
        {
            return Err("pinned public release requires migrate-public-checkpoint before startup".into());
        }
    }
    let mut scorer = scoring::Scorer::open(directory)?;
    let mut economic_value = economic_value::Evaluator::default();
    let mut previous_economic_cut = None;
    let mut fit: Option<(String, std::thread::JoinHandle<Result<BuildOutcome>>)> = None;
    let mut saved_at = Instant::now();
    let index = crate::daemon::state_dir(config).join("learning");
    loop {
        if fit.as_ref().is_some_and(|(_, handle)| handle.is_finished()) {
            let (id, handle) = fit.take().expect("finished fit");
            let outcome = handle
                .join()
                .unwrap_or_else(|_| Err("learner fit panicked".into()));
            publish(
                &directory.join(RESPONSE),
                &Answer {
                    request: id.clone(),
                    outcome,
                },
            )?;
            answered = Some(id);
            clear_control_file(&pin_path)?;
            current.save(directory, policy, &contract)?;
            saved_at = Instant::now();
        }
        let request = read::<Request>(&trader.join(REQUEST))?.filter(|r| {
            r.contract == contract && r.release_schema == mm_core::contracts::RELEASE_SCHEMA_VERSION
        });
        let request = request
            .map(|r| mm_core::joint::controller::fingerprint(&r).map(|id| (id, r)))
            .transpose()?
            .filter(|(id, _)| fit.is_none() && !scorer.busy() && Some(id) != answered.as_ref());
        let published = PendingIndex::published_cut(&index)?;
        let economic_request = economic_value.request(&trader, &contract, published.as_ref());
        if economic_request.as_ref().is_some_and(|(_, request)| {
            current.position.as_ref().is_some_and(|p| p.0 >= request.cut.sequence)
        }) {
            economic_value.poll(config, directory, &economic_request, &current, previous_economic_cut.as_ref());
        }
        // Pin the earlier requested cut before passing it. A valuation
        // already behind the cursor can use the retained snapshot and does
        // not need to defer a release build.
        let economic_target = economic_request
            .as_ref()
            .map(|(_, request)| &request.cut)
            .filter(|cut| current.position.as_ref().is_none_or(|p| p.0 < cut.sequence));
        let build_target = request.as_ref().map(|(_, request)| &request.cut);
        let target = build_target
            .into_iter()
            .chain(economic_target)
            .min_by_key(|cut| cut.sequence)
            .cloned()
            .or(published);
        let request = request.filter(|(_, request)| {
            target.as_ref().is_some_and(|cut| cut.sequence == request.cut.sequence
                && cut.chain_hash == request.cut.chain_hash)
        });
        if let Some(cut) = target {
            if let Some((sequence, hash, _)) = &current.position
                && *sequence == cut.sequence
                && mm_core::journal::hex(hash) != cut.chain_hash
            {
                return Err(
                    "learner checkpoint and target disagree at the same WAL sequence".into(),
                );
            }
            let newer = current.position.as_ref().is_none_or(|p| p.0 < cut.sequence);
            if newer {
                previous_economic_cut = current.position.as_ref().zip(current.wal_position)
                    .map(|((sequence, hash, state), offset)| ((*sequence, *hash, offset), Arc::clone(state)));
                current.advance(config, policy, &cut)?;
            }
            if let Some((id, req)) = request {
                let launched = (|| {
                    // The public watermark can overtake a request in transit. Replay
                    // a separate snapshot through its exact cut, preserving live warmup.
                    let historical = current
                        .position
                        .as_ref()
                        .is_some_and(|p| p.0 > cut.sequence);
                    let mut previous;
                    let input = if historical {
                        previous = LearnerState::restore(directory, &contract)?;
                        if previous
                            .position
                            .as_ref()
                            .is_some_and(|p| p.0 > cut.sequence)
                        {
                            return Err("fit cut predates the retained learner checkpoint".into());
                        }
                        if previous
                            .position
                            .as_ref()
                            .is_none_or(|p| p.0 < cut.sequence)
                        {
                            previous.advance(config, policy, &cut)?;
                        }
                        &mut previous
                    } else {
                        &mut current
                    };
                    let (sequence, hash, state) =
                        input.position.clone().ok_or("learner WAL unavailable")?;
                    if sequence != cut.sequence
                        || mm_core::journal::hex(&hash) != cut.chain_hash
                        || state.model_epoch != req.epoch
                    {
                        return Err(
                            "learner cannot fit the requested historical cut or model epoch".into(),
                        );
                    }
                    let public_policy = config.public_learning.as_ref()
                        .ok_or("model lifecycle requires a public Learner")?;
                    // Save the lifecycle cut before consuming any build inputs.
                    if !historical {
                        input.save(directory, policy, &contract)?;
                    }
                    let retention_lock = release_retention_lock(directory)?;
                    retention_lock.lock().map_err(|error| error.to_string())?;
                    let pinned = match read::<FitPublicInput>(&pin_path)? {
                        Some(pinned) if pinned.request == id && pinned.contract == contract => pinned,
                        _ => {
                            let publication = super::public_learner::Committed::read(public_policy)?;
                            publication.check_request(public_policy, &config.binding, &cut)?;
                            if !publication.has_anchor() {
                                return Err("awaiting a public publication with a committed WAL anchor".into());
                            }
                            let pinned = FitPublicInput {
                                contract: contract.clone(),
                                request: id.clone(),
                                publication,
                                request_bookmark: Some((cut.sequence, input.wal_position
                                    .ok_or("learner release cut lacks a WAL bookmark")?)),
                            };
                            publish(&pin_path, &pinned)?;
                            pinned
                        }
                    };
                    drop(retention_lock);
                    let request_position = match pinned.request_bookmark {
                        Some((sequence, position)) if sequence == cut.sequence => position,
                        Some(_) => return Err("pinned public release bookmark has a different sequence".into()),
                        None => return Err("pinned public release requires migrate-public-checkpoint".into()),
                    };
                    let public_market = super::public_learner::ReleaseSource {
                        policy: public_policy.clone(),
                        wal: config.core_wal.clone(),
                        maximum_record_bytes: config.maximum_record_bytes,
                        cut: cut.clone(),
                        published: pinned.publication,
                        request_position,
                    };
                    input.collection.window.rotate(
                        "fit_cut",
                        policy.window_wire_bytes,
                        policy.window_wire_bytes.saturating_mul(2),
                        policy.receipt_capacity().saturating_mul(2),
                    )?;
                    let own = own_evidence_at(
                        policy,
                        &config.core_wal,
                        config.maximum_record_bytes,
                        (sequence, hash),
                        &mut input.own_progress,
                    )?;
                    let generations = input.collection.window.closed.clone();
                    let (policy, binding, directory) =
                        (policy.clone(), config.binding.clone(), directory.clone());
                    std::thread::Builder::new()
                        .name("learner-fit".into())
                        .spawn(move || {
                            lower_priority();
                            let c = fit_frozen_window(
                                &policy,
                                &binding,
                                &state,
                                generations,
                                own,
                                public_market,
                                req.shadow,
                                &directory,
                            )?;
                            Ok(BuildOutcome {
                                staged: c.staged,
                                artifact_hash: c.release.artifact_hash.clone(),
                                calibration_version: c.calibration_version,
                                dataset_sha256: c.dataset_sha256,
                                stages: c.stages,
                            })
                        })
                        .map_err(|e| e.to_string())
                })();
                match launched {
                    Ok(handle) => fit = Some((id, handle)),
                    Err(reason) => {
                        publish(
                            &directory.join(RESPONSE),
                            &Answer {
                                request: id.clone(),
                                outcome: Err(reason),
                            },
                        )?;
                        answered = Some(id);
                        clear_control_file(&pin_path)?;
                    }
                }
                saved_at = Instant::now();
            } else if fit.is_none() && newer && saved_at.elapsed() >= poll {
                current.save(directory, policy, &contract)?;
                saved_at = Instant::now();
            }
            if newer {
                let c = &current.collection;
                let info = Progress {
                    collected: c.collected,
                    records: c.window.records(),
                    wire_bytes: c.window.wire_bytes(),
                    breaks: c.window.breaks(),
                    refusal: c.refusal.clone(),
                    aggressor_events: c.window.aggressor_events(),
                };
                publish(&directory.join(PROGRESS), &(&contract, info))?;
            }
        }
        economic_value.poll(config, directory, &economic_request, &current, previous_economic_cut.as_ref());
        if fit.is_none() && let Some((_, _, state)) = &current.position {
            scorer.poll(
                &trader,
                directory,
                &contract,
                config,
                state,
                current.prior.as_ref(),
            )?;
        }
        std::thread::sleep(poll.min(Duration::from_millis(50)));
    }
}
