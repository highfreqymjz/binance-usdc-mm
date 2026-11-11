//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result, Venue,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    observation_bridge::{self, ModelRecovery, ModelRelease, SupportDomain},
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    engine::{Engine, Event, Work},
    handoff::{MonotonicClock, Outcome},
    input::Frame,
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
    fills: FillRegistry,
    private_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    model: Option<ModelIngress>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ModelIngress {
    initial: mm_core::joint::qvi::State,
    prior_evidence_hash: String,
    support: SupportDomain,
    batch_labels: BTreeMap<String, Option<String>>,
    initial_flow: String,
    maximum_market_age_ns: u64,
    #[serde(default)]
    recovery: Option<ModelRecovery>,
}

impl Session {
    /// The support argument is retained for caller compatibility. Model ingestion
    /// requires a versioned observation schema and complete Delivered payload;
    /// this session currently commits canonical facts only (#55/#57).
    pub fn new(binding: Binding, engine: &Engine, _support: SupportDomain) -> Result<Self> {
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
        Ok(Self {
            binding,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            private_snapshots: std::collections::BTreeSet::new(),
            market,
            fills: FillRegistry::default(),
            private_sequences: BTreeMap::new(),
            model: None,
        })
    }
    /// Load only a precomputed release. No compile/fit/solve call is reachable here.
    pub fn configure_model(&mut self, engine: &mut Engine, release: ModelRelease) -> Result<()> {
        release.validate()?;
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        if let Some(active) = &engine.state().continuous {
            if mm_core::joint::controller::fingerprint(active)? != release.artifact_hash {
                return Err("resume release differs from WAL model".into());
            }
        } else {
            engine.install_continuous(release.artifact, release.risk_resources)?;
        }
        self.model = Some(ModelIngress {
            initial: release.initial,
            prior_evidence_hash: release.prior_evidence_hash,
            support: release.support,
            batch_labels: release.batch_labels,
            initial_flow: release.initial_flow,
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery,
        });
        Ok(())
    }
    pub fn private_ready(&self) -> bool {
        if self.binding.venue == Venue::Kraken {
            ["fills", "open_orders", "open_positions", "balances"]
                .iter()
                .all(|s| self.private_snapshots.contains(&format!("private/{s}")))
        } else {
            self.last_private_transport_ns != 0
        }
    }
    /// Derive health only from committed facts and proven transport state.
    /// This method never manufactures account reconciliation or posterior state.
    pub fn refresh_health(&self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        use mm_core::health::{FeedHealth, FeedStatus, SystemHealth};
        let state = engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("health ttl overflow")?;
        let received = |at: Option<u64>, deadline: Option<u64>| -> Result<FeedHealth> {
            let Some(at) = at else {
                return Ok(FeedHealth::missing());
            };
            if at > now_ns {
                return Err("health evidence from future".into());
            }
            let until = deadline.unwrap_or(at.checked_add(ttl).ok_or("health deadline overflow")?);
            Ok(FeedHealth {
                status: if now_ns < until {
                    FeedStatus::Healthy
                } else {
                    FeedStatus::Stale
                },
                reason: if now_ns < until {
                    None
                } else {
                    Some("evidence freshness expired".into())
                },
                last_receive_ns: Some(at),
                valid_until_ns: Some(until),
            })
        };
        let book = if let Some(reason) = &state.book.invalid {
            FeedHealth::invalid(reason.clone())
        } else {
            // A valid book stays current while the connection that carries
            // it is proven alive: a quiet market is not a stale book.
            received(
                Some(state.book.receive_ns.max(self.last_public_transport_ns)),
                None,
            )?
        };
        let reference = received(
            state
                .reference_price
                .as_ref()
                .zip(state.official_mark.as_ref())
                .map(|(r, m)| r.receive_ns.min(m.receive_ns)),
            None,
        )?;
        let private_invalid = state.halted.iter().find(|r| {
            matches!(
                r.as_str(),
                "private_evidence_invalid"
                    | "private_stream_gap"
                    | "private_sequence_unanchored"
                    | "private_connection_lost"
            )
        });
        let private = if let Some(reason) = private_invalid {
            FeedHealth::invalid(reason.clone())
        } else if self.private_ready() {
            received(Some(self.last_private_transport_ns), None)?
        } else {
            FeedHealth::missing()
        };
        let account = received(
            state.health.as_ref().map(|h| h.observed_ns),
            state.health.as_ref().map(|h| h.valid_until_ns),
        )?;
        let model = if let Some(reason) = state
            .model_fault
            .as_ref()
            .or(state.model_unavailable.as_ref())
        {
            FeedHealth::invalid(reason.clone())
        } else {
            received(
                state.continuous_time.map(|t| (t * 1e9).round() as u64),
                state.continuous.as_ref().map(|a| a.expires_ns),
            )?
        };
        let health = SystemHealth {
            book,
            trade: received(state.last_public_trade.as_ref().map(|t| t.receive_ns), None)?,
            reference,
            private,
            account,
            model,
        };
        if state.system_health.as_ref() != Some(&health) {
            engine.apply(Event::HealthSystem {
                health,
                receive_ns: now_ns,
            })?;
        }
        Ok(())
    }
    pub fn tick_model(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.refresh_health(engine, now_ns)?;
        self.observe_model(engine, None, now_ns)?;
        self.refresh_health(engine, now_ns)
    }
    fn observe_model(
        &self,
        engine: &mut Engine,
        signature: Option<&str>,
        now_ns: u64,
    ) -> Result<()> {
        let Some(config) = &self.model else {
            return Ok(());
        };
        if engine.state().model_fault.is_some() {
            return Ok(());
        }
        if config.recovery.is_none()
            && let Some(reason) = engine.state().model_unavailable.clone()
        {
            // No released recovery contract: an outage stays latched.
            engine.apply(Event::ModelFault { reason })?;
            return Ok(());
        }
        // Bootstrap lacks a book/reference/mark by construction. This is not a
        // likelihood event and must not initialize a fictional posterior.
        if let Some(h) = &engine.state().system_health {
            if !h.book.is_healthy(now_ns)
                || engine.state().reference_price.is_none()
                || engine.state().official_mark.is_none()
            {
                return Ok(());
            }
        } else if engine.state().book.invalid.is_some()
            || engine.state().reference_price.is_none()
            || engine.state().official_mark.is_none()
        {
            return Ok(());
        }
        let result = (|| -> Result<()> {
            // Admit the committed canonical state against the released support
            // domain before any observation label is emitted.
            config.support.check(engine.state())?;
            let received = observation_bridge::delivered(
                engine.state(),
                now_ns,
                &config.support,
                config.maximum_market_age_ns,
            )?;
            let artifact = engine
                .state()
                .continuous
                .as_ref()
                .ok_or("fixed model absent")?;
            if engine.state().continuous_state.is_none() {
                let initial = if config.recovery.is_some() {
                    artifact.rewarm(engine.state(), &config.initial, &received)?
                } else {
                    artifact.condition(engine.state(), &config.initial, &received)?
                };
                engine.apply(Event::ObservedPrior {
                    initial: Box::new(initial),
                    model_hash: mm_core::joint::controller::fingerprint(&artifact.model)?,
                    evidence_hash: config.prior_evidence_hash.clone(),
                    received: Box::new(received.clone()),
                    now_ns,
                })?;
            } else {
                let last = engine
                    .state()
                    .continuous_time
                    .ok_or("posterior time absent")?;
                if received.time <= last {
                    if signature.is_some() {
                        return Err("multiple model batches share a physical timestamp".into());
                    }
                    return Ok(());
                }
                let label = match signature {
                    Some(s) => config
                        .batch_labels
                        .get(s)
                        .ok_or("received batch outside released observation schema")?
                        .clone(),
                    None => None,
                };
                let flow_id = engine
                    .state()
                    .last_continuous
                    .as_ref()
                    .and_then(|p| match &p.decision.choice {
                        mm_core::joint::qvi::Choice::Wait(id) => Some(id.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| config.initial_flow.clone());
                engine.apply(Event::ContinuousEvidence {
                    flow_id,
                    label,
                    received: received.clone(),
                    options: config.support.propagation(),
                })?;
            }
            let id = engine
                .state()
                .commands
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("command id overflow")?;
            // A scheduler that cannot plan (e.g. halted with a pending order) is
            // not model evidence; the driver surfaces it on its own call.
            if matches!(
                engine.next_work(now_ns, id),
                Ok(Work::DecideContinuous { .. })
            ) && Self::warm(engine, config, now_ns)
            {
                engine.decide_continuous(received, now_ns)?;
            }
            Ok(())
        })();
        if let Err(reason) = result {
            match &config.recovery {
                None => {
                    engine.apply(Event::ModelFault { reason })?;
                }
                // Already unavailable: retried on later evidence, nothing to record.
                Some(_) if engine.state().continuous_state.is_none() => {}
                Some(policy) if engine.state().model_outages >= policy.maximum_rewarms => {
                    engine.apply(Event::ModelFault {
                        reason: format!("model outage bound exhausted: {reason}"),
                    })?;
                }
                Some(_) => {
                    engine.apply(Event::ModelUnavailable { reason, now_ns })?;
                }
            }
        }
        if let Some(policy) = &config.recovery
            && !Self::warm(engine, config, now_ns)
        {
            Self::cancel_resting(engine, policy, now_ns)?;
        }
        Ok(())
    }
    /// The posterior exists and has filtered for the released warm-up time.
    fn warm(engine: &Engine, config: &ModelIngress, now_ns: u64) -> bool {
        let Some(policy) = &config.recovery else {
            return true;
        };
        engine
            .state()
            .continuous_since_ns
            .and_then(|t| t.checked_add(policy.warmup_ns))
            .is_some_and(|t| now_ns >= t)
    }
    /// While the model cannot decide, resting quotes are withdrawn through the
    /// cancel lane. Only when the scheduler would otherwise ask the model, so
    /// reconciliation, deadman renewal and in-flight commands keep priority.
    fn cancel_resting(engine: &mut Engine, policy: &ModelRecovery, now_ns: u64) -> Result<()> {
        use mm_core::engine::CommandStatus;
        let state = engine.state();
        if state.commands.values().any(|c| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        }) || state.orders.values().all(|o| o.order.terminal)
        {
            return Ok(());
        }
        let id = state
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        if !matches!(
            engine.next_work(now_ns, id),
            Ok(Work::DecideContinuous { .. })
        ) {
            return Ok(());
        }
        // Pending order state must be reconciled first; emergency planning owns that.
        let Ok(plan) = engine.emergency_plan(id) else {
            return Ok(());
        };
        let commands: Vec<_> = plan
            .commands
            .into_iter()
            .filter(|c| matches!(c.action, mm_core::joint::control::Action::Cancel { .. }))
            .collect();
        if commands.is_empty() {
            return Ok(());
        }
        let expires_ns = now_ns
            .checked_add(policy.cancel_ttl_ns)
            .ok_or("cancel deadline overflow")?;
        // A refused cancel leaves core state unchanged and is retried next turn.
        let _ = engine.apply(Event::Prepare {
            plan: mm_core::joint::control::Plan { commands },
            now_ns,
            expires_ns,
        });
        Ok(())
    }
    /// All registered adapters, including synthetic sources, use this boundary.
    pub fn canonical(&mut self, engine: &mut Engine, frame: Frame, apply_ns: u64) -> Result<u64> {
        let repeated = engine
            .state()
            .source_sequences
            .get(&frame.source)
            .is_some_and(|(seq, hash)| *seq == frame.sequence && *hash == frame.evidence_hash);
        let signature = observation_bridge::batch_signature(&frame.facts);
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
        })?;
        if !repeated {
            self.refresh_health(engine, apply_ns)?;
            self.observe_model(engine, Some(&signature), apply_ns)?;
            self.refresh_health(engine, apply_ns)?;
        }
        Ok(sequence)
    }
    pub fn public(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
    ) -> Result<Option<u64>> {
        self.public_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn public_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<Option<u64>> {
        self.binding.bind_engine(engine)?;
        let mut next = self.market.clone();
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let committed = (|| {
            let Some(frame) = next.decode_canonical(raw, receive_ns, &engine.state().book)? else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(None);
            };
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when statistical observations are not supported. Do not
            // attach a placeholder ContinuousObservation without Delivered.
            // Commit adapter cursors only after the core accepts the frame.
            self.canonical(engine, frame, apply_ns).map(Some)
        })();
        match committed {
            // A frame without facts leaves the book unchanged but may still
            // advance adapter cursors (the Binance snapshot bridge).
            Ok(sequence) => {
                self.market = next;
                Ok(sequence)
            }
            Err(reason) => {
                self.last_public_transport_ns = previous;
                Err(reason)
            }
        }
    }
    pub fn private(&mut self, engine: &mut Engine, raw: &[u8], receive_ns: u64) -> Result<u64> {
        self.private_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn private_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        let result = self.private_inner(engine, raw, receive_ns, apply_ns);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    fn private_inner(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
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
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: receive_ns,
            exchange_time_ns: None,
            evidence_hash: evidence.evidence_hash,
            facts,
            delivered: None,
            continuous: None,
        };
        let mut seq = next.canonical(engine, frame, apply_ns)?;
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
        self.transport_at(engine, private, now_ns, now_ns)
    }
    pub fn transport_at(
        &mut self,
        engine: &mut Engine,
        private: bool,
        now_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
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
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(Frame {
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: now_ns,
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![],
                delivered: None,
                continuous: None,
            }),
            applied_ns: apply_ns,
        })?;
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
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source: source.into(),
            sequence,
            receive_ns: now_ns,
            wall_time_ns: now_ns,
            exchange_time_ns: None,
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
        self.observe_model(engine, Some("receipt"), engine.state().clock_ns)?;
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
            Work::Submit { command_id } => {
                let outcome = crate::execution::dispatch(
                    engine,
                    &self.binding,
                    command_id,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                self.observe_model(engine, Some("receipt"), clock.now_ns()?)?;
                Ok(Step::Sent(outcome))
            }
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
