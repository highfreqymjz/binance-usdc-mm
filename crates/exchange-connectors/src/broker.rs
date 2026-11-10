//! Stream-side operations request durable admission from the single writer.
//! Tickets expire; dropped/incomplete operations keep their rate debit UNKNOWN.
use crate::Result;
use mm_core::service::Kind;
use std::{
    sync::{
        Arc,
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
    },
}
pub struct Ticket {
    pub id: u64,
    pub expires: Instant,
}
#[derive(Clone)]
pub struct Broker {
    sender: SyncSender<Message>,
    timeout: Duration,
}
impl Broker {
    pub fn new(sender: SyncSender<Message>, timeout: Duration) -> Arc<Self> {
        Arc::new(Self { sender, timeout })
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
        })
    }
}
pub struct Permit {
    sender: SyncSender<Message>,
    ticket: Ticket,
    complete: bool,
}
impl Permit {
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
