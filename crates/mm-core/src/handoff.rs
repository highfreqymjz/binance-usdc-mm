//! No sockets here: a transport implementation receives authority only after
//! durable request admission, and only during a bounded synchronous callback.
use crate::{
    Result,
    engine::{CommandStatus, Engine, Event},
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
    fn send_once(&mut self, command: &Command, authorized_ns: u64) -> Result<Response>;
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
    let state = engine.state();
    let intent = state.commands.get(&id).ok_or("missing admitted command")?;
    let increasing = matches!(command.action, Action::Post { .. } | Action::Amend { .. });
    let permitted = after >= before
        && after - before <= maximum_admission_ns
        && after < intent.expires_ns
        && intent.status == CommandStatus::Attempted
        && (!increasing
            || (state.health.as_ref().is_some_and(|h| {
                after < h.valid_until_ns
                    && after < h.public_valid_until_ns
                    && after < h.private_valid_until_ns
                    && after < h.strategy_valid_until_ns
                    && after < h.transport_valid_until_ns
            }) && state.halted.is_empty()
                && state
                    .system_health
                    .as_ref()
                    .is_none_or(|h| h.book.is_usable(after))
                && state.book.invalid.is_none()
                && {
                    let mut safety = state.safety.clone();
                    safety.tick(after / 1_000_000).is_ok()
                        && safety.healthy(state.config.contract.identity.rules_version)
                        && safety.armed()
                }));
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
    match sender.send_once(&command, after) {
        Ok(response)
            if response.payload.len() <= maximum_response_bytes
                && response.evidence_hash.len() == 64
                && response
                    .evidence_hash
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()) =>
        {
            engine.apply(Event::TransportEvidence {
                command_id: id,
                evidence_hash: response.evidence_hash.clone(),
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
