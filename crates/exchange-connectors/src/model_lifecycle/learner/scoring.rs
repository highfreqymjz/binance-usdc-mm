//! Read-only challenger replay at a Trader-issued cut. The response contains
//! model statistics. Account state for installation is supplied by the Trader.
use super::*;
use mm_core::engine::{Refilter, ScoredPosterior};

const SCORE: &str = "score-request.json";
const DONE: &str = "score-response.json";
const POSTERIOR: &str = "score-posterior-v1.json.gz";

#[derive(Serialize, Deserialize)]
struct ScoreRequest {
    contract: String,
    artifact: String,
    score_after: u64,
    shadow: bool,
    epoch: u64,
    cut: (u64, [u8; 32]),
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

pub(super) struct Scorer {
    answered: Option<String>,
    // Reuse the exact replay state on another catch-up of the same challenger.
    flight: Option<(
        String,
        u64,
        Refilter,
        State,
        [u8; 32],
        Option<mm_core::journal::ReadPosition>,
    )>,
}
impl Scorer {
    pub(super) fn open(directory: &Path) -> Result<Self> {
        Ok(Self {
            answered: read::<(String, Result<()>)>(&directory.join(DONE))?.map(|v| v.0),
            flight: None,
        })
    }
    pub(super) fn poll(
        &mut self,
        trader: &Path,
        directory: &Path,
        contract: &str,
        config: &ConfigFile,
        state: &State,
        prior: Option<&PriorAnchor>,
    ) -> Result<()> {
        let Some(req) = read::<ScoreRequest>(&trader.join(SCORE))? else {
            return Ok(());
        };
        if req.contract != contract {
            return Ok(());
        }
        let id = mm_core::joint::controller::fingerprint(&req)?;
        if self.answered.as_ref() == Some(&id) {
            return Ok(());
        }
        let result = self.run(directory, config, state, prior, &req, &id);
        publish(&directory.join(DONE), &(&id, result))?;
        self.answered = Some(id);
        Ok(())
    }
    fn run(
        &mut self,
        directory: &Path,
        config: &ConfigFile,
        state: &State,
        prior: Option<&PriorAnchor>,
        req: &ScoreRequest,
        id: &str,
    ) -> Result<()> {
        let previous = self.flight.take().filter(|(artifact, epoch, f, ..)| {
            artifact == &req.artifact
                && *epoch == req.epoch
                && f.score_after() == req.score_after
                && f.last_sequence() < req.cut.0
        });
        let (filter, core, position) = if let Some((_, _, mut f, core, hash, mut pos)) = previous {
            let after = (f.last_sequence(), hash);
            let (core, actual) = Engine::inspect_history_after_position(
                &config.core_wal,
                config.maximum_record_bytes,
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
            let core = if let Some(prior) = prior.filter(|anchor| anchor.sequence <= req.cut.0) {
                f.visit(prior.sequence, &prior.state, &prior.prior, &prior.state)?;
                let (core, actual) = Engine::inspect_history_after_position(
                    &config.core_wal,
                    config.maximum_record_bytes,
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
                    &config.core_wal,
                    config.maximum_record_bytes,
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
        self.flight = Some((
            req.artifact.clone(),
            req.epoch,
            filter,
            core,
            req.cut.1,
            position,
        ));
        Ok(())
    }
}
