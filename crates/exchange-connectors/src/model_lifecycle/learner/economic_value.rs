//! Economic evaluation at a Trader-published Core cut.
use super::*;
use mm_core::contracts::{self, SupportDomain};
use mm_core::joint::{
    control::Delivered,
    controller::fingerprint,
    qvi::{self, profile::{Stage, StageTime}},
    qvi_runtime::Proposal,
};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};

const REQUEST: &str = "economic-value-request-v2.json";
const RESPONSE: &str = "economic-value-response-v2.json";
const CLIENT_DEADLINE: Duration = Duration::from_secs(5);
const SOLVER_DEADLINE: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub(crate) struct Client {
    trader: std::path::PathBuf,
    learner: std::path::PathBuf,
    contract: String,
    maximum_response_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    contract: String,
    issued_at: std::time::SystemTime,
    pub(super) cut: CoreWatermark,
    model_epoch: u64,
    artifact: String,
    state_sequence: u64,
    delivery: DeliveryScope,
    delivered_sha256: String,
    observation_only: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryScope {
    pub(crate) now_ns: u64,
    pub(crate) support: SupportDomain,
    pub(crate) maximum_market_age_ns: u64,
}

impl DeliveryScope {
    pub(crate) fn delivered(&self, state: &State, time_origin_ns: u64) -> Result<Delivered> {
        contracts::delivered(
            state,
            time_origin_ns,
            self.now_ns,
            &self.support,
            self.maximum_market_age_ns,
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sample {
    pub(crate) proposal: Result<Proposal>,
    pub(crate) elapsed_ns: u64,
    pub(crate) stages: Vec<(Stage, StageTime)>,
}

impl Client {
    pub(crate) fn from_config(config: &ConfigFile) -> Result<Option<Self>> {
        let Some(policy) = config.model_lifecycle.as_ref() else {
            return Ok(None);
        };
        Ok(Some(Self {
            trader: policy.directory.clone()
                .unwrap_or_else(|| crate::daemon::state_dir(config).join("model")),
            learner: policy.learner_directory.clone(),
            contract: identity(policy, &config.binding)?,
            maximum_response_bytes: config.maximum_record_bytes as u64,
        }))
    }

    pub(crate) fn evaluate(
        &self,
        state: &State,
        cut: (u64, [u8; 32]),
        artifact: &str,
        delivery: &DeliveryScope,
        delivered: &Delivered,
        observation_only: bool,
    ) -> Result<Sample> {
        qvi::check_decision_cancellation()?;
        let request = Request {
            contract: self.contract.clone(),
            issued_at: std::time::SystemTime::now(),
            cut: CoreWatermark { sequence: cut.0, chain_hash: mm_core::journal::hex(&cut.1) },
            model_epoch: state.model_epoch,
            artifact: artifact.to_owned(),
            state_sequence: state.sequence,
            delivery: delivery.clone(),
            delivered_sha256: fingerprint(delivered)?,
            observation_only,
        };
        let key = fingerprint(&request)?;
        publish(&self.trader.join(REQUEST), &request)
            .map_err(|reason| transport_deadline("publish request", &reason))?;
        let started = Instant::now();
        let response_path = self.learner.join(RESPONSE);
        let mut ignored_response = None;
        while started.elapsed() < CLIENT_DEADLINE {
            qvi::check_decision_cancellation()?;
            let response = open_control(&response_path, self.maximum_response_bytes)
                .map_err(|reason| transport_deadline("open response", &reason))?;
            if let Some((file, metadata)) = response {
                let identity = (metadata.dev(), metadata.ino());
                if ignored_response.as_ref().is_none_or(|(old, _)| *old != identity) {
                    let (answer_key, sample): (String, Sample) = decode_control(&file, self.maximum_response_bytes)
                        .map_err(|reason| transport_deadline("read response", &reason))?;
                    if answer_key == key {
                        if let Ok(proposal) = &sample.proposal {
                            state.check_economic_proposal(proposal, delivered, observation_only)
                                .map_err(|reason| transport_deadline("verify response", &reason))?;
                        }
                        return Ok(sample);
                    }
                    // Publication replaces the file atomically. Keeping the
                    // old file open prevents the inode from being recycled.
                    ignored_response = Some((identity, file));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(format!("{}: economic Learner did not return the requested cut", qvi::COMPUTE_DEADLINE))
    }
}

#[derive(Default)]
pub(super) struct Evaluator {
    active: Option<ActiveEvaluation>,
    answered: Option<String>,
}

struct ActiveEvaluation {
    job: std::thread::JoinHandle<Result<()>>,
    cancelled: Arc<AtomicBool>,
}

impl Evaluator {
    pub(super) fn request(
        &self,
        trader: &Path,
        contract: &str,
        published: Option<&CoreWatermark>,
    ) -> Option<(String, Request)> {
        let request = match read::<Request>(&trader.join(REQUEST)) {
            Ok(request) => request?,
            Err(reason) => {
                eprintln!("economic valuation request unavailable: {reason}");
                return None;
            }
        };
        if request.contract != contract
            || request.issued_at.elapsed().map_or(true, |age| age >= CLIENT_DEADLINE)
            || request.cut.sequence == 0
            || mm_core::journal::parse_hex(&request.cut.chain_hash).is_none()
            || mm_core::journal::parse_hex(&request.delivered_sha256).is_none()
            || published.is_none_or(|cut| {
                cut.sequence < request.cut.sequence
                    || cut.sequence == request.cut.sequence && cut.chain_hash != request.cut.chain_hash
            })
        {
            return None;
        }
        let key = fingerprint(&request).ok()?;
        (self.answered.as_ref() != Some(&key)).then_some((key, request))
    }

    pub(super) fn poll(
        &mut self,
        config: &ConfigFile,
        directory: &Path,
        request: &Option<(String, Request)>,
        current: &LearnerState,
        previous: Option<&(Bookmark, Arc<State>)>,
    ) {
        if self.active.as_ref().is_some_and(|active| active.job.is_finished()) {
            let active = self.active.take().expect("finished economic Learner evaluation");
            match active.job.join() {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => eprintln!("economic valuation response unavailable: {reason}"),
                Err(_) => eprintln!("economic valuation worker panicked"),
            }
        }
        if let Some(active) = &self.active {
            if request.is_some() {
                active.cancelled.store(true, Ordering::Relaxed);
            }
            return;
        }
        let (Some((key, request)), Some((sequence, hash, state))) =
            (request, current.position.as_ref())
        else {
            return;
        };
        if self.answered.as_ref() == Some(key)
            || *sequence < request.cut.sequence
        {
            return;
        }
        let target = if *sequence == request.cut.sequence {
            Some(((*sequence, *hash, current.wal_position), Arc::clone(state)))
        } else {
            previous
                .filter(|((sequence, _, _), _)| *sequence <= request.cut.sequence)
                .map(|((sequence, hash, offset), state)| {
                    ((*sequence, *hash, Some(*offset)), Arc::clone(state))
                })
        };
        let response = directory.join(RESPONSE);
        let key = key.clone();
        let job_key = key.clone();
        let request = request.clone();
        let wal = config.core_wal.clone();
        let max_record = config.maximum_record_bytes;
        let cancelled = Arc::new(AtomicBool::new(false));
        let job_cancelled = Arc::clone(&cancelled);
        let job = std::thread::Builder::new().name("learner-economic-value".into())
            .spawn(move || {
                lower_priority();
                qvi::profile::reset_stages();
                let started = Instant::now();
                let remaining = CLIENT_DEADLINE
                    .saturating_sub(request.issued_at.elapsed().unwrap_or(CLIENT_DEADLINE));
                let deadline = started + remaining.min(SOLVER_DEADLINE);
                let proposal = qvi::with_decision_cancellation(job_cancelled, || qvi::with_decision_deadline(deadline, || {
                    qvi::check_decision_cancellation()?;
                    let ((sequence, hash, mut offset), mut state) = target.ok_or_else(|| {
                        format!("{}: requested cut predates the retained Learner bookmark",
                            qvi::COMPUTE_DEADLINE)
                    })?;
                    let actual = if sequence < request.cut.sequence {
                        let (advanced, actual) = Engine::inspect_history_after_bookmarks(
                            &wal,
                            max_record,
                            Arc::unwrap_or_clone(state),
                            (sequence, hash),
                            request.cut.sequence,
                            &mut offset,
                            |_, _, _, _, _, _| qvi::check_decision_cancellation(),
                        ).map_err(|reason| transport_deadline("read committed WAL cut", &reason))?;
                        state = Arc::new(advanced);
                        actual
                    } else {
                        hash
                    };
                    if mm_core::journal::hex(&actual) != request.cut.chain_hash {
                        return Err(transport_deadline(
                            "verify replay",
                            "the WAL hash differs from the Trader cut",
                        ));
                    }
                    evaluate(&state, &request)
                }));
                let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
                let sample = Sample {
                    proposal,
                    elapsed_ns,
                    stages: qvi::profile::take_stages(),
                };
                if let Err(reason) = publish_control(&response, &(&job_key, sample), max_record as u64) {
                    publish_control(&response, &(&job_key, Sample {
                        proposal: Err(format!("{}: economic valuation publication failed: {reason}",
                            qvi::COMPUTE_DEADLINE)),
                        elapsed_ns,
                        stages: Vec::new(),
                    }), max_record as u64)?;
                }
                Ok(())
            });
        match job {
            Ok(job) => {
                self.active = Some(ActiveEvaluation { job, cancelled });
                self.answered = Some(key);
            }
            Err(reason) => eprintln!("economic valuation worker unavailable: {reason}"),
        }
    }
}

fn evaluate(state: &State, request: &Request) -> Result<Proposal> {
    let artifact = state.continuous.as_ref().ok_or("economic Learner cut lacks an installed release")?;
    if state.sequence != request.state_sequence
        || state.model_epoch != request.model_epoch
        || artifact.identity()?.0 != request.artifact
    {
        return Err(transport_deadline(
            "verify replay",
            "the model or account state differs from the Trader cut",
        ));
    }
    let delivered = request.delivery.delivered(state, artifact.time_origin_ns)?;
    if fingerprint(&delivered)? != request.delivered_sha256 {
        return Err(transport_deadline(
            "verify delivery",
            "the canonical observation differs from the Trader cut",
        ));
    }
    state.evaluate_continuous(&delivered, request.observation_only)
}

fn transport_deadline(operation: &str, reason: &str) -> String {
    format!("{}: economic Learner could not {operation}: {reason}", qvi::COMPUTE_DEADLINE)
}
