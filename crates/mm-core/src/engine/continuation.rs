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
        release_solver_scratch: fn(u64),

    ) -> Result<(crate::control::snapshot::LocalContinuation, Option<ReleaseMetrics>)> {
        use crate::control::{
            inventory::{InventoryBoundary, InventoryFunding, SolverWork, reserve_solver_items},
            snapshot::{ContinuationApproximation, LocalContinuation},
        };
        self.check_model_contract(model)?;
        through.validate()?;
        if now_ns != self.clock_ns || !model.evidence_covered_by(through) {
            return Err("Unknown: continuation must start at the committed account and model evidence cut".into());
        }
        let (lattice, maximum_gross_lots) = self.funded_continuation_domain(now_ns)?;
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
        let remaining = end.checked_sub(now_ns).filter(|&duration| duration > 0)
            .ok_or("Unknown: continuation operating horizon has elapsed")? as f64 / 1e9;
        // The account is reconciled at this cut. Its refresh deadline is input
        // freshness: each use rechecks the current account against the priced
        // lattice and gross domain, so it does not end the continuation.
        self.reconciled(now_ns)?;
        let valid_until_ns = end;
        if !settled_flat {
            let mark = inputs.official_mark.map_err(|reason| {
                format!("Unknown: inventory {}..={} lacks {reason}", lattice.start(), lattice.end())
            })?;
            let funding_scope = inputs.funding?;
            let solver = inputs.solver;
            solver.validate()?;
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
                || funding_scope.valuation_cut_sha256 != cut_sha || funding_scope.operating_end_ns != end
                || !crate::control::model::is_sha256(&funding_scope.schedule_sha256)
            {
                return Err("Unknown: horizon Funding evidence does not match the valuation or operating horizon".into());
            }
            if funding_scope.first_excluded_earliest_ns <= end {
                return Err("Unknown: Funding calendar does not exclude another settlement through the operating end".into());
            }
            // Time-homogeneous release (A0, rolling remaining time): no
            // Funding settlement in (now, T_g], so rows, rewards and the
            // terminal do not depend on absolute time. Its values then
            // depend only on the remaining economic time, and every later
            // cut reads it at this cut's table time, with the same
            // look-ahead T − now, while the window it reads still ends
            // before the next settlement can start: until
            // earliest(next) − (T_g − now). The account, orders, Mark,
            // and proofs are the later cut's own, rechecked at each
            // use. Inside a calendar boundary the release stays absolute.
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
            let mut work = crate::control::inventory::ResourceLimitedWork::new(solver.maximum_solver_work, check_solver_resources, started, crate::control::inventory::ResourceLimitedWork::budget(now_ns, solve_until_ns))?
                .with_scratch_release(release_solver_scratch);
            if let Some(headroom) = inputs.memory_headroom {
                work = work.with_headroom(headroom);
            }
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
                // SettlementCash is a per-lot function with sparse overrides.
                // The signed schedule already owns it. Charge its actual
                // entries for validation, never the Cartesian inventory grid.
                let count = funding_scope.settlements.len();
                work.charge(count)?;
                reserve_solver_items::<InventoryFunding>(&mut work, count)?;
                let mut previous = None;
                let mut funding = Vec::with_capacity(count);
                for settlement in &funding_scope.settlements {
                    work.charge(settlement.cash.conditional_per_long_lot.len())?;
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
            // The commands the release's disposal may still need: through
            // its cutoff T_g, where the release stops valuing.
            let request_horizon_ms = funding_scope.disposal_cutoff_ns.checked_sub(now_ns)
                .ok_or("Unknown: disposal request horizon has elapsed")?.div_ceil(1_000_000);
            let maximum_command_attempts = self.config.requests.maximum_command_attempts(
                request_horizon_ms,
                clock.accounting_time_policy.ok_or("Unknown: request bound lacks its accounting-time policy")?,
            )?;
            let boundary = InventoryBoundary {
                inventory_lattice: lattice.clone(), funding,
                maximum_solver_work: solver.maximum_solver_work,
                maximum_command_attempts,
            };
            // An expiring release has no authority to switch the exit tier.
            let rolling = rolling_until_ns.is_some();
            let (released, solve) = self.release_from_facts(
                model, now_ns, end,
                // A rolling release's switch horizon H is economic, inside
                // (now, T]; only an absolute one is cut at its validity.
                if rolling { end } else { valid_until_ns },
                rolling, &mut work,
            )?;
            let valid_until_ns = if rolling { valid_until_ns } else { valid_until_ns.min(released.bridge_ns) };
            if valid_until_ns <= now_ns {
                return Err("Unknown: the release's selected horizon ends at the continuation's cut".into());
            }
            // Publication bookkeeping is independent of execution outcomes.
            let states = released.observations.max(1);
            work.reserve_memory(crate::joint::controller::FINGERPRINT_BUFFER_BYTES)?;
            let solve_bytes_per_state = work.peak_bytes() as f64 / states as f64;
            let evidence_sha256 = crate::joint::controller::fingerprint(&(
                "continuation-facts-v9", through, &cut_sha, &mark,
                &funding_scope, &boundary, now_ns, valid_until_ns,
            ))?;
            let continuation = LocalContinuation {
                evidence_sha256, market_parameters_sha256: model.market.parameters_sha256.clone(),
                operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
                maximum_remaining_seconds: remaining, maximum_gross_lots, maximum_order_portfolio_lots: maximum_gross_lots,
                approximation: ContinuationApproximation::Released,
                official_mark_risk: Some(mark), inventory_boundary: boundary,
                funding_evidence: Some(funding_scope),
                released: Some(released),
                solve_bytes_per_state: Some(solve_bytes_per_state),
            };
            continuation.validate()?;
            self.check_official_mark_risk_units(&continuation)?;
            self.check_inventory_funding_at(&continuation, now_ns)?;
            return Ok((continuation, Some(solve)));
        }
        // The exact flat policy has no event transitions and no
        // approximation error.
        let boundary = InventoryBoundary {
            inventory_lattice: 0..=0,
            maximum_solver_work: usize::MAX,
            maximum_command_attempts: 0,
            funding: Vec::new(),
        };
        let continuation = LocalContinuation {
            evidence_sha256: crate::joint::controller::fingerprint(&(
                through, self.working_transition_cut()?, &model.market.parameters_sha256,
                &boundary, now_ns, valid_until_ns, end,
            ))?,
            market_parameters_sha256: model.market.parameters_sha256.clone(),
            operating_end_ns: end, valid_from_ns: now_ns, valid_until_ns,
            maximum_remaining_seconds: remaining, maximum_gross_lots: 0, maximum_order_portfolio_lots: 0,
            approximation: ContinuationApproximation::ExactSettledFlat,
            official_mark_risk: None, funding_evidence: None, inventory_boundary: boundary,
            released: None, solve_bytes_per_state: None,
        };
        continuation.validate()?;
        self.check_inventory_funding_at(&continuation, now_ns)?;
        Ok((continuation, None))
    }

    fn release_from_facts(
        &self,model:&Model,now_ns:u64,operating_end_ns:u64,valid_until_ns:u64,rolling:bool,
        work:&mut dyn crate::control::inventory::SolverWork,
    )->Result<(crate::control::publication::SurfaceBinding, ReleaseMetrics)>{
        use crate::control::publication;
        work.charge(1)?;
        let market=self.market.as_deref().filter(|m|m.degraded.is_none()).ok_or("Unknown: market unavailable")?;
        let installed=self.model.as_deref().ok_or("Unknown: missing market basis")?;
        if !model.market.shares_memory_basis(&installed.market){return Err("Unknown: market basis changed".into())}
        let account=self.control_account_cut(now_ns)?;
        let (cut, _)=self.control_inputs_for_model(model,market,now_ns,&account,None)?;
        if cut.economic_wealth.is_none_or(|v|v.lower<=0.) {return Err("Unknown: operating wealth".into())}
        let bridge_ns=valid_until_ns.min(operating_end_ns);
        let observations=self.surface.len();
        let table=publication::SurfaceBinding{rolling,start_ns:now_ns,operating_end_ns,bridge_ns,
            valuation_touch:cut.touch.clone(),parameters:model.market.parameters_sha256.clone(),observations};
        table.validate()?;
        let bytes=std::mem::size_of_val(&table)+table.parameters.len();
        work.reserve_memory(bytes)?;
        Ok((table,ReleaseMetrics{observations,parameter_bytes:bytes,matured:self.surface.matured,interrupted:self.surface.dropped}))
    }
}
