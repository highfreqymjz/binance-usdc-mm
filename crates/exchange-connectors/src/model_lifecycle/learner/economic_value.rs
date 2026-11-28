//! Economic evaluation at a Trader-published Core cut.
use super::*;
use mm_core::contracts::{self, SupportDomain};
use mm_core::joint::{
    control::Delivered,
    controller::fingerprint,
    qvi::{self, profile::{Stage, StageTime}},
    qvi_runtime::Proposal,
};
use std::{
    io::ErrorKind,
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{fs::{FileTypeExt, PermissionsExt}, net::{UnixListener, UnixStream}},
    },
};
use std::sync::atomic::{AtomicBool, Ordering};

const SOCKET: &str = "economic-value-v3.sock";
const REQUEST_BYTES: usize = 64 * 1024;
const IO_WAIT: Duration = Duration::from_millis(100);
const CLIENT_DEADLINE: Duration = Duration::from_secs(5);
const SOLVER_DEADLINE: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub(crate) struct Client {
    socket: PathBuf,
    contract: String,
    maximum_response_bytes: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    contract: String,
    issued_at: std::time::SystemTime,
    cut: CoreWatermark,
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
            socket: policy.learner_directory.join(SOCKET),
            contract: identity(policy, &config.binding)?,
            maximum_response_bytes: config.maximum_record_bytes,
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
        let deadline = Instant::now() + CLIENT_DEADLINE;
        let mut stream = connect(&self.socket)
            .map_err(|reason| transport_deadline("connect", &reason))?;
        let bytes = encode_message(&request, REQUEST_BYTES)
            .map_err(|reason| transport_deadline("encode request", &reason))?;
        write_message(&mut stream, &bytes, deadline)
            .map_err(|reason| transport_deadline("send request", &reason))?;
        let (answer_key, sample): (String, Sample) =
            read_message(&mut stream, self.maximum_response_bytes, deadline, qvi::check_decision_cancellation)
                .map_err(|reason| transport_deadline("receive response", &reason))?;
        if answer_key != key {
            return Err(transport_deadline("verify response", "request identity mismatch"));
        }
        Ok(sample)
    }
}

fn connect(path: &Path) -> Result<UnixStream> {
    let stream: UnixStream = mio::net::UnixStream::connect(path)
        .map_err(|error| error.to_string())?
        .into();
    if !wait_socket(stream.as_raw_fd(), libc::POLLOUT, IO_WAIT)? {
        return Err("economic socket connect deadline elapsed".into());
    }
    if let Some(error) = stream.take_error().map_err(|error| error.to_string())? {
        return Err(error.to_string());
    }
    stream.peer_addr().map_err(|error| error.to_string())?;
    stream.set_nonblocking(false).map_err(|error| error.to_string())?;
    Ok(stream)
}

fn wait_socket(fd: std::os::fd::RawFd, events: libc::c_short, duration: Duration) -> Result<bool> {
    let mut descriptor = libc::pollfd { fd, events, revents: 0 };
    let milliseconds = duration.as_millis().min(i32::MAX as u128) as i32;
    // One initialized descriptor stays live until poll returns.
    let result = unsafe { libc::poll(&mut descriptor, 1, milliseconds) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error.to_string());
        }
    }
    if descriptor.revents & libc::POLLNVAL != 0
        || events == libc::POLLIN && descriptor.revents & (libc::POLLERR | libc::POLLHUP) != 0
    {
        return Err("economic socket unavailable".into());
    }
    Ok(descriptor.revents & events != 0)
}

fn read_message<T: serde::de::DeserializeOwned>(
    stream: &mut UnixStream,
    limit: usize,
    deadline: Instant,
    mut check: impl FnMut() -> Result<()>,
) -> Result<T> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("socket read deadline elapsed".into());
        }
        stream.set_read_timeout(Some(remaining.min(IO_WAIT))).map_err(|e| e.to_string())?;
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if count > limit.saturating_sub(bytes.len()) {
                    return Err("economic socket message exceeds byte bound".into());
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error) if matches!(
                error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
            ) => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    check()?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

fn encode_message(data: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    serde_json::to_writer(evidence_checkpoint::LimitedWriter::new(&mut bytes, limit as u64), data)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn write_message(stream: &mut UnixStream, bytes: &[u8], deadline: Instant) -> Result<()> {
    let deadline = deadline.min(Instant::now() + IO_WAIT);
    let mut remaining_bytes = bytes;
    while !remaining_bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("socket write deadline elapsed".into());
        }
        stream.set_write_timeout(Some(remaining)).map_err(|e| e.to_string())?;
        match stream.write(remaining_bytes) {
            Ok(0) => return Err("economic socket closed during write".into()),
            Ok(written) => remaining_bytes = &remaining_bytes[written..],
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    stream.shutdown(Shutdown::Write).map_err(|e| e.to_string())
}

struct PendingEvaluation {
    key: String,
    request: Request,
    stream: UnixStream,
}

pub(super) struct Evaluator {
    listener: UnixListener,
    pending: Option<PendingEvaluation>,
    active: Option<ActiveEvaluation>,
}

struct ActiveEvaluation {
    job: std::thread::JoinHandle<Result<()>>,
    cancelled: Arc<AtomicBool>,
}

impl Evaluator {
    pub(super) fn bind(directory: &Path) -> Result<Self> {
        // The lifecycle worker lock is held throughout the listener's lifetime.
        let path = directory.join(SOCKET);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path).map_err(|e| e.to_string())?,
            Ok(_) => return Err("economic socket path contains a non-socket entry".into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        let listener = UnixListener::bind(&path).map_err(|e| format!("economic socket bind: {e}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self { listener, pending: None, active: None })
    }

    pub(super) fn wait(&self, duration: Duration) -> Result<()> {
        wait_socket(self.listener.as_raw_fd(), libc::POLLIN, duration).map(|_| ())
    }

    pub(super) fn receive(&mut self, contract: &str) -> Result<()> {
        match self.listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                match read_message::<Request>(&mut stream, REQUEST_BYTES, Instant::now() + IO_WAIT, || Ok(())) {
                    Ok(request) if request.contract == contract
                        && request.issued_at.elapsed().is_ok_and(|age| age < CLIENT_DEADLINE)
                        && request.cut.sequence != 0
                        && mm_core::journal::parse_hex(&request.cut.chain_hash).is_some()
                        && mm_core::journal::parse_hex(&request.delivered_sha256).is_some() =>
                    {
                        self.pending = Some(PendingEvaluation { key: fingerprint(&request)?, request, stream });
                        if let Some(active) = &self.active {
                            active.cancelled.store(true, Ordering::Relaxed);
                        }
                    }
                    Ok(_) => {}
                    Err(reason) => eprintln!("economic valuation request unavailable: {reason}"),
                }
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.to_string()),
        }
        if self.pending.as_ref().is_some_and(|pending| {
            pending.request.issued_at.elapsed().map_or(true, |age| age >= CLIENT_DEADLINE)
        }) {
            self.pending = None;
        }
        Ok(())
    }

    pub(super) fn eligible_cut(&mut self, published: Option<&CoreWatermark>) -> Option<CoreWatermark> {
        let cut = &self.pending.as_ref()?.request.cut;
        let published = published?;
        if published.sequence < cut.sequence {
            return None;
        }
        if published.sequence == cut.sequence && published.chain_hash != cut.chain_hash {
            self.pending = None;
            return None;
        }
        Some(cut.clone())
    }

    pub(super) fn poll(
        &mut self,
        config: &ConfigFile,
        eligible: bool,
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
        if !eligible {
            return;
        }
        if self.active.is_some() {
            return;
        }
        let (Some(pending), Some((sequence, hash, state))) =
            (&self.pending, current.position.as_ref())
        else {
            return;
        };
        if *sequence < pending.request.cut.sequence {
            return;
        }
        let PendingEvaluation { key, request, mut stream } = self.pending.take().expect("ready economic request");
        let target = if *sequence == request.cut.sequence {
            Some(((*sequence, *hash, current.wal_position), Arc::clone(state)))
        } else {
            previous
                .filter(|((sequence, _, _), _)| *sequence <= request.cut.sequence)
                .map(|((sequence, hash, offset), state)| {
                    ((*sequence, *hash, Some(*offset)), Arc::clone(state))
                })
        };
        let wal = config.core_wal.clone();
        let max_record = config.maximum_record_bytes;
        let cancelled = Arc::new(AtomicBool::new(false));
        let job_cancelled = Arc::clone(&cancelled);
        let response_key = key.clone();
        let mut failure_stream = match stream.try_clone() {
            Ok(stream) => stream,
            Err(reason) => {
                let sample = Sample {
                    proposal: Err(transport_deadline("start valuation worker", &reason.to_string())),
                    elapsed_ns: 0,
                    stages: Vec::new(),
                };
                if let Ok(response) = encode_message(&(&response_key, sample), max_record) {
                    if let Err(write_error) = write_message(
                        &mut stream,
                        &response,
                        Instant::now() + IO_WAIT,
                    ) {
                        eprintln!("economic valuation worker failure response unavailable: {write_error}");
                    }
                } else {
                    eprintln!("economic valuation worker could not clone its response stream: {reason}");
                }
                return;
            }
        };
        let job = std::thread::Builder::new().name("learner-economic-value".into())
            .spawn(move || {
                lower_priority();
                qvi::profile::reset_stages();
                let started = Instant::now();
                let remaining = CLIENT_DEADLINE
                    .saturating_sub(request.issued_at.elapsed().unwrap_or(CLIENT_DEADLINE));
                let response_deadline = started + remaining;
                let solve_deadline = started + remaining.saturating_sub(IO_WAIT).min(SOLVER_DEADLINE);
                let proposal = qvi::with_decision_cancellation(job_cancelled, || qvi::with_decision_deadline(solve_deadline, || {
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
                let response = encode_message(&(&key, sample), max_record).or_else(|reason| {
                    encode_message(&(&key, Sample {
                        proposal: Err(transport_deadline("encode response", &reason)),
                        elapsed_ns,
                        stages: Vec::new(),
                    }), max_record)
                })?;
                write_message(&mut failure_stream, &response, response_deadline)?;
                Ok(())
            });
        match job {
            Ok(job) => {
                drop(stream);
                self.active = Some(ActiveEvaluation { job, cancelled });
            }
            Err(reason) => {
                let sample = Sample {
                    proposal: Err(transport_deadline("start valuation worker", &reason.to_string())),
                    elapsed_ns: 0,
                    stages: Vec::new(),
                };
                if let Ok(response) = encode_message(&(&response_key, sample), max_record) {
                    if let Err(write_error) = write_message(
                        &mut stream,
                        &response,
                        Instant::now() + IO_WAIT,
                    ) {
                        eprintln!("economic valuation worker failure response unavailable: {write_error}");
                    }
                } else {
                    eprintln!("economic valuation worker unavailable: {reason}");
                }
            }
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

pub(crate) fn transport_deadline(operation: &str, reason: &str) -> String {
    format!("{}: economic Learner could not {operation}: {reason}", qvi::COMPUTE_DEADLINE)
}
