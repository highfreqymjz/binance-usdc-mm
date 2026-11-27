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
struct FitPublicInput {
    contract: String,
    request: String,
    publication: super::public_learner::Committed,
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
    #[serde(default)]
    position: Option<mm_core::journal::ReadPosition>,
    sequence: u64,
    hash: [u8; 32],
    state: Box<State>,
    prior: Event,
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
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
                    position: Some(position),
                    sequence,
                    hash,
                    state: Box::new(after.clone()),
                    prior: event.clone(),
                    requests_ready: Some(replay_request_readiness(after)),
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
    if !meta.is_file() || meta.len() > MAX_CONTROL_BYTES {
        return Err("invalid learner control file".into());
    }
    let mut input = file.take(MAX_CONTROL_BYTES + 1);
    let value = serde_json::from_reader(std::io::BufReader::new(&mut input))
        .map_err(|e| e.to_string())?;
    if input.limit() == 0 {
        return Err("learner control file exceeds bound".into());
    }
    Ok(Some(value))
}
fn publish(path: &Path, data: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.partial");
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(data).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_CONTROL_BYTES {
        return Err("learner control exceeds capacity".into());
    }
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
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

pub(crate) fn archive_limit(config: &ConfigFile) -> Result<u64> {
    // The public market learner reads the same journal: nothing it has not
    // acknowledged is archived, and before its first acknowledgement
    // nothing is.
    let public_limit = if let Some(public) = &config.public_learning {
        let Some((contract, Some((sequence, hash, pos)), floor)) = read::<(
            String,
            Option<Bookmark>,
            Option<u64>,
        )>(&public.directory.join(RETENTION))?
        else {
            return Ok(0);
        };
        if contract != super::public_learner::identity(public, &config.binding)? {
            return Err("different public learner retention contract".into());
        }
        mm_core::journal::Journal::verify_read_position(
            &config.core_wal,
            config.maximum_record_bytes,
            pos,
            (sequence, hash),
        )?;
        // The archive cut is inclusive. Retain the segment containing the
        // earliest evidence cut needed to verify the public candidate.
        floor.map_or(0, |floor| sequence.min(floor.saturating_sub(1)))
    } else {
        u64::MAX
    };
    let Some(policy) = &config.model_lifecycle else {
        return Ok(public_limit);
    };
    let dir = &policy.learner_directory;
    let Some((contract, Some((sequence, hash, pos)), refilter_floor)) =
        read::<(String, Option<Bookmark>, Option<u64>)>(&dir.join(RETENTION))?
    else {
        return Ok(0);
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
    // A score at the prior itself authenticates that retained frame directly.
    let lifecycle_limit =
        refilter_floor.map_or(sequence, |floor| sequence.min(floor.saturating_sub(1)));
    let mut limit = public_limit.min(lifecycle_limit);
    if let Some(input) = read::<FitPublicInput>(&dir.join(FIT_PUBLIC_INPUT))?
        && input.contract == contract
        && read::<Answer>(&dir.join(RESPONSE))?.is_none_or(|answer| answer.request != input.request)
    {
        // This request can resume with the previously selected candidate
        // even if the public learner has committed its replacement.
        limit = limit.min(input.publication.retention_floor()?.saturating_sub(1));
    }
    Ok(limit)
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
    fn restore_missing_prior(&mut self, config: &ConfigFile) -> Result<bool> {
        let Some((sequence, hash, state)) = &self.position else {
            return Ok(false);
        };
        if self.prior.is_some() || state.continuous_since_ns.is_none() {
            return Ok(false);
        }
        let mut prior = None;
        Engine::inspect_history_through_bookmarks(
            &config.core_wal,
            config.maximum_record_bytes,
            *sequence,
            Some(*hash),
            &mut None,
            |sequence, hash, position, _, event, after| {
                PriorAnchor::observe(&mut prior, sequence, hash, position, event, after);
                Ok(())
            },
        )?;
        self.prior = Some(prior.ok_or("active learner checkpoint has no retained observed prior")?);
        Ok(true)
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
    fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("learner.lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("learner state already in use: {e}"))?;
    let contract = identity(policy, &config.binding)?;
    let mut current = LearnerState::restore(directory, &contract)?;
    if policy.upgrade.is_some() {
        match current.restore_missing_prior(config) {
            Ok(true) => current.save(directory, policy, &contract)?,
            Ok(false) => {}
            Err(reason) => eprintln!("learner observed-prior anchor recovery unavailable: {reason}"),
        }
    }
    let mut answered = read::<Answer>(&directory.join(RESPONSE))?.map(|a| a.request);
    let pin_path = directory.join(FIT_PUBLIC_INPUT);
    if let Some(pinned) = read::<FitPublicInput>(&pin_path)?
        && (pinned.contract != contract || answered.as_ref() == Some(&pinned.request))
    {
        clear_control_file(&pin_path)?;
    }
    let mut scorer = scoring::Scorer::open(directory)?;
    let mut economic_value = economic_value::Evaluator::default();
    let mut previous_economic_cut = None;
    let mut fit: Option<(String, std::thread::JoinHandle<Result<BuildOutcome>>)> = None;
    let verified_public_release = Arc::new(std::sync::Mutex::new(None));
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
                    let pinned = match read::<FitPublicInput>(&pin_path)? {
                        Some(pinned) if pinned.request == id && pinned.contract == contract => pinned,
                        _ => {
                            let publication = super::public_learner::Committed::read(public_policy)?;
                            publication.check_request(public_policy, &config.binding, &cut)?;
                            let pinned = FitPublicInput {
                                contract: contract.clone(),
                                request: id.clone(),
                                publication,
                            };
                            publish(&pin_path, &pinned)?;
                            pinned
                        }
                    };
                    let public_market = super::public_learner::ReleaseSource {
                        policy: public_policy.clone(),
                        wal: config.core_wal.clone(),
                        maximum_record_bytes: config.maximum_record_bytes,
                        cut: cut.clone(),
                        published: pinned.publication,
                        verified: Arc::clone(&verified_public_release),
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
