use super::*;

impl State {
    pub fn model_cuts_verified(&self) -> bool {
        self.model_cuts_verified
    }

    pub fn control_cuts_verified(&self) -> bool {
        self.control_cuts_verified
    }

    /// The installed model binds the current instrument and money contract.
    pub(crate) fn check_model_contract(&self, model: &Model) -> Result<()> {
        let units = self.config.contract.units();
        model.execution.check_depth_units(units.tick, units.lot)?;
        if model.contract_sha256 != self.contract_identity()? {
            return Err("model money-contract identity does not match current contract".into());
        }
        if model.market.instrument != self.config.contract.identity.instrument {
            return Err("model belongs to another instrument".into());
        }
        Ok(())
    }
    /// The one constructor of a Value release (final design §6.2): the
    /// immutable `ControlSnapshot` that publishes `continuation`, solved by
    /// `local_continuation_from_facts` for `model` at this state's committed
    /// cut `evidence_through`, under this state's authorization. Model and Value are one compatible
    /// whole: the snapshot names `model` and is checked against it
    /// (`check_control_binding`) and against this cut's Funding domain
    /// (`check_inventory_funding`) before it is returned; nothing partial
    /// or defaulted is ever returned.
    ///
    /// Renewal is scheduled from measured solve and delivery time.
    pub fn control_snapshot(
        &self, model: &Model, continuation: Arc<crate::control::snapshot::LocalContinuation>,
        evidence_through: crate::control::model::Watermark,
    ) -> Result<ControlSnapshot> {
        // A value release is published at the cut it was solved at
        // (`ControlSnapshot::validate`). The exact settled flat policy has
        // no release and its continuation may be reused from an earlier
        // cut while it still applies: it is published now, inside that
        // continuation's validity, never at the earlier cut (a publication
        // must follow any withdrawal).
        let published_at_ns = if continuation.released.is_some() {
            continuation.valid_from_ns
        } else {
            self.clock_ns.max(continuation.valid_from_ns)
        };
        let valid_until_ns = continuation.valid_until_ns;
        let snapshot = ControlSnapshot {
            sha256_cache: Default::default(),
            schema_version: crate::control::snapshot::SNAPSHOT_SCHEMA_VERSION,
            model_sha256: model.sha256()?,
            market_scope_sha256: ControlSnapshot::market_scope(model)?,
            authorization_sha256: self.authorization_identity()?.to_owned(),
            valuation_cut_sha256: self.working_transition_cut()?,
            published_at_ns,
            valid_until_ns,
            review_at_ns: model.review_at_ns,
            evidence_through,
            continuation,
        };
        self.check_control_binding(model, &snapshot)?;
        self.check_inventory_funding(&snapshot, published_at_ns)?;
        Ok(snapshot)
    }

    /// The control snapshot binds the installed model and the authorization.
    pub(crate) fn check_control_contract(&self, snapshot: &ControlSnapshot) -> Result<()> {
        let model = self.model.as_ref().ok_or("control snapshot without an installed model")?;
        self.check_control_binding(model, snapshot)
    }
    pub(super) fn check_control_binding(&self, model: &Model, snapshot: &ControlSnapshot) -> Result<()> {
        snapshot.validate()?;
        let continuation = snapshot.continuation.as_ref();
        if let Some(table) = &continuation.released {
            table.validate_model_binding(model)?;
        }
        self.check_official_mark_risk_units(continuation)?;
        if let Some(response) = continuation.price_response() {
            if response.market_parameters_sha256 != model.market.parameters_sha256 {
                return Err("conditional price response belongs to another market parameter version".into());
            }
            let operator = response.operator(&model.market.parameters)?;
            if !operator.defect.is_finite() {
                return Err("conditional price response operator has no finite defect".into());
            }
        }
        if let Some(funding) = &continuation.funding_evidence
            && funding.disposal_cutoff_ns < funding.operating_end_ns
        {
            return Err("Unknown: the release's disposal ends before its valuation end".into());
        }
        if snapshot.model_sha256.as_str() != model.sha256()?
            || snapshot.market_scope_sha256 != ControlSnapshot::market_scope(model)?
        {
            return Err("control snapshot belongs to another model".into());
        }
        if snapshot.authorization_sha256
            != self.authorization_identity()?
        {
            return Err("control snapshot belongs to another authorization".into());
        }
        if snapshot.review_at_ns != model.review_at_ns {
            return Err("control snapshot carries a different model review watermark".into());
        }
        if !model.evidence_covered_by(&snapshot.evidence_through) {
            return Err("control snapshot does not cover the model evidence cut".into());
        }
        self.config.mandate.operating.as_ref()
            .ok_or("control snapshot without operating authorization")?;
        if continuation.market_parameters_sha256 != model.market.parameters_sha256
            || !continuation.covers_time(continuation.valid_from_ns)
        {
            return Err("control snapshot continuation coverage does not match the operating cut".into());
        }
        // Cache the identity on installation or recovery, before the first Live decision.
        snapshot.sha256()?;
        Ok(())
    }

    pub(super) fn check_official_mark_risk_units(&self, continuation: &crate::control::snapshot::LocalContinuation) -> Result<()> {
        if continuation.official_mark_risk.as_ref().is_some_and(|risk| risk.tick_atoms != self.config.contract.units().tick) {
            return Err("Unknown: Official Mark risk uses a different price tick".into());
        }
        Ok(())
    }

    /// A gap in the history the installed market memory reads: the
    /// aggregate trades that excite it (`Event::PublicTrade`). The depth,
    /// Mark and book-ticker streams carry no history into the memory: each
    /// consumer checks its own stream's current gap-free run
    /// (`has_current_depth_coverage`, `current_official_mark`,
    /// `current_book_ticker`), so a gap there degrades only what reads it
    /// and never retires the model epoch.
    pub fn has_model_input_gap(&self) -> bool {
        self.public_sources.get(crate::input::PublicStream::AggregateTrade.source())
            .is_some_and(crate::input::PublicCursor::identified_gap)
    }

    /// A gap in the depth stream the market covariates read now.
    pub(super) fn has_depth_gap(&self) -> bool {
        self.public_sources.get(crate::input::PublicStream::DepthDelta.source())
            .is_some_and(crate::input::PublicCursor::identified_gap)
    }

    /// Official eligibility and execution safety for a quote, rechecked at
    /// activation and send. Economic action selection belongs to the controller.
    pub(crate) fn check_model_available(&self) -> Result<()> {
        if let Some(reason) = self
            .model_fault
            .as_ref()
            .or(self.model_unavailable.as_ref())
        {
            return Err(format!("ModelUnavailable: {reason}"));
        }
        if self.has_model_input_gap()
        {
            return Err("ModelUnavailable: public trade history gap".into());
        }
        Ok(())
    }
}
