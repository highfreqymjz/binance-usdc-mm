//! Stream-side operations request durable admission from the single writer.
//! Tickets expire; dropped/incomplete operations keep their rate debit UNKNOWN.
use crate::Result;
use mm_core::service::Kind;
use std::{
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};
pub enum Message {
    Authorize {
        kind: Kind,
        reply: SyncSender<Result<Ticket>>,
    },
    Complete {
        id: u64,
        evidence: Option<String>,
        status: Option<u16>,
        retry_after: Option<u64>,
        counters: std::collections::BTreeMap<String, u64>,
    },
}
pub struct Ticket {
    pub id: u64,
    pub expires: Instant,
}
pub struct Broker {
    sender: SyncSender<Message>,
    completed: std::sync::mpsc::Sender<Message>,
    timeout: Duration,
    local_messages: Option<Mutex<MessageWindow>>,
}

struct MessageWindow {
    duration: Duration,
    capacity: u64,
    sends: std::collections::VecDeque<Instant>,
}

impl MessageWindow {
    fn from_requests(requests: &mm_core::request_budget::ManagedRequests) -> Option<Self> {
        let dimension = "ws-message-local";
        let costs = requests.command_costs.get("ws_message")?;
        let cost = *costs.get(dimension)?;
        if costs.len() != 1 || cost == 0
            || requests.command_costs.iter().any(|(kind, costs)| kind != "ws_message" && costs.contains_key(dimension))
            || requests.budget.token_buckets.contains_key(dimension)
        {
            return None;
        }
        let limit = requests.budget.limits.get(dimension)?;
        let capacity = limit.capacity.checked_sub(*requests.budget.protected.get(dimension).unwrap_or(&0))? / cost;
        let duration = Duration::from_millis(limit.window_ms);
        Some(Self {
            duration, capacity, sends: Default::default(),
        })
    }

    fn debit(&mut self) -> Result<()> {
        let now = Instant::now();
        // Per-connection windows have no prior frames on fresh sockets.
        // The shared rolling deque still covers every socket of this run.
        while self.sends.front().is_some_and(|at| now.duration_since(*at) >= self.duration) {
            self.sends.pop_front();
        }
        if self.sends.len() as u64 >= self.capacity { return Err("WebSocket message window full".into()); }
        self.sends.push_back(now);
        Ok(())
    }
}

impl Broker {
    pub fn new(sender: SyncSender<Message>, completed: std::sync::mpsc::Sender<Message>, timeout: Duration, requests: &mm_core::request_budget::ManagedRequests) -> Arc<Self> {
        Arc::new(Self { sender, completed, timeout, local_messages: MessageWindow::from_requests(requests).map(Mutex::new) })
    }
    pub(crate) fn message_wait_ms(&self) -> Option<u64> {
        let window = self.local_messages.as_ref()?.lock().ok()?;
        let wait = if (window.sends.len() as u64) < window.capacity {
            0
        } else {
            u64::try_from(window.duration.saturating_sub(window.sends.front()?.elapsed())
                .as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
        };
        Some(wait)
    }
    pub fn authorize(&self, kind: Kind) -> Result<Permit> {
        let (tx, rx) = sync_channel(1);
        self.sender
            .try_send(Message::Authorize { kind, reply: tx })
            .map_err(|_| "request-admission queue full/closed")?;
        let ticket = rx
            .recv_timeout(self.timeout)
            .map_err(|_| "request admission timed out")??;
        if Instant::now() >= ticket.expires {
            let _ = self.completed.send(Message::Complete {
                id: ticket.id,
                evidence: None,
                status: None,
                retry_after: None,
                counters: Default::default(),
            });
            return Err("stream request ticket expired".into());
        }
        Ok(Permit {
            completed: self.completed.clone(),
            ticket,
            complete: false,
        })
    }
}
pub struct Permit {
    completed: std::sync::mpsc::Sender<Message>,
    ticket: Ticket,
    complete: bool,
}
impl Permit {
    pub(crate) fn id(&self) -> u64 { self.ticket.id }

    pub fn check(&self) -> Result<()> {
        if Instant::now() >= self.ticket.expires {
            Err("stream request ticket expired before socket write".into())
        } else {
            Ok(())
        }
    }
    pub fn finish(self, ok: bool, status: Option<u16>, retry_after: Option<u64>) {
        self.finish_counted(ok, status, retry_after, Default::default());
    }
    pub(crate) fn finish_counted(mut self, ok: bool, status: Option<u16>, retry_after: Option<u64>,
        counters: std::collections::BTreeMap<String, u64>) {
        let evidence = if ok {
            Some(crate::hash(
                format!("stream/{}:completed", self.ticket.id).as_bytes(),
            ))
        } else {
            None
        };
        let _ = self.completed.send(Message::Complete {
            id: self.ticket.id,
            evidence,
            status,
            retry_after, counters,
        });
        self.complete = true;
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.completed.send(Message::Complete {
                id: self.ticket.id,
                evidence: None,
                status: None,
                retry_after: None,
                counters: Default::default(),
            });
        }
    }
}
pub fn permit(broker: &Broker, kind: Kind) -> Result<Option<Permit>> {
    if kind == Kind::WsMessage && let Some(window) = &broker.local_messages {
        window.lock().map_err(|_| "WebSocket message accounting unavailable")?.debit()?;
        return Ok(None);
    }
    let permit = broker.authorize(kind)?;
    permit.check()?;
    Ok(Some(permit))
}
pub fn finish(permit: Option<Permit>, ok: bool, status: Option<u16>, retry: Option<u64>) {
    if let Some(p) = permit {
        p.finish(ok, status, retry);
    }
}
