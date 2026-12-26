use super::*;

impl State {
    pub(super) fn interrupt_observation(&mut self, reason: &str) -> Result<()> {
        if self.model.is_some() && self.market.is_some() && self.model_unavailable.is_none() {
            self.apply_inner(&Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: self.clock_ns,
            })?;
        }
        Ok(())
    }
    pub fn last_service_commit(&self) -> Option<&str> {
        self.service_identity.as_ref().map(|id| id.source_commit.as_str())
            .or(self.previous_source_commit.as_deref())
    }

    pub fn new(mut config: Config) -> Result<Self> {
        // Genesis has no reconciled closing WAL anchor.
        config.volume_progress = None;
        config.contract.validate()?;
        config.mandate.validate()?;
        // The strategy ledger records self-financing gains and losses only.
        // Account equity and operating capital come from reconciled exchange
        // facts of the dedicated account.
        let ledger = Ledger::with_contract(&config.contract)?;
        let requests = config.requests.clone();
        let safety = crate::safety::Safety::new(config.safety_policy.clone())?;
        let book = crate::facts::Book::new(*config.contract.units())?;
        let feedback_cancel_ttl_ns = config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("protective cancel lifetime overflow")?;
        Ok(Self {
            service_stop: None,
            previous_service_stop: None,
            service_identity: None,
            previous_source_commit: None,
            source_epochs: Default::default(),
            public_sources: imbl::OrdMap::new(),
            funding_forecast: None,
            funding_history: None,
            authority_sources: BTreeMap::new(),
            authority_faults: BTreeMap::new(),
            official_mark: None,
            reference_price: None,
            model_fault: None,
            model_unavailable: None,
            replacement_market: None,
            model_outages: 0,
            model_since_ns: None,
            carried_memory: None,
            public_prints: PublicPrints {
                replay: Default::default(),
                depth_packet: None, trade_distance: None, touch_history:Default::default(),
                from_sequence: 0,
                trades: imbl::Vector::new(),
            },
            last_service_id: 0,
            services: imbl::OrdMap::new(),
            adapter_binding: None,
            config: Arc::new(config),
            contract_identity: OnceLock::new(),
            authorization_identity: OnceLock::new(),
            complete_mandate: OnceLock::new(),
            ledger,
            book,
            orders: imbl::OrdMap::new(),
            order_indexes: OnceLock::from(OrderIndexes::default()),
            own_displayed: OnceLock::from(Ok(OwnDisplayedIndex::default())),
            execution_signature_cache: OnceLock::new(),
            economic_observation_cache: OnceLock::new(),
            working_transition_cut_cache: OnceLock::new(),
            maker_funding: MakerFunding::default(),
            terminal_reports: imbl::OrdMap::new(),
            settled_reports: Default::default(),
            settled_native_terminals: Vec::new(),
            unsettled_terminal_ids: OnceLock::from(imbl::OrdSet::new()),
            commands: imbl::OrdMap::new(),
            identity_watermarks: IdentityWatermarks::default(),
            learning_origin: None,
            pending_command_index: OnceLock::from(PendingCommandIndex::default()),
            health: None,
            booked: None,
            system_health: None,
            calibration_index_budget: None,
            model: None,
            market: None,
            realized: Default::default(),
            execution: Default::default(),
            execution_inputs: None,
            market_inputs: None,
            control: None,
            model_cuts_verified: false,
            control_cuts_verified: false,
            market_cut_receipt: None,
            previous_market_cut_receipt: None,
            control_withdrawn_through_ns: None,
            last_decision: None,
            maker_valid_until_ns: [None;2],
            delivery: Default::default(),
            pair_withdrawals: Default::default(),
            feedback_cancel_ttl_ns,
            protective_cancel_ttl_ns: None,
            protection_reason: None,
            model_epoch: 0,
            model_install: None,
            safety,
            venue_sweep: VenueSweep::default(),
            halted: BTreeSet::from(["reconciliation_required".into()]),
            sequence: 0,
            clock_ns: 0,
            source_sequences: imbl::OrdMap::new(),
            source_receive_ns: imbl::OrdMap::new(),
            recovery: None,
            handback_sequence: None,
            operating_opening: None,
            operating_ledger: Default::default(),
            transport_evidence: imbl::OrdMap::new(),
            requests,
            last_public_trade: None,
            last_ticker: None,
            position_confirmed: false,
            reduce_halts: BTreeSet::new(),
            last_reduce_refusal: None,
            spell: Default::default(),
            service_through_ms: [None; 2],
        })
    }

    pub(super) fn contract_identity(&self) -> Result<&str> {
        if self.contract_identity.get().is_none() {
            let identity = crate::joint::controller::fingerprint(&self.config.contract)?;
            let _ = self.contract_identity.set(identity);
        }
        Ok(self.contract_identity.get().expect("contract identity initialized"))
    }

    pub(super) fn authorization_identity(&self) -> Result<&str> {
        if self.authorization_identity.get().is_none() {
            let identity = crate::joint::controller::fingerprint(&self.config.mandate)?;
            let _ = self.authorization_identity.set(identity);
        }
        Ok(self.authorization_identity.get().expect("authorization identity initialized"))
    }

    pub(super) fn check_complete_mandate(&self) -> Result<()> {
        if self.complete_mandate.get().is_none() {
            let result = self.config.mandate.complete().map_err(|reason| reason.to_string());
            let _ = self.complete_mandate.set(result);
        }
        self.complete_mandate
            .get()
            .expect("mandate validation initialized")
            .clone()
            .map_err(Into::into)
    }

    pub(super) fn clock(&mut self, now: u64) -> Result<()> {
        if now < self.clock_ns {
            return Err("core monotonic clock regression".into());
        }
        self.clock_ns = now;
        Ok(())
    }
    /// Query canonical exchange identity before mutating parser or model state.
    /// Transport retransmission is not another statistical observation.
    pub fn public_reconstruction(&self, frame: &crate::input::Frame) -> Result<bool> {
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(observation) = fact
                && let Some(cursor) = self.public_sources.get(&frame.source)
            {
                return Ok(cursor.duplicate(observation)? && cursor.reconstructs_depth(observation));
            }
        }
        Ok(false)
    }
    pub fn public_duplicate(&self, frame: &crate::input::Frame) -> Result<bool> {
        frame.validate()?;
        if frame.identity != self.config.contract.identity {
            return Err("input belongs to another account/product".into());
        }
        self.public_seen(frame)
    }
    /// `public_duplicate` of a frame already validated for this instrument.
    pub(super) fn public_seen(&self, frame: &crate::input::Frame) -> Result<bool> {
        if let Some(epoch) = self.source_epochs.get(&frame.source) {
            if frame.epoch < *epoch {
                return Err("canonical source epoch regression".into());
            }
            if frame.epoch != *epoch
                && self
                    .source_sequences
                    .get(&frame.source)
                    .is_some_and(|(sequence, _)| *sequence == frame.sequence)
            {
                return Err("canonical sequence reused across source epochs".into());
            }
        }
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(observation) = fact {
                return self
                    .public_sources
                    .get(&frame.source)
                    .map_or(Ok(false), |cursor| {
                        Ok(cursor.duplicate(observation)?
                            && !cursor.reconstructs_depth(observation))
                    });
            }
        }
        Ok(false)
    }
}
