//! Read-only challenger scoring from a durable observation anchor. The
//! response is scoped to the exact Trader-issued cut.
use super::*;
use mm_core::engine::{Refilter, ScoredPosterior};
use mm_core::journal::{Journal, ReadPosition};

const SCORE_VERSION: u32 = 4;
const RESUME: &str = "score-resume-v4.json.gz";
const RESUME_KEY: &str = "score-resume-key.json";

const SCORE: &str = "score-request.json";
const DONE: &str = "score-response.json";
const POSTERIOR: &str = "score-posterior-v4.json.gz";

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
    state: Arc<State>,
    filter: &mut Refilter,
) -> Result<()> {
    let req = ScoreRequest {
        score_version: SCORE_VERSION,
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
            return filter.accept_scored(posterior, cut.0, state.as_ref().clone());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("learner score deadline elapsed".into())
}

#[derive(Serialize, Deserialize)]
struct ResumePoint<S> {
    request: ScoreRequest,
    core: S,
    position: ReadPosition,
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
}

pub(super) struct Scorer {
    job: Option<std::thread::JoinHandle<Result<ReplayState>>>,
    replay: ReplayState,
    answered: Option<String>,
}
#[derive(Default)]
struct ReplayState {
    // Reuse the exact replay state on another catch-up of the same challenger.
    flight: Option<(Refilter, ResumePoint<State>)>,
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
        if req.score_version != SCORE_VERSION || req.contract != contract {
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
    ) -> Result<Option<ResumePoint<State>>> {
        let Some(old) = read::<ScoreRequest>(&directory.join(RESUME_KEY))? else {
            return Ok(None);
        };
        if !old.precedes(req) {
            return Ok(None);
        }
        let key = mm_core::joint::controller::fingerprint(&old)?;
        // Both payloads are durable before the key, and the verdict follows
        // the key. A key without its verdict cannot serve as a resume point.
        if read::<(String, Result<()>)>(&directory.join(DONE))? != Some((key.clone(), Ok(()))) {
            return Ok(None);
        }
        let mut point: ResumePoint<State> = evidence_checkpoint::read_state(directory, RESUME, &key)?
            .ok_or("missing score resume state")?;
        if mm_core::joint::controller::fingerprint(&point.request)? != key
            || point.core.model_epoch != req.epoch
        {
            return Err("score resume identity mismatch".into());
        }
        let Some(readiness) = point.requests_ready else {
            return Ok(None);
        };
        restore_replay_request_readiness(&mut point.core, readiness);
        let posterior = evidence_checkpoint::read_state(directory, POSTERIOR, &key)?
            .ok_or("missing score resume posterior")?;
        filter.accept_scored(posterior, point.request.cut.0, point.core.clone())?;
        Ok(Some(point))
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
        let previous = self.flight.take().filter(|(_, point)| point.request.precedes(req));
        let (mut filter, core, cut, bookmark) = if let Some((filter, point)) = previous {
            (filter, point.core, point.request.cut, point.position)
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
                release.initial_flow.clone(),
                release.support.clone(),
                release.maximum_market_age_ns,
                req.score_after,
            )?;
            let (core, cut, bookmark) = if let Some(point) = Self::resume(directory, req, &mut f)? {
                (point.core, point.request.cut, point.position)
            } else if let Some(prior) = prior.filter(|anchor| anchor.sequence <= req.cut.0) {
                let bookmark = prior.position.ok_or("challenger prior lacks its WAL position")?;
                let mut core = (*prior.state).clone();
                if let Some(readiness) = prior.requests_ready {
                    restore_replay_request_readiness(&mut core, readiness);
                }
                f.visit(prior.sequence, &core, &prior.prior, &core)?;
                (core, (prior.sequence, prior.hash), bookmark)
            } else {
                return Err("challenger requires a durable observed-prior anchor".into());
            };
            (f, core, cut, bookmark)
        };
        // When the prior is already at the requested cut, replay will not
        // read a successor that proves the link to this checkpoint.
        let mut position = Some(if cut.0 == req.cut.0 {
            Journal::reader_after_position(wal, maximum_record_bytes, bookmark, cut)?.position()
        } else {
            bookmark
        });
        let (core, actual) = Engine::inspect_history_after_bookmarks(
            wal,
            maximum_record_bytes,
            core,
            cut,
            req.cut.0,
            &mut position,
            |sequence, _, _, before, event, after| filter.visit(sequence, before, event, after),
        )?;
        if actual != req.cut.1 {
            return Err("challenger replay WAL hash mismatch".into());
        }
        if core.model_epoch != req.epoch || filter.last_sequence() != req.cut.0 {
            return Err("challenger replay cut or epoch mismatch".into());
        }
        let position = position.ok_or("challenger replay lacks its WAL position")?;
        let requests_ready = Some(replay_request_readiness(&core));
        let posterior = filter.scored_posterior()?;
        let resume_key = directory.join(RESUME_KEY);
        clear_control_file(&resume_key)?;
        evidence_checkpoint::publish_state(directory, POSTERIOR, id, &posterior)?;
        evidence_checkpoint::publish_state(
            directory,
            RESUME,
            id,
            &ResumePoint {
                request: req.clone(),
                core: &core,
                position,
                requests_ready,
            },
        )?;
        publish(&resume_key, req)?;
        self.flight = Some((
            filter,
            ResumePoint { request: req.clone(), core, position, requests_ready },
        ));
        Ok(())
    }
}
