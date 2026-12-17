//! Closed observations only. Never restore live orders, market memory,
//! outcome counters, unresolved intervals, permissions or forecast labels.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurements {
    identity: String,
    sequence: u64,
    service: u64,
    clocks: [private_calibration::ClockSketch; 3],
    durations: Vec<(u64, u64)>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    digest: String,
    data: Measurements,
}
fn identity(config: &ConfigFile) -> Result<String> {
    fingerprint(&(
        "execution-observations-v1",
        &config.binding,
        &config.command_key,
        &config.execution_observation_sha256,
    ))
}
fn path(config: &ConfigFile) -> std::path::PathBuf {
    config
        .core_wal
        .with_extension("execution-observations.json")
}
pub(in crate::model_lifecycle) struct Checkpoint {
    clocks: [private_calibration::ClockSketch; 3],
    durations: imbl::OrdMap<u64, u64>,
    sequence: u64,
    service: u64,
    adapter: Option<String>,
}
impl Checkpoint {
    pub(in crate::model_lifecycle) fn save(self, config: &ConfigFile) -> Result<()> {
        if self.adapter.as_deref() != Some(config.binding.adapter_fingerprint()?.as_str()) {
            return Err("execution observation identity mismatch".into());
        }
        let data = Measurements {
            identity: identity(config)?,
            sequence: self.sequence,
            service: self.service,
            clocks: self.clocks,
            durations: self.durations.into_iter().collect(),
        };
        let file = File {
            digest: fingerprint(&data)?,
            data,
        };
        let mut bytes = Vec::new();
        serde_json::to_writer(
            super::super::status_io::LimitedWriter::new(&mut bytes, config.maximum_core_wal_bytes),
            &file,
        )
        .map_err(|e| e.to_string())?;
        publish_bytes(&path(config), &bytes)
    }
}
impl LearnerState {
    pub(in crate::model_lifecycle) fn measurement_counts(&self) -> [u64; 4] {
        let mut counts = self.execution.commands.inputs();
        counts[3] = self.execution.tracked_orders;
        counts
    }
    pub(in crate::model_lifecycle) fn checkpoint(&self, state: &State) -> Checkpoint {
        Checkpoint {
            clocks: self.execution.commands.measured(),
            durations: self.execution.closed_durations.clone(),
            sequence: state.sequence,
            service: state.last_service_id,
            adapter: state.adapter_binding.clone(),
        }
    }
    pub(in crate::model_lifecycle) fn restore_measurements(
        &mut self,
        config: &ConfigFile,
        state: &State,
    ) -> Result<&'static str> {
        let path = path(config);
        if !path.try_exists().map_err(|e| e.to_string())? {
            return match config.execution_observation_sha256.as_deref() {
                Some(digest) => self.load_archive(config, state, digest),
                None => Ok("absent"),
            };
        }
        let raw = crate::daemon::read_bounded_file(
            &path,
            config.maximum_core_wal_bytes,
            "execution observations",
        )?;
        let File { digest, data } = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if fingerprint(&data)? != digest
            || data.identity != identity(config)?
            || data.sequence > state.sequence
            || data.service > state.last_service_id
            || state.adapter_binding.as_deref()
                != Some(config.binding.adapter_fingerprint()?.as_str())
        {
            return Err("wrong execution history identity, checksum or account progress".into());
        }
        let mut total = 0u64;
        let mut durations = imbl::OrdMap::new();
        for (t, n) in data.durations {
            if t == 0 || n == 0 || durations.insert(t, n).is_some() {
                return Err("invalid residence evidence".into());
            }
            total = total.checked_add(n).ok_or("residence evidence overflow")?;
        }
        if total.checked_add(state.orders.len() as u64).is_none()
            || (config.execution_observation_sha256.is_none() && total > data.sequence)
        {
            return Err("residence sample count exceeds account history".into());
        }
        let mut commands = self.execution.commands.clone();
        commands.restore_measured(data.clocks)?;
        self.execution.commands = commands;
        self.execution.closed_durations = durations;
        self.execution.tracked_orders = total;
        Ok("checkpoint")
    }
    pub(in crate::model_lifecycle) fn carry_measurements(&mut self, old: &Self) -> Result<()> {
        self.execution
            .commands
            .restore_measured(old.execution.commands.measured())?;
        self.execution.closed_durations = old.execution.closed_durations.clone();
        self.execution.tracked_orders = old.execution.tracked_orders;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    version: u32,
    binding: crate::execution::Binding,
    command_key: crate::auth::CommandKey,
    observations: Vec<Answer>,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Post,
    Cancel,
    Amend,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    session: u64,
    command_id: u64,
    order_id: u64,
    operation: Operation,
    decided_ns: u64,
    attempted_ns: u64,
    sent_ns: u64,
    received_ns: u64,
    accepted: bool,
    // Only a confirmed maker Post can carry a closed in-book interval.
    resting_ns: Option<u64>,
    terminal_ns: Option<u64>,
}
impl LearnerState {
    fn load_archive(
        &mut self,
        config: &ConfigFile,
        state: &State,
        digest: &str,
    ) -> Result<&'static str> {
        use sha2::{Digest, Sha256};
        let raw = crate::daemon::read_bounded_file(
            &config.core_wal.with_extension("execution-archive.json"),
            config.maximum_core_wal_bytes,
            "approved execution archive",
        )?;
        if format!("{:x}", Sha256::digest(&raw)) != digest
            || config.approved_config_sha256.is_none()
        {
            return Err("execution archive not bound to approved configuration".into());
        }
        let archive: Archive = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if archive.version != 1
            || fingerprint(&(&archive.binding, &archive.command_key))?
                != fingerprint(&(&config.binding, &config.command_key))?
            || state.adapter_binding.as_deref()
                != Some(config.binding.adapter_fingerprint()?.as_str())
        {
            return Err("execution archive does not match deployment".into());
        }
        let mut seen = BTreeSet::new();
        let mut posts = BTreeSet::new();
        let mut resolved = [0u64; 3];
        let mut clocks: [private_calibration::ClockSketch; 3] = Default::default();
        let mut durations = imbl::OrdMap::new();
        let mut total = 0u64;
        let mut last = None;
        for a in archive.observations {
            let cut = (a.session, a.received_ns);
            if a.session == 0
                || a.command_id == 0
                || a.order_id == 0
                || a.decided_ns == 0
                || !(a.decided_ns <= a.attempted_ns
                    && a.attempted_ns <= a.sent_ns
                    && a.sent_ns < a.received_ns)
                || last.is_some_and(|prev| prev > cut)
                || !seen.insert((a.session, a.command_id))
            {
                return Err("duplicate or noncausal archived command".into());
            }
            last = Some(cut);
            let op = match a.operation {
                Operation::Post => 0,
                Operation::Cancel => 1,
                Operation::Amend => 2,
            };
            if op == 0 && !posts.insert((a.session, a.order_id)) {
                return Err("duplicate archived placement".into());
            }
            match (a.resting_ns, a.terminal_ns) {
                (None, None) => {}
                (Some(start), Some(end))
                    if op == 0 && a.accepted && start >= a.received_ns && end > start =>
                {
                    *durations.entry(end - start).or_insert(0u64) += 1;
                    total += 1;
                }
                _ => return Err("unverified archived residence interval".into()),
            }
            let local = (a.sent_ns - a.decided_ns) as f64 / 1e9;
            let response = (a.received_ns - a.sent_ns) as f64 / 1e9;
            clocks[op].insert(local + response);
            if a.accepted {
                resolved[op] += 1;
            }
        }
        if total == 0 || resolved[0] == 0 || resolved[1] == 0 {
            return Err("archive lacks confirmed post, cancel or residence".into());
        }
        let mut commands = self.execution.commands.clone();
        commands.restore_measured(clocks)?;
        self.execution.commands = commands;
        self.execution.closed_durations = durations;
        self.execution.tracked_orders = total;
        Ok("approved_archive")
    }
}
