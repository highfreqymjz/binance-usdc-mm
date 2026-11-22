//! Read-only challenger replay at a Trader-issued cut. The response contains
//! model statistics. Account state for installation is supplied by the Trader.
use super::*;
use mm_core::engine::{Refilter, ScoredPosterior};

const RESUME: &str = "score-resume-v1.json.gz";
const RESUME_KEY: &str = "score-resume-key.json";

const SCORE: &str = "score-request.json";
const DONE: &str = "score-response.json";
const POSTERIOR: &str = "score-posterior-v1.json.gz";

#[derive(Clone, Serialize, Deserialize)]
struct ScoreRequest {
    #[serde(default)]
    score_version: u32,
    contract: String,
    artifact: String,
    score_after: u64,
    shadow: bool,
    epoch: u64,
    cut: (u64, [u8; 32]),
}

impl ScoreRequest {
    fn precedes(&self, next: &Self) -> bool {
        self.score_version == next.score_version
            && self.contract == next.contract
            && self.artifact == next.artifact
            && self.shadow == next.shadow
            && self.epoch == next.epoch
            && self.score_after == next.score_after
            && self.cut.0 < next.cut.0
    }
}

pub(in crate::model_lifecycle) fn request(
    directory: &Path,
    trader: &Path,
    contract: &str,
    shadow: bool,
    cut: (u64, [u8; 32]),
    state: State,
    filter: &mut Refilter,
) -> Result<()> {
    let req = ScoreRequest {
        score_version: 1,
        contract: contract.into(),
        artifact: filter.artifact_hash()?,
        score_after: filter.score_after(),
        shadow,
        epoch: state.model_epoch,
        cut,
    };
    let id = mm_core::joint::controller::fingerprint(&req)?;
    publish(&trader.join(SCORE), &req)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(300) {
        if let Some((key, verdict)) = read::<(String, Result<()>)>(&directory.join(DONE))?
            && key == id
        {
            verdict?;
            let posterior: ScoredPosterior =
                evidence_checkpoint::read_state(directory, POSTERIOR, &id)?
                    .ok_or("missing scored posterior")?;
            return filter.accept_scored(posterior, cut.0, state);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("learner score deadline elapsed".into())
}

#[derive(Serialize, Deserialize)]
struct ResumePoint<S> {
    request: ScoreRequest,
    core: S,
    position: Option<mm_core::journal::ReadPosition>,
}

pub(super) struct Scorer {
    job: Option<std::thread::JoinHandle<Result<ReplayState>>>,
    replay: ReplayState,
    answered: Option<String>,
}
#[derive(Default)]
struct ReplayState {
    // Reuse the exact replay state on another catch-up of the same challenger.
    flight: Option<(
        ScoreRequest,
        Refilter,
        State,
        [u8; 32],
        Option<mm_core::journal::ReadPosition>,
    )>,
}
impl Scorer {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }
    pub(super) fn open(directory: &Path) -> Result<Self> {
        Ok(Self {
            answered: read::<(String, Result<()>)>(&directory.join(DONE))?.map(|v| v.0),
            job: None,
            replay: ReplayState::default(),
        })
    }
    pub(super) fn poll(
        &mut self,
        trader: &Path,
        directory: &Path,
        contract: &str,
        config: &ConfigFile,
        state: &Arc<State>,
        prior: Option<&Arc<PriorAnchor>>,
    ) -> Result<()> {
        if let Some(handle) = &self.job {
            if !handle.is_finished() {
                return Ok(());
            }
            let handle = self.job.take().expect("completed score");
            self.replay = handle
                .join()
                .map_err(|_| "learner score thread panicked")??;
        }
        let Some(req) = read::<ScoreRequest>(&trader.join(SCORE))? else {
            return Ok(());
        };
        if req.score_version != 1 || req.contract != contract {
            return Ok(());
        }
        let id = mm_core::joint::controller::fingerprint(&req)?;
        if self.answered.as_ref() == Some(&id) {
            return Ok(());
        }
        let mut replay = std::mem::take(&mut self.replay);
        let directory = directory.to_owned();
        let wal = config.core_wal.clone();
        let maximum_record_bytes = config.maximum_record_bytes;
        let state = Arc::clone(state);
        let prior = prior.cloned();
        let key = id.clone();
        self.job = Some(
            std::thread::Builder::new()
                .name("learner-score".into())
                .spawn(move || {
                    lower_priority();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay.run(
                        &directory,
                        &wal,
                        maximum_record_bytes,
                        &state,
                        prior.as_deref(),
                        &req,
                        &key,
                    ))).unwrap_or_else(|_| Err("learner score thread panicked".into()));
                    if result.is_err() { replay = ReplayState::default(); }
                    publish(&directory.join(DONE), &(&key, result))?;
                    Ok(replay)
                })
                .map_err(|e| e.to_string())?,
        );
        self.answered = Some(id);
        Ok(())
    }
}
impl ReplayState {
    fn resume(
        directory: &Path,
        req: &ScoreRequest,
        filter: &mut Refilter,
    ) -> Result<Option<(State, [u8; 32], Option<mm_core::journal::ReadPosition>)>> {
        let Some(old) = read::<ScoreRequest>(&directory.join(RESUME_KEY))? else {
            return Ok(None);
        };
        if !old.precedes(req) {
            return Ok(None);
        }
        let key = mm_core::joint::controller::fingerprint(&old)?;
        // An interrupted publication can leave the preceding key alongside a
        // newer payload. The original prior remains the recovery source then.
        if read::<(String, Result<()>)>(&directory.join(DONE))? != Some((key.clone(), Ok(()))) {
            return Ok(None);
        }
        let point: ResumePoint<State> = evidence_checkpoint::read_state(directory, RESUME, &key)?
            .ok_or("missing score resume state")?;
        if mm_core::joint::controller::fingerprint(&point.request)? != key
            || point.core.model_epoch != req.epoch
        {
            return Err("score resume identity mismatch".into());
        }
        let posterior = evidence_checkpoint::read_state(directory, POSTERIOR, &key)?
            .ok_or("missing score resume posterior")?;
        filter.accept_scored(posterior, old.cut.0, point.core.clone())?;
        Ok(Some((point.core, old.cut.1, point.position)))
    }
    fn run(
        &mut self,
        directory: &Path,
        wal: &Path,
        maximum_record_bytes: usize,
        state: &State,
        prior: Option<&PriorAnchor>,
        req: &ScoreRequest,
        id: &str,
    ) -> Result<()> {
        let previous = self
            .flight
            .take()
            .filter(|(previous, ..)| previous.precedes(req));
        let (filter, core, position) = if let Some((_, mut f, core, hash, mut pos)) = previous {
            let after = (f.last_sequence(), hash);
            let (core, actual) = Engine::inspect_history_after_position(
                wal,
                maximum_record_bytes,
                core,
                after,
                req.cut.0,
                &mut pos,
                |s, _, b, e, a| f.visit(s, b, e, a),
            )?;
            if actual != req.cut.1 {
                return Err("challenger catch-up WAL hash mismatch".into());
            }
            (f, core, pos)
        } else {
            let build = read::<Answer>(&directory.join(RESPONSE))?
                .ok_or("challenger release unavailable")?
                .outcome?;
            if build.artifact_hash != req.artifact {
                return Err("score request names another challenger".into());
            }
            let dataset = build.dataset_sha256.clone();
            let release = load_candidate(directory, build, &dataset, req.shadow, state)?.release;
            let mut f = Refilter::new(
                release.artifact.clone(),
                release.initial.clone(),
                release.initial_flow.clone(),
                release.support.clone(),
                release.maximum_market_age_ns,
                req.score_after,
            )?;
            let mut position = None;
            let core =
                if let Ok(Some((core, hash, bookmark))) = Self::resume(directory, req, &mut f) {
                    position = bookmark;
                    let after = (f.last_sequence(), hash);
                    let (core, actual) = Engine::inspect_history_after_position(
                        wal,
                        maximum_record_bytes,
                        core,
                        after,
                        req.cut.0,
                        &mut position,
                        |s, _, b, e, a| f.visit(s, b, e, a),
                    )?;
                    if actual != req.cut.1 {
                        return Err("restored challenger WAL hash mismatch".into());
                    }
                    core
                } else if let Some(prior) = prior.filter(|anchor| anchor.sequence <= req.cut.0) {
                    position = prior.position;
                    f.visit(prior.sequence, &prior.state, &prior.prior, &prior.state)?;
                    let (core, actual) = Engine::inspect_history_after_position(
                        wal,
                        maximum_record_bytes,
                        (*prior.state).clone(),
                        (prior.sequence, prior.hash),
                        req.cut.0,
                        &mut position,
                        |s, _, b, e, a| f.visit(s, b, e, a),
                    )?;
                    if actual != req.cut.1 {
                        return Err("original prior did not reach requested chain".into());
                    }
                    core
                } else {
                    Engine::inspect_history_through_position(
                        wal,
                        maximum_record_bytes,
                        req.cut.0,
                        req.cut.1,
                        &mut position,
                        |s, _, b, e, a| f.visit(s, b, e, a),
                    )?
                };
            (f, core, position)
        };
        if core.model_epoch != req.epoch || filter.last_sequence() != req.cut.0 {
            return Err("challenger replay cut or epoch mismatch".into());
        }
        evidence_checkpoint::publish_state(directory, POSTERIOR, id, &filter.scored_posterior()?)?;
        evidence_checkpoint::publish_state(
            directory,
            RESUME,
            id,
            &ResumePoint {
                request: req.clone(),
                core: &core,
                position,
            },
        )?;
        publish(&directory.join(RESUME_KEY), req)?;
        self.flight = Some((req.clone(), filter, core, req.cut.1, position));
        Ok(())
    }
}
