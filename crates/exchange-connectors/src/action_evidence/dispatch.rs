//! Decision-to-dispatch observations from the same committed Core replay.
use super::*;
use mm_core::{
    engine::{CommandStatus, Intent},
    joint::{control::Command, qvi_runtime::Proposal},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boundary {
    pub wal_sequence: u64,
    pub core_sequence: u64,
    pub clock_ns: u64,
}

impl Boundary {
    fn new(wal_sequence: u64, state: &State) -> Self {
        Self {
            wal_sequence,
            core_sequence: state.sequence,
            clock_ns: state.clock_ns,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    DurableAttempt,
    ExpiredUnsent,
    WithdrawnUnsent,
    AbandonedUnsent,
    CensoredAtClockBoundary,
    CensoredAtWalCut,
    CensoredIntentRemoved,
}

/// Each command in a committed plan contributes one endpoint. `prepared`
/// records release from the acknowledgement dependency DAG, including release
/// during the decision event itself. Boundaries use the local Core clock.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub proposal_sha256: String,
    pub artifact_sha256: String,
    pub command: Command,
    pub decision: Boundary,
    pub prepared: Option<Boundary>,
    pub expires_ns: u64,
    pub endpoint: Boundary,
    pub outcome: Outcome,
    pub forecast: Option<ActionForecast>,
}

impl Observation {
    pub(super) fn validate(&self, wal_cut: u64, core_cut: u64) -> Result<()> {
        let within = |earlier: Boundary, later: Boundary| {
            earlier.wal_sequence <= later.wal_sequence
                && earlier.core_sequence <= later.core_sequence
                && earlier.clock_ns <= later.clock_ns
        };
        let sha256 =
            |value: &str| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
        if !sha256(&self.proposal_sha256)
            || !sha256(&self.artifact_sha256)
            || self.decision.wal_sequence == 0
            || self.decision.core_sequence == 0
            || self.endpoint.wal_sequence > wal_cut
            || self.endpoint.core_sequence > core_cut
            || self.decision.clock_ns >= self.expires_ns
            || !within(self.decision, self.endpoint)
            || self
                .prepared
                .is_some_and(|ready| !within(self.decision, ready) || !within(ready, self.endpoint))
            || (self.outcome == Outcome::DurableAttempt
                && (self.endpoint.clock_ns >= self.expires_ns
                    || self.prepared.is_none_or(|ready| {
                        ready.wal_sequence >= self.endpoint.wal_sequence
                            || ready.core_sequence >= self.endpoint.core_sequence
                    })))
            || (self.outcome == Outcome::ExpiredUnsent && self.endpoint.clock_ns < self.expires_ns)
        {
            return Err("invalid causal dispatch evidence boundary".into());
        }
        match (&self.outcome, &self.forecast) {
            (Outcome::DurableAttempt, Some(ActionForecast::Available(forecast))) => {
                forecast.validate(self.endpoint.clock_ns, self.command.id)?;
                if forecast.predictor.proposal_sha256.as_deref()
                    != Some(self.proposal_sha256.as_str())
                    || forecast.predictor.artifact_sha256 != self.artifact_sha256
                {
                    return Err("dispatch forecast differs from its committed decision".into());
                }
            }
            (Outcome::DurableAttempt, Some(ActionForecast::Unavailable { reason }))
                if !reason.is_empty() => {}
            (Outcome::DurableAttempt, _) | (_, Some(_)) => {
                return Err("dispatch forecast must describe a durable attempt".into());
            }
            (_, None) => {}
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    proposal_sha256: String,
    artifact_sha256: String,
    command: Command,
    decision: Boundary,
    prepared: Option<Boundary>,
    expires_ns: u64,
}

impl Pending {
    fn finish(self, endpoint: Boundary, outcome: Outcome) -> Observation {
        Observation {
            proposal_sha256: self.proposal_sha256,
            artifact_sha256: self.artifact_sha256,
            command: self.command,
            decision: self.decision,
            prepared: self.prepared,
            expires_ns: self.expires_ns,
            endpoint,
            outcome,
            forecast: None,
        }
    }
}

/// Return the intent only for its canonical durable Prepared -> Attempted
/// transition. A receipt or a transport callback cannot create an attempt.
pub(crate) fn attempted_intent<'a>(
    event: &Event,
    before: &State,
    after: &'a State,
) -> Option<&'a Intent> {
    let Event::Attempt {
        command_id, now_ns, ..
    } = event
    else {
        return None;
    };
    let prior = before.commands.get(command_id)?;
    let intent = after.commands.get(command_id)?;
    (prior.status == CommandStatus::Prepared
        && prior.attempted_ns.is_none()
        && intent.status == CommandStatus::Attempted
        && intent.attempted_ns == Some(*now_ns)
        && intent.request_serial.is_some()
        && *now_ns == after.clock_ns
        && *now_ns < intent.expires_ns)
        .then_some(intent)
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Replay {
    pending: BTreeMap<u64, Pending>,
    complete: Vec<Observation>,
}

impl Replay {
    pub(crate) fn len(&self) -> usize {
        self.pending.len() + self.complete.len()
    }

    pub(crate) fn register(
        &mut self,
        sequence: u64,
        proposal: &Proposal,
        after: &State,
    ) -> Result<()> {
        if proposal.now_ns != after.clock_ns {
            return Err("dispatch decision clock disagrees with committed plan".into());
        }
        let proposal_sha256 = controller::fingerprint(proposal)?;
        let decision = Boundary::new(sequence, after);
        for command in &proposal.plan.commands {
            let intent = after
                .commands
                .get(&command.id)
                .ok_or("dispatch intent absent")?;
            let prepared = match intent.status {
                CommandStatus::Prepared => Some(decision),
                CommandStatus::Waiting => None,
                CommandStatus::Rejected | CommandStatus::Abandoned => {
                    self.complete.push(
                        Pending {
                            proposal_sha256: proposal_sha256.clone(),
                            artifact_sha256: proposal.artifact_hash.clone(),
                            command: command.clone(),
                            decision,
                            prepared: None,
                            expires_ns: intent.expires_ns,
                        }
                        .finish(decision, Outcome::AbandonedUnsent),
                    );
                    continue;
                }
                _ => return Err("new dispatch intent has an invalid initial status".into()),
            };
            if self
                .pending
                .insert(
                    command.id,
                    Pending {
                        proposal_sha256: proposal_sha256.clone(),
                        artifact_sha256: proposal.artifact_hash.clone(),
                        command: command.clone(),
                        decision,
                        prepared,
                        expires_ns: intent.expires_ns,
                    },
                )
                .is_some()
            {
                return Err("reused pending dispatch command identity".into());
            }
        }
        Ok(())
    }

    pub(crate) fn advance(
        &mut self,
        sequence: u64,
        before: &State,
        event: &Event,
        after: &State,
    ) -> Result<Option<AttemptEvidence>> {
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            self.censor(
                Boundary::new(sequence, before),
                Outcome::CensoredAtClockBoundary,
            );
            return Ok(None);
        }
        if before.commands.ptr_eq(&after.commands) {
            return Ok(None);
        }
        let boundary = Boundary::new(sequence, after);
        let attempted_id = attempted_intent(event, before, after).map(|intent| intent.command.id);
        let mut finished = Vec::new();
        for (&id, pending) in &mut self.pending {
            let Some(intent) = after.commands.get(&id) else {
                finished.push((id, Outcome::CensoredIntentRemoved));
                continue;
            };
            let outcome = match intent.status {
                CommandStatus::Waiting => continue,
                CommandStatus::Prepared => {
                    pending.prepared.get_or_insert(boundary);
                    continue;
                }
                CommandStatus::Attempted => {
                    if attempted_id != Some(id) || pending.prepared.is_none() {
                        return Err("dispatch attempt lacks its preceding prepared state and durable WAL boundary".into());
                    }
                    Outcome::DurableAttempt
                }
                CommandStatus::Rejected | CommandStatus::Abandoned
                    if intent.attempted_ns.is_none() =>
                {
                    match event {
                        Event::ExpireUnsent { now_ns } if *now_ns >= pending.expires_ns => {
                            Outcome::ExpiredUnsent
                        }
                        Event::WithdrawUnsent { command_id, .. } if *command_id == id => {
                            Outcome::WithdrawnUnsent
                        }
                        _ => Outcome::AbandonedUnsent,
                    }
                }
                _ => return Err("unattempted dispatch intent reached a venue outcome".into()),
            };
            finished.push((id, outcome));
        }
        let mut attempt = None;
        for (id, outcome) in finished {
            let pending = self.pending.remove(&id).ok_or("missing dispatch intent")?;
            let mut observation = pending.finish(boundary, outcome);
            if outcome == Outcome::DurableAttempt {
                if attempt
                    .replace(AttemptEvidence {
                        command_id: id,
                        wal_sequence: boundary.wal_sequence,
                        core_sequence: boundary.core_sequence,
                        attempt_ns: boundary.clock_ns,
                    })
                    .is_some()
                {
                    return Err("one Core event contains multiple durable attempts".into());
                }
                observation.forecast = Some(
                    match mm_core::learning::expand_attempted_action(
                        before,
                        after,
                        id,
                        boundary.clock_ns,
                        &observation.proposal_sha256,
                    ) {
                        Ok(Some(forecast)) => ActionForecast::Available(Box::new(forecast)),
                        Ok(None) => ActionForecast::Unavailable {
                            reason: "attempt outside the causal forecast support".into(),
                        },
                        Err(reason) => ActionForecast::Unavailable { reason },
                    },
                );
            }
            self.complete.push(observation);
        }
        Ok(attempt)
    }

    fn censor(&mut self, boundary: Boundary, outcome: Outcome) {
        self.complete.extend(
            std::mem::take(&mut self.pending)
                .into_values()
                .map(|pending| pending.finish(boundary, outcome)),
        );
    }

    pub(crate) fn finish(mut self, sequence: u64, state: &State) -> Vec<Observation> {
        self.censor(Boundary::new(sequence, state), Outcome::CensoredAtWalCut);
        self.complete
            .sort_by_key(|row| (row.decision.wal_sequence, row.command.id));
        self.complete
    }
}
