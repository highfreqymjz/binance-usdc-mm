use super::*;

impl State {
    /// Construct the inventory boundary directly from authoritative facts.
    /// A settled, unfunded flat lattice has exactly zero future trading wealth,
    /// quadratic variation and Funding under its only admissible policy.
    #[allow(clippy::too_many_arguments)]
    pub fn local_continuation_from_facts(
        &self, model: &Model, now_ns: u64, through: &crate::control::model::Watermark,
        inputs: crate::control::snapshot::ContinuationInputs,
        started: std::time::Instant,
        check_solver_resources: fn(usize) -> Result<()>,

    ) -> Result<(crate::control::snapshot::LocalContinuation, Option<ReleaseMetrics>)> {
        use crate::control::{
            inventory::{InventoryBoundary, InventoryFunding, ResourceLimitedWork},
            snapshot::LocalContinuation,
        };
        self.check_model_contract(model)?;
        through.validate()?;
        if now_ns != self.clock_ns || !model.evidence_covered_by(through) {
            return Err("Unknown: continuation must start at the committed account and model evidence cut".into());
        }
        let account = self.control_account_cut(now_ns)?;
        let (lattice, maximum_gross_lots) = self.continuation_domain_at(&account)?;
        let settled_flat = lattice == (0..=0) && self.confirmed_flat_disposal(now_ns);
        let end = if settled_flat {
            // No position, commands or transitions. Recheck the exact
            // zero domain at use; a statistical review cannot end it.
            u64::MAX
        } else {
            let end = inputs.funding.as_ref().map_err(Clone::clone)?.operating_end_ns;
            if end <= now_ns {
                return Err("Unknown: Funding valuation horizon has elapsed".into());
            }
            end
        };
        // The funded domain already requires a reconciled account at this cut.
        let valid_until_ns = end;
        if !settled_flat {
            let mark = inputs.official_mark.map_err(|reason| {
                format!("Unknown: inventory {}..={} lacks {reason}", lattice.start(), lattice.end())
            })?;
            let funding_scope = inputs.funding?;
            let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(now_ns)?;
            // Structural end only: the next official settlement window. The
            // clock proof's freshness does not end the valuation: the proof
            // is renewed, and each use maps the settlement again with the
            // current proof and requires its window inside the priced one
            // (`check_inventory_funding_at`), refusing only when it is not.
            // Forecast age is rechecked at use.
            let valid_until_ns = valid_until_ns.min(earliest_ns);
            let model_sha = model.sha256()?;
            let cut_sha = self.working_transition_cut()?;
            let authorization_sha = self.authorization_identity()?.to_owned();
            if !through.covers(&mark.through) {
                return Err("Unknown: continuation inputs exceed the committed evidence watermark".into());
            }
            if funding_scope.disposal_cutoff_ns < end {
                return Err("Unknown: horizon Funding evidence ends its disposal before the valuation end".into());
            }
            funding_scope.through.validate()?;
            if !through.covers(&funding_scope.through) || funding_scope.model_sha256 != model_sha
                || funding_scope.authorization_sha256 != authorization_sha
                || funding_scope.operating_cut_sha256 != cut_sha || funding_scope.operating_end_ns != end
                || !crate::control::model::is_sha256(&funding_scope.schedule_sha256)
            {
                return Err("Unknown: horizon Funding evidence does not match the valuation or operating horizon".into());
            }
            if funding_scope.first_excluded_earliest_ns <= end {
                return Err("Unknown: Funding calendar does not exclude another settlement through the operating end".into());
            }
            // Only a settlement-free operating and disposal interval can
            // roll forward, and only until the next possible settlement.
            let window_ns = funding_scope.disposal_cutoff_ns.saturating_sub(now_ns);
            let rolling_until_ns = (funding_scope.settlements.is_empty() && funding_scope.disposal.is_empty())
                .then(|| funding_scope.first_excluded_earliest_ns.saturating_sub(window_ns))
                .filter(|&until| until > now_ns);
            let valid_until_ns = match rolling_until_ns {
                Some(until) => until,
                None => valid_until_ns.min(funding_scope.valid_until_ns)
                    .min(funding_scope.settlements.last().map_or(end, |next| next.earliest_ns)),
            };
            if valid_until_ns <= now_ns {
                return Err("Unknown: continuation order or Funding evidence has expired".into());
            }
            // The compute deadline is where this cut's release could no
            // longer serve, less its measured delivery: for an absolute
            // release its applicability end, for a rolling one the end of
            // its calendar window. It is never T: a short economic horizon
            // is not a solve deadline, and a longer solve does not lengthen
            // the look-ahead. Memory admission and the work budget bound
            // the solve's resources independently.
            let solve_until_ns = valid_until_ns.saturating_sub(inputs.publication_reserve_ns);
            let mut work = ResourceLimitedWork::new(
                check_solver_resources, started,
                std::time::Duration::from_nanos(solve_until_ns.saturating_sub(now_ns)),
            )?;
            let funding = if end < earliest_ns {
                let expected = Self::no_settlement_schedule_sha(through, forecast, clock, (earliest_ns, latest_ns), end)?;
                if !funding_scope.settlements.is_empty() || funding_scope.first_excluded_earliest_ns != earliest_ns
                    || funding_scope.schedule_sha256 != expected
                {
                    return Err("Unknown: empty Funding horizon does not match the committed next settlement".into());
                }
                Vec::new()
            } else {
                let next = funding_scope.settlements.last()
                    .filter(|next| next.settlement_ms == forecast.next_funding_ms
                        && next.earliest_ns > now_ns && next.earliest_ns <= earliest_ns && next.latest_ns >= latest_ns)
                    .ok_or("Unknown: horizon Funding evidence lacks the next official settlement")?;
                let forecast_rate = forecast.rate_interval()?;
                if next.rate.lower > forecast_rate.lower || next.rate.upper < forecast_rate.upper {
                    return Err("Unknown: horizon Funding rate does not enclose the current forecast".into());
                }
                let count = funding_scope.settlements.len();
                work.check_deadline()?;
                work.reserve_memory(count.checked_mul(std::mem::size_of::<InventoryFunding>())
                    .ok_or("inventory allocation size overflow")?)?;
                let mut previous = None;
                let mut funding = Vec::with_capacity(count);
                for settlement in &funding_scope.settlements {
                    work.check_deadline()?;
                    if !crate::control::model::is_sha256(&settlement.rate_evidence_sha256) {
                        return Err("Unknown: a Funding settlement lacks independent signed rate evidence".into());
                    }
                    if settlement.earliest_ns <= now_ns || settlement.earliest_ns > settlement.latest_ns
                        || settlement.latest_ns > end
                        || previous.is_some_and(|time| settlement.latest_ns >= time)
                    {
                        return Err("Unknown: Funding windows must be disjoint, ordered and within the operating horizon".into());
                    }
                    previous = Some(settlement.earliest_ns);
                    let remaining = end.saturating_sub(settlement.latest_ns) as f64 / 1e9;
                    let earliest_remaining = end.saturating_sub(settlement.earliest_ns) as f64 / 1e9;
                    funding.push(InventoryFunding {
                        settlement_ms: settlement.settlement_ms,
                        earliest_ns: settlement.earliest_ns,
                        earliest_remaining_seconds: earliest_remaining,
                        settlement_ns: settlement.latest_ns,
                        remaining_seconds: remaining,
                        cash: Arc::clone(&settlement.cash),
                    });
                }
                funding
            };
            let boundary = InventoryBoundary {
                inventory_lattice: lattice, funding,
            };
            let (released, metrics) = self.bind_market(
                model, now_ns, end, (&account, &boundary.inventory_lattice),
                rolling_until_ns.is_some(), &mut work,
            )?;
            // Publication bookkeeping is independent of execution outcomes.
            work.reserve_memory(crate::joint::controller::FINGERPRINT_BUFFER_BYTES)?;
            let evidence_sha256 = crate::joint::controller::fingerprint(&(
                "continuation-facts-v12", through, &cut_sha, &mark,
                &funding_scope, &boundary, now_ns, valid_until_ns,
            ))?;
            let continuation = LocalContinuation {
                evidence_sha256, market_parameters_sha256: model.market.parameters_sha256.clone(),
                operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
                maximum_gross_lots,
                official_mark_risk: Some(mark), inventory_boundary: boundary,
                funding_evidence: Some(funding_scope),
                released: Some(released),
            };
            continuation.validate()?;
            self.check_official_mark_risk_units(&continuation)?;
            self.check_inventory_funding_at(&continuation, now_ns)?;
            return Ok((continuation, Some(metrics)));
        }
        // The exact flat policy has no event transitions and no
        // approximation error.
        let boundary = InventoryBoundary {
            inventory_lattice: 0..=0,
            funding: Vec::new(),
        };
        let continuation = LocalContinuation {
            evidence_sha256: crate::joint::controller::fingerprint(&(
                through, self.working_transition_cut()?, &model.market.parameters_sha256,
                &boundary, now_ns, valid_until_ns, end,
            ))?,
            market_parameters_sha256: model.market.parameters_sha256.clone(),
            operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
            maximum_gross_lots: 0,
            official_mark_risk: None, funding_evidence: None, inventory_boundary: boundary,
            released: None,
        };
        continuation.validate()?;
        self.check_inventory_funding_at(&continuation, now_ns)?;
        Ok((continuation, None))
    }

    fn bind_market(
        &self,model:&Model,now_ns:u64,operating_end_ns:u64,
        funded: (&ControlAccountCut, &std::ops::RangeInclusive<i64>),
        rolling:bool,
        work: &mut crate::control::inventory::ResourceLimitedWork,
    )->Result<(crate::control::publication::MarketBinding, ReleaseMetrics)>{
        use crate::control::publication;
        work.check_deadline()?;
        let market=self.market.as_deref().filter(|m|m.degraded.is_none()).ok_or("Unknown: market unavailable")?;
        let installed=self.model.as_deref().ok_or("Unknown: missing market basis")?;
        if !model.market.shares_memory_basis(&installed.market){return Err("Unknown: market basis changed".into())}
        let (cut, _)=self.control_inputs_at_lattice(model,market,now_ns,funded,None)?;
        if cut.economic_wealth.is_none_or(|v|v.lower<=0.) {return Err("Unknown: operating wealth".into())}
        let matured = market.calibration.paired(&model.market_basis_sha256()?);
        let table = publication::MarketBinding {
            rolling, start_ns: now_ns, operating_end_ns,
            external_touch: cut.touch.clone(), parameters: model.market.parameters_sha256.clone(),
        };
        table.validate()?;
        let bytes=std::mem::size_of_val(&table)+table.parameters.len();
        work.reserve_memory(bytes)?;
        Ok((table,ReleaseMetrics { binding_bytes: bytes, matured }))
    }
}
