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
    local_messages: Mutex<MessageWindow>,
}

pub(crate) struct MessageWindow {
    duration: Duration,
    capacity: u64,
    sends: std::collections::VecDeque<Instant>,
}

impl MessageWindow {
    pub(crate) fn new(limit: mm_core::request_budget::Limit) -> Self {
        Self { duration: Duration::from_millis(limit.window_ms), capacity: limit.capacity, sends: Default::default() }
    }

    pub(crate) fn local_limit(requests: &mm_core::request_budget::ManagedRequests) -> Result<mm_core::request_budget::Limit> {
        let dimension = "ws-message-local";
        let operation = Kind::WsMessage.cost_key();
        let costs = requests.command_costs.get(operation).ok_or("missing WebSocket message costs")?;
        let cost = *costs.get(dimension).ok_or("missing local WebSocket message cost")?;
        if costs.len() != 1 || cost == 0
            || requests.command_costs.iter().any(|(kind, costs)| kind != operation && costs.contains_key(dimension))
            || requests.budget.token_buckets.contains_key(dimension)
        {
            return Err("WebSocket messages require a dedicated rolling window".into());
        }
        let limit = requests.budget.limits.get(dimension).ok_or("missing local WebSocket message window")?;
        let capacity = match requests.budget.protected.get(dimension) {
            Some(reserved) => limit.capacity.checked_sub(*reserved).ok_or("message reserve exceeds capacity")?,
            None => limit.capacity,
        } / cost;
        if capacity == 0 || limit.window_ms == 0 { return Err("unusable WebSocket message window".into()); }
        Ok(mm_core::request_budget::Limit { capacity, window_ms: limit.window_ms })
    }

    /// Optional probes leave a slot for a mandatory pong on the connection.
    fn check_slot(&mut self, now: Instant, reserve_pong: bool) -> Result<()> {
        while self.sends.front().is_some_and(|at| now.duration_since(*at) >= self.duration) {
            self.sends.pop_front();
        }
        if self.sends.len() as u64 + u64::from(reserve_pong) >= self.capacity {
            return Err("WebSocket message window full".into());
        }
        Ok(())
    }

    pub(crate) fn debit(&mut self, reserve_pong: bool) -> Result<()> {
        let now = Instant::now();
        self.check_slot(now, reserve_pong)?;
        self.sends.push_back(now);
        Ok(())
    }
}

impl Broker {
    pub fn new(sender: SyncSender<Message>, completed: std::sync::mpsc::Sender<Message>, timeout: Duration, requests: &mm_core::request_budget::ManagedRequests) -> Result<Arc<Self>> {
        let local_messages = Mutex::new(MessageWindow::new(MessageWindow::local_limit(requests)?));
        Ok(Arc::new(Self { sender, completed, timeout, local_messages }))
    }
    pub(crate) fn message_wait_ms(&self) -> Result<u64> {
        let window = self.local_messages.lock().map_err(|_| "WebSocket message accounting unavailable")?;
        if (window.sends.len() as u64) < window.capacity { return Ok(0); }
        let oldest = window.sends.front().ok_or("empty saturated WebSocket message window")?;
        u64::try_from(window.duration.saturating_sub(oldest.elapsed()).as_nanos().div_ceil(1_000_000))
            .map_err(|_| "WebSocket message wait overflow".into())
    }
    pub(crate) fn message(&self, connection: &mut MessageWindow, probe: bool) -> Result<()> {
        // A refused probe consumed neither window. Admit both against
        // one monotonic sample before charging either one.
        let mut local = self.local_messages.lock().map_err(|_| "WebSocket message accounting unavailable")?;
        let now = Instant::now();
        connection.check_slot(now, probe)?;
        local.check_slot(now, false)?;
        connection.sends.push_back(now);
        local.sends.push_back(now);
        Ok(())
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
pub fn permit(broker: &Broker, kind: Kind) -> Result<Permit> {
    let permit = broker.authorize(kind)?;
    permit.check()?;
    Ok(permit)
}


#[test]
fn probe_reserves_pong_and_capacity_recovers_at_window_boundary() {
    let mut window = MessageWindow::new(mm_core::request_budget::Limit { capacity: 2, window_ms: 1000 });
    let start = Instant::now();
    window.sends.push_back(start);
    assert!(window.check_slot(start, true).is_err());
    assert!(window.check_slot(start, false).is_ok());
    window.sends.push_back(start + Duration::from_millis(1));
    assert!(window.check_slot(start + Duration::from_millis(999), false).is_err());
    assert!(window.check_slot(start + Duration::from_millis(1000), false).is_ok());
    assert!(window.check_slot(start + Duration::from_millis(1000), true).is_err());
    assert!(window.check_slot(start + Duration::from_millis(1001), true).is_ok());
}
