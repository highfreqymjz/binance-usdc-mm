//! No sockets here: a transport implementation receives authority only after
//! durable request admission, and only during a bounded synchronous callback.
use crate::{
    Result,
    engine::{Engine, Event},
    joint::control::{Action, Command},
    request_budget::TimeRange,
};
use serde::{Deserialize, Serialize};
pub trait MonotonicClock {
    fn now_ns(&mut self) -> Result<u64>;
    fn fencing_sample(&mut self) -> Result<crate::fencing::ClockSample>;
}
pub trait Sender {
    /// Must not retry. Return evidence without treating HTTP/socket ACK as an
    /// account/order-state confirmation.
    fn send_once(&mut self, command: &Command) -> Result<Response>;
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub evidence_hash: String,
    pub payload: Vec<u8>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub command_id: u64,
    pub sent: bool,
    pub response: Option<Response>,
    pub uncertainty: Option<String>,
}
pub struct AuthorityContext<'a> {
    pub authority: &'a crate::fencing::Authority,
    pub owner: &'a str,
    pub term: u64,
}
pub struct Bounds {
    pub maximum_admission_ns: u64,
    pub maximum_response_bytes: usize,
}
pub fn dispatch(
    engine: &mut Engine,
    id: u64,
    accounting_time: TimeRange,
    bounds: Bounds,
    identity: AuthorityContext<'_>,
    clock: &mut impl MonotonicClock,
    sender: &mut impl Sender,
) -> Result<Outcome> {
    let Bounds {
        maximum_admission_ns,
        maximum_response_bytes,
    } = bounds;
    let AuthorityContext {
        authority,
        owner,
        term,
    } = identity;
    if maximum_admission_ns == 0 || maximum_response_bytes == 0 {
        return Err("missing handoff resource bounds".into());
    }
    let before = clock.now_ns()?;
    let command = engine.take_command(id, before, accounting_time)?;
    let after = match clock.now_ns() {
        Ok(t) => t,
        Err(error) => {
            engine.apply(Event::Timeout { command_id: id })?;
            return Ok(Outcome {
                command_id: id,
                sent: false,
                response: None,
                uncertainty: Some(error),
            });
        }
    };
    let permitted = after >= before
        && after - before <= maximum_admission_ns
        && engine.state().attempt_still_admissible(id, after).is_ok();
    if !permitted {
        engine.apply(Event::Timeout { command_id: id })?;
        return Ok(Outcome {
            command_id: id,
            sent: false,
            response: None,
            uncertainty: Some("authority expired after durable admission".into()),
        });
    }
    let guard = (|| {
        let sample = clock.fencing_sample()?;
        authority.guard(owner, term, &sample, maximum_admission_ns)
    })();
    let _authority_guard = match guard {
        Ok(guard) => guard,
        Err(error) => {
            engine.apply(Event::Timeout { command_id: id })?;
            return Ok(Outcome {
                command_id: id,
                sent: false,
                response: None,
                uncertainty: Some(error),
            });
        }
    };
    // Lock acquisition and readiness IO consume time too. Keep the same
    // authority guard while checking the full canonical admission once more.
    let final_check: Result<()> = (|| {
        let now = clock.now_ns()?;
        let sample = clock.fencing_sample()?;
        if now < before
            || now.saturating_sub(before) > maximum_admission_ns
            || sample.epoch != _authority_guard.lease.epoch
            || sample.lower_ns < _authority_guard.lease.last_lower_ns
            || sample
                .upper_ns
                .checked_add(maximum_admission_ns)
                .is_none_or(|t| t >= _authority_guard.lease.valid_until_ns)
        {
            return Err("final handoff window expired".into());
        }
        if matches!(command.action, Action::Post { .. } | Action::Amend { .. })
            && now.checked_add(maximum_admission_ns).is_none_or(|until| {
                !engine
                    .state()
                    .feedback_send_deadline_ns(id)
                    .is_ok_and(|deadline| until < deadline)
            })
        {
            return Err("final handoff exceeds originating Maker feedback deadline".into());
        }
        engine.state().attempt_still_admissible(id, now)
    })();
    if let Err(reason) = final_check {
        engine.apply(Event::Timeout { command_id: id })?;
        return Ok(Outcome {
            command_id: id,
            sent: false,
            response: None,
            uncertainty: Some(reason),
        });
    }
    match sender.send_once(&command) {
        Ok(response)
            if !response.payload.is_empty()
                && response.payload.len() <= maximum_response_bytes
                && response.evidence_hash.len() == 64
                && response
                    .evidence_hash
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()) =>
        {
            use sha2::{Digest, Sha256};
            let actual_hash = format!("{:x}", Sha256::digest(&response.payload));
            if response.evidence_hash != actual_hash {
                engine.apply(Event::Timeout { command_id: id })?;
                return Ok(Outcome {
                    command_id: id,
                    sent: true,
                    response: None,
                    uncertainty: Some("transport response checksum mismatch".into()),
                });
            }
            engine.apply(Event::TransportResponse {
                command_id: id,
                payload: response.payload.clone(),
            })?;
            Ok(Outcome {
                command_id: id,
                sent: true,
                response: Some(response),
                uncertainty: None,
            })
        }
        Ok(_) => {
            engine.apply(Event::Timeout { command_id: id })?;
            Ok(Outcome {
                command_id: id,
                sent: true,
                response: None,
                uncertainty: Some("transport response outside bounded evidence contract".into()),
            })
        }
        Err(error) => {
            engine.apply(Event::Timeout { command_id: id })?;
            Ok(Outcome {
                command_id: id,
                sent: true,
                response: None,
                uncertainty: Some(error),
            })
        }
    }
}
