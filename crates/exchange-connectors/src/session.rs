//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result, Venue,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    observation_bridge::{ObservationBridge, SupportDomain},
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    engine::{Engine, Event, Work},
    handoff::{MonotonicClock, Outcome},
    input::{ContinuousObservation, Frame},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub binding: Binding,
    #[serde(default)]
    last_private_transport_ns: u64,
    #[serde(default)]
    last_public_transport_ns: u64,
    #[serde(default)]
    private_snapshots: std::collections::BTreeSet<String>,
    market: MarketAdapter,
    bridge: ObservationBridge,
    support: SupportDomain,
    fills: FillRegistry,
    private_sequences: BTreeMap<String, u64>,
}
impl Session {
    pub fn new(binding: Binding, engine: &Engine, support: SupportDomain) -> Result<Self> {
        binding.check_state(engine.state())?;
        let identity = binding.contract.identity.clone();
        let mut market = MarketAdapter::new(
            binding.venue,
            identity.clone(),
            binding.contract.units().clone(),
            engine.state().config.maximum_book_levels,
        )?;
        market.seed_sequence(
            engine
                .state()
                .source_sequences
                .get("public_book")
                .map_or(0, |x| x.0),
            engine.state().book.epoch,
        );
        let bridge = ObservationBridge::new(binding.venue, identity)?;
        Ok(Self {
            binding,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            private_snapshots: std::collections::BTreeSet::new(),
            market,
            bridge,
            support,
            fills: FillRegistry::default(),
            private_sequences: BTreeMap::new(),
        })
    }
    pub fn public(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
    ) -> Result<Option<u64>> {
        self.binding.bind_engine(engine)?;
        // Fail closed if the observation bridge is already invalid: no further
        // public evidence may be admitted until recovery.
        if self.bridge.invalid.is_some() {
            return Err("observation bridge support invalid; no public event allowed".into());
        }
        let mut next = self.market.clone();
        if let Some(mut frame) = next.decode(raw, receive_ns)? {
            // Observation bridge: canonical facts -> joint model observation with support-domain check.
            // Fail closed on support violation: no continuous observation is emitted and the bridge
            // is marked invalid so no further public observation is accepted until recovered.
            if let Some(obs) = self.bridge.apply_frame(&frame, &self.support)? {
                frame.continuous = Some(ContinuousObservation {
                    flow_id: obs.flow_id,
                    label: obs.label,
                    options: obs.options,
                });
            }
            let seq = engine.apply(Event::EvidenceFrame(Box::new(frame)))?;
            self.market = next;
            self.last_public_transport_ns = receive_ns;
            Ok(Some(seq))
        } else {
            Ok(None)
        }
    }
    pub fn private(&mut self, engine: &mut Engine, raw: &[u8], receive_ns: u64) -> Result<u64> {
        let result = self.private_inner(engine, raw, receive_ns);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    fn private_inner(&mut self, engine: &mut Engine, raw: &[u8], receive_ns: u64) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = if self.binding.venue == Venue::Kraken {
            v["feed"].as_str().ok_or("missing private feed")?
        } else {
            v["e"].as_str().ok_or("missing private event")?
        };
        let source = format!("private/{}", source.trim_end_matches("_snapshot"));
        let mut next = self.clone();
        if v["feed"].as_str().is_some_and(|s| s.ends_with("_snapshot")) {
            next.private_snapshots.insert(source.clone());
        }

        if self.binding.venue == Venue::Kraken && v["feed"] == "fills_snapshot" {
            let max = v["fills"]
                .as_array()
                .ok_or("missing fills snapshot")?
                .iter()
                .filter_map(|f| f["seq"].as_u64())
                .max();
            if let Some(seq) = max {
                next.private_sequences.insert(source.clone(), seq);
            }
        } else if self.binding.venue == Venue::Kraken && v["feed"] == "fills" {
            for fill in v["fills"].as_array().ok_or("missing fills")? {
                let seq = fill["seq"]
                    .as_u64()
                    .ok_or("missing private fill sequence")?;
                if let Some(old) = next.private_sequences.get(&source) {
                    if seq > *old && old.checked_add(1) != Some(seq) {
                        engine.apply(Event::Trip {
                            reason: "private_stream_gap".into(),
                        })?;
                        return Err("private sequence gap requires overlapping recovery".into());
                    }
                } else {
                    engine.apply(Event::Trip {
                        reason: "private_sequence_unanchored".into(),
                    })?;
                    return Err("private sequence anchor requires overlapping recovery".into());
                }
                let old = next
                    .private_sequences
                    .get(&source)
                    .copied()
                    .ok_or("private sequence anchor missing")?;
                next.private_sequences.insert(source.clone(), old.max(seq));
            }
        }
        let facts = next.fills.facts(&self.binding, engine.state(), &evidence)?;
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("private source sequence overflow")
            })?;
        let frame = Frame {
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            evidence_hash: evidence.evidence_hash,
            facts,
            delivered: None,
            continuous: None,
        };
        let mut seq = engine.apply(Event::EvidenceFrame(Box::new(frame)))?;
        if !evidence.orders.is_empty()
            || matches!(v["feed"].as_str(), Some("open_positions" | "balances"))
            || matches!(v["e"].as_str(), Some("ACCOUNT_UPDATE" | "MARGIN_CALL"))
        {
            seq = engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        next.last_private_transport_ns = receive_ns;
        *self = next;
        Ok(seq)
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        if private {
            self.last_private_transport_ns = 0;
            self.private_sequences.clear();
            self.private_snapshots.clear();
            engine.apply(Event::Trip {
                reason: "private_connection_lost".into(),
            })?;
        } else {
            self.last_public_transport_ns = 0;
            self.market.disconnect();
            engine.apply(Event::BookInvalid {
                reason: "public_connection_lost".into(),
            })?;
        }
        Ok(())
    }
    pub fn transport_deadlines(&self, ttl_ns: u64) -> Option<(u64, u64)> {
        if self.last_private_transport_ns == 0 || self.last_public_transport_ns == 0 {
            return None;
        }
        Some((
            self.last_public_transport_ns.checked_add(ttl_ns)?,
            self.last_private_transport_ns.checked_add(ttl_ns)?,
        ))
    }
    pub fn transport(&mut self, engine: &mut Engine, private: bool, now_ns: u64) -> Result<u64> {
        let source = if private {
            "private/transport"
        } else {
            "public/transport"
        };
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("transport sequence overflow")
            })?;
        let evidence_hash = crate::hash(format!("{source}:{sequence}:{now_ns}").as_bytes());
        let sequence = engine.apply(Event::EvidenceFrame(Box::new(Frame {
            identity: self.binding.contract.identity.clone(),
            source: source.into(),
            sequence,
            receive_ns: now_ns,
            evidence_hash,
            facts: vec![],
            delivered: None,
            continuous: None,
        })))?;
        if private {
            self.last_private_transport_ns = now_ns;
        } else {
            self.last_public_transport_ns = now_ns;
        }
        Ok(sequence)
    }
    pub fn apply_history(
        &mut self,
        engine: &mut Engine,
        evidence: &crate::private::PrivateEvidence,
        extra: Vec<mm_core::input::Fact>,
        now_ns: u64,
    ) -> Result<u64> {
        let mut registry = self.fills.clone();
        let mut facts = registry.facts(&self.binding, engine.state(), evidence)?;
        facts.extend(extra);
        let source = "private/history";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("history sequence overflow")
            })?;
        let sequence = engine.apply(Event::EvidenceFrame(Box::new(Frame {
            identity: self.binding.contract.identity.clone(),
            source: source.into(),
            sequence,
            receive_ns: now_ns,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
            delivered: None,
            continuous: None,
        })))?;
        self.fills = registry;
        Ok(sequence)
    }
    pub fn recover(
        &self,
        engine: &mut Engine,
        coverage: crate::reconcile::Coverage,
        orders: &[crate::private::Order],
    ) -> Result<mm_core::recovery::Report> {
        let snapshot = crate::reconcile::snapshot(&self.binding, engine.state(), coverage, orders)?;
        engine.apply(Event::Reconciliation(Box::new(snapshot)))?;
        let report = engine
            .state()
            .recovery
            .clone()
            .ok_or("recovery report missing")?;
        if report.issues.is_empty() {
            for reason in [
                "private_evidence_invalid",
                "private_stream_gap",
                "private_snapshot_missing",
                "private_connection_lost",
                "account_refresh_required",
            ] {
                if engine.state().halted.contains(reason) {
                    engine.apply(Event::ClearTrip {
                        reason: reason.into(),
                        reconciliation_hash: report.snapshot_hash.clone(),
                    })?;
                }
            }
        }
        Ok(report)
    }
    pub fn confirm_order(
        &self,
        engine: &mut Engine,
        command_id: u64,
        raw_status: &[u8],
        query_started_ns: u64,
    ) -> Result<()> {
        let orders = crate::reconcile::order_status(&self.binding, raw_status)?;
        let mut receipt = None;
        for order in &orders {
            if let Ok(r) = crate::reconcile::receipt(
                &self.binding,
                engine.state(),
                command_id,
                order,
                query_started_ns,
            ) {
                if receipt.is_some() {
                    return Err("ambiguous duplicate order evidence".into());
                }
                receipt = Some(r);
            }
        }
        engine.apply(Event::Receipt(
            receipt.ok_or("status does not prove command; UNKNOWN retained")?,
        ))?;
        Ok(())
    }
    /// Executes at most one already-authorized core task. Caller refreshes
    /// account/model evidence for returned Reconcile/Refresh/Decide work.
    pub fn step(
        &self,
        engine: &mut Engine,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut impl MonotonicClock,
    ) -> Result<Step> {
        self.binding.bind_engine(engine)?;
        let now = clock.now_ns()?;
        let next_id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let safety_command = engine
            .state()
            .commands
            .iter()
            .find(|(_, i)| {
                i.status == mm_core::engine::CommandStatus::Prepared
                    && now < i.expires_ns
                    && matches!(
                        i.command.action,
                        mm_core::joint::control::Action::Cancel { .. }
                            | mm_core::joint::control::Action::Reduce { .. }
                    )
            })
            .map(|(id, _)| *id);
        let work = if let Some(command_id) = safety_command {
            Work::Submit { command_id }
        } else {
            engine.next_work(now, next_id)?
        };
        match work {
            Work::Submit { command_id } => Ok(Step::Sent(crate::execution::dispatch(
                engine,
                &self.binding,
                command_id,
                client,
                credentials,
                options,
                clock,
            )?)),
            Work::RenewDeadman => {
                let id = engine
                    .state()
                    .last_service_id
                    .checked_add(1)
                    .ok_or("service id overflow")?;
                crate::service::renew_deadman(
                    engine,
                    &self.binding,
                    id,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                Ok(Step::Progress)
            }
            Work::ExpireUnsent { at_ns } => {
                engine.apply(Event::ExpireUnsent { now_ns: at_ns })?;
                Ok(Step::Progress)
            }
            Work::Emergency { ref plan } if !plan.commands.is_empty() => {
                let lifetime = options
                    .maximum_admission_ns
                    .checked_mul(3)
                    .ok_or("emergency lifetime overflow")?;
                engine.apply(Event::Prepare {
                    plan: plan.clone(),
                    now_ns: now,
                    expires_ns: now
                        .checked_add(lifetime)
                        .ok_or("emergency deadline overflow")?,
                })?;
                Ok(Step::Progress)
            }
            Work::FinishSession => {
                engine.apply(Event::CompleteSession)?;
                Ok(Step::Progress)
            }
            other => Ok(Step::NeedsEvidence(other)),
        }
    }
}
#[derive(Debug, Serialize)]
pub enum Step {
    Progress,
    Sent(Outcome),
    NeedsEvidence(Work),
}
