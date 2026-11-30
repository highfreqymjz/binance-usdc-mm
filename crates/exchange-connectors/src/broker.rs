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
    Official(Box<crate::stream::Record>),
    Complete {
        id: u64,
        evidence: Option<String>,
        status: Option<u16>,
        retry_after: Option<u64>,
    },
}
pub struct Ticket {
    pub id: u64,
    pub expires: Instant,
}
pub struct Broker {
    sender: SyncSender<Message>,
    timeout: Duration,
    local_messages: Option<Mutex<MessageWindow>>,
}

struct MessageWindow {
    available_from: Instant,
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
            available_from: Instant::now().checked_add(duration)?,
            duration, capacity, sends: Default::default(),
        })
    }

    fn debit(&mut self) -> Result<()> {
        let now = Instant::now();
        // Allow the entire previous writer's window to drain after restart.
        if now < self.available_from { return Err("WebSocket message window warming".into()); }
        while self.sends.front().is_some_and(|at| now.duration_since(*at) >= self.duration) {
            self.sends.pop_front();
        }
        if self.sends.len() as u64 >= self.capacity { return Err("WebSocket message window full".into()); }
        self.sends.push_back(now);
        Ok(())
    }
}

impl Broker {
    pub fn new(sender: SyncSender<Message>, timeout: Duration, requests: &mm_core::request_budget::ManagedRequests) -> Arc<Self> {
        Arc::new(Self { sender, timeout, local_messages: MessageWindow::from_requests(requests).map(Mutex::new) })
    }
    pub fn report_unadmitted(&self, record: crate::stream::Record) -> Result<()> {
        if record
            .authority
            .as_ref()
            .is_none_or(|authority| authority.service_id.is_some() || authority.request_dispatched)
        {
            return Err("unadmitted official response carries a request".into());
        }
        send_official(&self.sender, self.timeout, record)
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
            let _ = self.sender.try_send(Message::Complete {
                id: ticket.id,
                evidence: None,
                status: None,
                retry_after: None,
            });
            return Err("stream request ticket expired".into());
        }
        Ok(Permit {
            sender: self.sender.clone(),
            ticket,
            complete: false,
            timeout: self.timeout,
        })
    }
}
pub struct Permit {
    sender: SyncSender<Message>,
    ticket: Ticket,
    complete: bool,
    timeout: Duration,
}
impl Permit {
    pub fn id(&self) -> u64 {
        self.ticket.id
    }
    /// The raw response and completion travel together, before another read.
    pub fn finish_reliably(mut self, record: crate::stream::Record) -> Result<()> {
        if record
            .authority
            .as_ref()
            .and_then(|authority| authority.service_id)
            != Some(self.ticket.id)
        {
            return Err("official completion service identity mismatch".into());
        }
        send_official(&self.sender, self.timeout, record)?;
        self.complete = true;
        Ok(())
    }
    pub fn check(&self) -> Result<()> {
        if Instant::now() >= self.ticket.expires {
            Err("stream request ticket expired before socket write".into())
        } else {
            Ok(())
        }
    }
    pub fn finish(mut self, ok: bool, status: Option<u16>, retry_after: Option<u64>) {
        let evidence = if ok {
            Some(crate::hash(
                format!("stream/{}:completed", self.ticket.id).as_bytes(),
            ))
        } else {
            None
        };
        let _ = self.sender.try_send(Message::Complete {
            id: self.ticket.id,
            evidence,
            status,
            retry_after,
        });
        self.complete = true;
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.sender.try_send(Message::Complete {
                id: self.ticket.id,
                evidence: None,
                status: None,
                retry_after: None,
            });
        }
    }
}
pub fn permit(broker: &Option<Arc<Broker>>, kind: Kind) -> Result<Option<Permit>> {
    if kind == Kind::WsMessage && let Some(window) = broker.as_ref().and_then(|broker| broker.local_messages.as_ref()) {
        window.lock().map_err(|_| "WebSocket message accounting unavailable")?.debit()?;
        return Ok(None);
    }
    let p = broker.as_ref().map(|b| b.authorize(kind)).transpose()?;
    if let Some(p) = &p {
        p.check()?;
    }
    Ok(p)
}
pub fn finish(permit: Option<Permit>, ok: bool, status: Option<u16>, retry: Option<u64>) {
    if let Some(p) = permit {
        p.finish(ok, status, retry);
    }
}

fn send_official(
    sender: &SyncSender<Message>,
    timeout: Duration,
    record: crate::stream::Record,
) -> Result<()> {
    record.validate_authority()?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("official evidence deadline overflow")?;
    let mut message = Message::Official(Box::new(record));
    loop {
        match sender.try_send(message) {
            Ok(()) => return Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(pending)) => {
                message = pending;
                if Instant::now() >= deadline {
                    return Err("official evidence queue timed out".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                return Err("official evidence consumer closed".into());
            }
        }
    }
}
