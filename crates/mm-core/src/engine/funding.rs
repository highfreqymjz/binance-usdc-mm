use super::*;

impl State {
    /// Tie the next published settlement to the current official forecast.
    /// The schedule encloses the cash over the whole certified mark domain.
    pub fn check_inventory_funding(&self, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.check_inventory_funding_at(control.continuation.as_ref(), now_ns)
    }

    pub(super) fn check_inventory_funding_current(
        &self, control: &ControlSnapshot, now_ns: u64,
    ) -> Result<()> {
        let continuation = control.continuation.as_ref();
        if matches!(&continuation.approximation,
            crate::control::snapshot::ContinuationApproximation::ExactSettledFlat)
        {
            return if continuation.inventory_boundary.funding.is_empty() {
                Ok(())
            } else {
                Err("exact settled flat policy must have no Funding nodes".into())
            };
        }
        self.check_funding_domain(continuation, now_ns).map(|_| ())
    }

    pub fn current_inventory_funding(&self, now_ns: u64)
        -> Result<(&crate::facts::FundingForecast, &crate::input::AuthorityObservation, (u64, u64))>
    {
        let forecast = self.funding_forecast.as_ref()
            .ok_or("Unknown: Funding forecast unavailable at the decision cut")?;
        let (mark, source) = self.mark_source()
            .ok_or("Unknown: Funding requires the current Mark stream update")?;
        if forecast.receive_ns != mark.receive_ns || source.native_sequence != Some(forecast.event_ms) {
            return Err("Unknown: Funding forecast belongs to another Mark stream update".into());
        }
        let clock = self.current_exchange_clock(now_ns)
            .ok_or("Unknown: Funding requires a current official clock proof")?;
        if Self::mark_deadline(mark, source, clock, now_ns).is_none() {
            return Err("Unknown: Funding forecast outside source or receive freshness".into());
        }
        let bounds = clock.exchange_clock_bounds_ns(forecast.next_funding_ms)
            .ok_or("Unknown: Funding settlement clock is unbounded")?;
        if bounds.0 <= now_ns {
            return Err("Unknown: the next Funding settlement may already have occurred".into());
        }
        Ok((forecast, clock, bounds))
    }

    pub(super) fn no_settlement_schedule_sha(
        through: &crate::control::model::Watermark, forecast: &crate::facts::FundingForecast,
        clock: &crate::input::AuthorityObservation, next_window_ns: (u64, u64), operating_end_ns: u64,
    ) -> Result<String> {
        crate::joint::controller::fingerprint(&(
            "funding-before-next-official-settlement-v3", through, forecast, clock, next_window_ns, operating_end_ns,
        ))
    }

    /// The Funding calendar of the valuation (final design §10, §4): every
    /// regular settlement before the valuation end with a point law and a
    /// support (`predictions`, in settlement order, the first the venue's
    /// next settlement), mapped to the local clock by the current official
    /// clock proof. An unpriced settlement before or at the valuation
    /// end leaves the horizon unidentified. The clock proof maps the
    /// calendar but does not end it: its validity bounds the published
    /// control's applicability (`valid_until_ns`), not the valuation.
    pub fn funding_horizon_from_facts(
        &self, model: &Model, through: &crate::control::model::Watermark,
        predictions: impl Iterator<Item = crate::facts::LocalFundingPrediction>,
    ) -> Result<crate::control::snapshot::HorizonFundingEvidence> {
        let now_ns = self.clock_ns;
        self.reconciled(now_ns)?;
        // A measured operating cycle and the first uncovered settlement
        // narrow this ceiling. A model review does not end operation.
        let mut operating_end_ns = u64::MAX;
        if now_ns == u64::MAX || !model.evidence_covered_by(through) {
            return Err("Funding valuation on a live horizon at a committed model evidence cut".into());
        }
        let history = self.funding_history.as_ref().filter(|history| history.complete)
            .ok_or("complete Funding settlement history")?;
        let (forecast, clock, (earliest_ns, latest_ns)) = self.current_inventory_funding(now_ns)
            .map_err(|reason| reason.strip_prefix("Unknown: ").unwrap_or(&reason).to_owned())?;
        // Size a finite disposal interval for the funded continuation,
        // including inventory created by fills of candidate orders.
        // The measured sweep law sizes the work;
        // residual inventory still needs the terminal cash certificate.
        let (lattice, _) = self.funded_continuation_domain(now_ns)?;
        let lots = lattice.start().unsigned_abs().max(lattice.end().unsigned_abs()).max(1);
        let units = self.config.contract.units();
        model.execution.check_depth_units(units.tick, units.lot)?;
        let rounds = model.execution.disposal_depth.as_ref().into_iter()
            .flat_map(|depth| depth.sides.iter().flatten())
            .map(|side| side.capped_mean(lots))
            .filter(|amount| amount.is_finite() && *amount > 0.0)
            .map(|amount| (lots as f64 / amount).ceil())
            .fold(1.0_f64, f64::max);
        let policy = clock.accounting_time_policy.ok_or("Unknown: disposal lacks a request clock")?;
        let command_seconds = |op: usize| model.execution.confirmation_latency.as_ref()
            .and_then(|law| law.answered[op].last().map(|last|
                last.seconds + (1.0 - last.point).max(0.0) * law.answered_tail_seconds[op].unwrap_or(0.0)))
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(policy.timeout_ms as f64 / 1000.0);
        let disposal_ns = ((command_seconds(1) + rounds * command_seconds(0)) * 1e9).ceil() as u64;
        // One ordinary post/cancel cycle, common to every action at this cut.
        // Without measured response support retain the evidence ceiling.
        // Solve latency affects renewal scheduling only.
        if let Some(law) = model.execution.confirmation_latency.as_ref()
            && let (Some(post), Some(cancel)) = (law.answered[0].last(), law.answered[1].last())
        {
            // Only completed resting tracks contribute to both numerator
            // and denominator. Never divide all fill packets by closed exposure.
            let residence = resting_window(&model.execution.evidence);
            let cycle_ns = ((post.seconds + residence + cancel.seconds) * 1e9).ceil();
            if cycle_ns.is_finite() && cycle_ns > 0.0 {
                operating_end_ns = operating_end_ns.min(now_ns.saturating_add(cycle_ns as u64));
            }
        }
        let target = operating_end_ns.saturating_add(disposal_ns);
        let cadence = history.following_regular_settlement_ms(forecast.next_funding_ms)
            .map(|following| following - forecast.next_funding_ms);
        let mut calendar = Vec::<crate::control::snapshot::HorizonFundingSettlement>::new();
        let mut window = (earliest_ns, latest_ns);
        // Never construct a calendar which check_funding_domain cannot
        // verify. Without a cadence even the first priced node would
        // require an unproven successor. Keep disposal before that node.
        let (cutoff_ns, after_disposal) = 'calendar: {
            let Some(cadence) = cadence else {
                let end = earliest_ns.checked_sub(1).ok_or("Funding calendar underflow")?;
                operating_end_ns = operating_end_ns.min(end);
                break 'calendar (target.min(end), earliest_ns);
            };
            // Request each supported node at most once. The terminal
            // None identifies the first settlement outside cash evidence.
            for (index, prediction) in predictions.map(Some).chain(std::iter::once(None)).enumerate() {
                let steps = index as u64;
                if steps > 0 {
                    let target_ms = forecast.next_funding_ms.checked_add(steps.checked_mul(cadence).ok_or("Funding calendar overflow")?)
                        .ok_or("Funding calendar overflow")?;
                    window = clock.exchange_clock_bounds_ns(target_ms)
                        .filter(|&(earliest, _)| earliest > calendar.last().map_or(0, |previous| previous.latest_ns))
                        .ok_or("following Funding settlement clock is unbounded or overlapping")?;
                }
                if window.0 > operating_end_ns && window.1 > target {
                    break 'calendar (target.min(window.0.saturating_sub(1)), window.0);
                }
                if window.0 <= operating_end_ns && window.1 > operating_end_ns {
                    operating_end_ns = window.0.saturating_sub(1);
                    break 'calendar (operating_end_ns, window.0);
                }
                let target_ms = forecast.next_funding_ms.checked_add(steps.checked_mul(cadence).ok_or("Funding calendar overflow")?)
                    .ok_or("Funding calendar overflow")?;
                let Some(prediction) = prediction.filter(|prediction| prediction.target_ms == target_ms
                    && crate::control::model::is_sha256(&prediction.evidence_sha256))
                else {
                    // The first settlement without cash evidence: the
                    // valuation ends strictly before it can occur.
                    let cutoff = window.0.checked_sub(1).ok_or("Funding calendar underflow")?;
                    operating_end_ns = operating_end_ns.min(cutoff);
                    break 'calendar (cutoff, window.0);
                };
                prediction.rate.validate()?;
                prediction.cash.validate()?;
                if !prediction.rate.contains(prediction.point_rate) {
                    return Err("Funding point rate outside its prediction support".into());
                }
                // The next settlement's support also holds the venue's current
                // forecast, which each use checks against it.
                let rate = if steps == 0 { prediction.rate.hull(forecast.rate_interval()?) } else { prediction.rate };
                let settlement = crate::control::snapshot::HorizonFundingSettlement {
                    settlement_ms: target_ms,
                    earliest_ns: window.0, latest_ns: window.1, rate,
                    point_rate: prediction.point_rate,
                    cash: prediction.cash,
                    point_data_weight: prediction.point_data_weight,
                    rate_evidence_sha256: prediction.evidence_sha256,
                };
                calendar.push(settlement);
            }
            unreachable!("the Funding calendar ends at the first settlement without evidence")
        };
        // At the Funding boundary T sits a measured disposal before T_g so the
        // disposal propagates over [T, T_g] inside priced evidence, and never
        // inside a settlement whose order against T is unresolved. The
        // settlements are then split again at that T.
        if cutoff_ns.saturating_sub(operating_end_ns) < disposal_ns {
            operating_end_ns = cutoff_ns.saturating_sub(disposal_ns);
            // Windows are strictly disjoint. Moving before a straddling
            // window cannot enter an earlier window.
            let split = calendar.partition_point(|s| s.latest_ns <= operating_end_ns);
            if let Some(next) = calendar.get(split).filter(|s| s.earliest_ns <= operating_end_ns) {
                operating_end_ns = next.earliest_ns.saturating_sub(1);
            }
        }
        if operating_end_ns <= now_ns || cutoff_ns < operating_end_ns {
            return Err("Unknown: Funding evidence does not reach the valuation end".into());
        }
        // Split once at the final T. Both serialized schedules are latest first.
        let split = calendar.partition_point(|s| s.latest_ns <= operating_end_ns);
        let mut disposal = calendar.split_off(split);
        let first_excluded = disposal.first().map_or(after_disposal, |s| s.earliest_ns);
        let mut settlements = calendar;
        settlements.reverse();
        disposal.reverse();
        if first_excluded <= operating_end_ns {
            return Err("Unknown: Funding calendar has an excluded settlement through the authorized operating end".into());
        }
        // The forecast is fresh here and is checked again at every use
        // against the priced settlement window and rate.
        Ok(crate::control::snapshot::HorizonFundingEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: self.authorization_identity()?.to_owned(),
            schedule_sha256: if settlements.is_empty() {
                Self::no_settlement_schedule_sha(through, forecast, clock, (earliest_ns, latest_ns), operating_end_ns)?
            } else {
                crate::joint::controller::fingerprint(&("local-regular-funding-calendar-v4", through,
                    &self.funding_history, forecast, clock, &settlements, first_excluded, operating_end_ns))?
            },
            first_excluded_earliest_ns: first_excluded,
            valuation_cut_sha256: self.working_transition_cut()?,
            operating_end_ns,
            valid_until_ns: operating_end_ns,
            settlements,
            disposal_cutoff_ns: cutoff_ns,
            disposal,
            after_disposal_earliest_ns: after_disposal,
        })
    }


    pub(super) fn check_inventory_funding_at(
        &self,
        continuation: &crate::control::snapshot::LocalContinuation,
        now_ns: u64,
    ) -> Result<()> {
        let boundary = &continuation.inventory_boundary;
        if matches!(&continuation.approximation, crate::control::snapshot::ContinuationApproximation::ExactSettledFlat) {
            if !boundary.funding.is_empty() {
                return Err("exact settled flat policy must have no Funding nodes".into());
            }
            return Ok(());
        }
        let (forecast, _, (earliest_ns, latest_ns)) =
            self.check_funding_domain(continuation, now_ns)?;
        // InventoryBoundary validates strictly decreasing settlement times.
        let next = boundary.funding.iter().rev().find(|cash| cash.settlement_ns > now_ns);
        if earliest_ns > continuation.operating_end_ns {
            if next.is_some() { return Err("Unknown: published Funding precedes the official next settlement".into()); }
            return Ok(());
        }
        // The published node is the official next settlement. Its cash is
        // the signed evidence's per-lot function (`SettlementCash::at`),
        // checked against that evidence when the snapshot is validated, and
        // the release prices it at each state's own Official Mark
        // (`physical_funding_successor`): no PRICE_FILTER bound stands in
        // for the future Mark, and no inventory coverage is required.
        next.filter(|cash| cash.settlement_ms == forecast.next_funding_ms
            && cash.earliest_ns > now_ns && cash.earliest_ns <= earliest_ns
            && cash.settlement_ns >= latest_ns)
            .ok_or("Unknown: inventory continuation lacks the next Funding boundary")?;
        Ok(())
    }

    fn check_funding_domain(
        &self,
        continuation: &crate::control::snapshot::LocalContinuation,
        now_ns: u64,
    ) -> Result<(
        &crate::facts::FundingForecast,
        &crate::input::AuthorityObservation,
        (u64, u64),
    )> {
        let history = self.funding_history.as_ref()
            .ok_or("Unknown: Funding history evidence unavailable")?;
        if !history.complete {
            return Err("Unknown: Funding history evidence is incomplete".into());
        }
        let (forecast, clock, window) = self.current_inventory_funding(now_ns)?;
        let scope = continuation.funding_evidence.as_ref()
            .ok_or("Unknown: inventory continuation lacks horizon Funding evidence")?;
        // A rolling release is read at its table time: the current next
        // window, moved back by how far this cut lies after it, must still
        // fall outside the calendar window the release priced (none).
        let shift = continuation.calendar_shift_ns(now_ns);
        if shift > 0 && !(scope.settlements.is_empty() && scope.disposal.is_empty()) {
            return Err("Unknown: a calendar-conditioned release is read only at absolute times".into());
        }
        let window = (window.0.saturating_sub(shift), window.1.saturating_sub(shift));
        if !crate::control::model::is_sha256(&scope.schedule_sha256) {
            return Err("Unknown: horizon Funding evidence lacks its schedule identity".into());
        }
        // The priced calendar is the applicability domain. A newer forecast
        // or clock proof applies while the next official window lies inside
        // the priced window and its rate inside the priced signed rate.
        // Settlements are priced latest first; the last one is the next.
        let regular_cadence = || history.following_regular_settlement_ms(forecast.next_funding_ms)
            .map(|following_ms| following_ms - forecast.next_funding_ms)
            .ok_or("Unknown: regular Funding calendar lacks a verified settlement interval");
        let (mut settlement_ms, mut settlement_window) = match scope.settlements.split_last() {
            None => (forecast.next_funding_ms, window),
            Some((next, later)) => {
                if next.settlement_ms != forecast.next_funding_ms
                    || window.0 < next.earliest_ns || window.1 > next.latest_ns
                {
                    return Err("Unknown: the next official Funding window left the priced settlement window".into());
                }
                let rate = forecast.rate_interval()?;
                if rate.lower < next.rate.lower || rate.upper > next.rate.upper {
                    return Err("Unknown: the current Funding forecast left the priced settlement rate".into());
                }
                let cadence = regular_cadence()?;
                // Each later priced settlement is the regular one its place
                // in the calendar names, on the current clock.
                for (steps, priced) in later.iter().rev().enumerate() {
                    let at = (steps as u64 + 1).checked_mul(cadence)
                        .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                        .ok_or("Unknown: Funding calendar overflow")?;
                    let (earliest, latest) = clock.exchange_clock_bounds_ns(at)
                        .ok_or("Unknown: a priced Funding settlement clock is unbounded")?;
                    if priced.settlement_ms != at || earliest < priced.earliest_ns || latest > priced.latest_ns {
                        return Err("Unknown: a later official Funding window left its priced settlement window".into());
                    }
                }
                let after = (scope.settlements.len() as u64).checked_mul(cadence)
                    .and_then(|offset| forecast.next_funding_ms.checked_add(offset))
                    .ok_or("Unknown: Funding calendar overflow")?;
                let excluded = clock.exchange_clock_bounds_ns(after)
                    .filter(|&(earliest, _)| earliest > scope.settlements[0].latest_ns)
                    .ok_or("Unknown: following Funding settlement clock is unbounded or overlapping")?;
                (after, excluded)
            }
        };
        if settlement_window.0 <= scope.operating_end_ns {
            return Err("Unknown: an unpriced Funding settlement may start before the operating end".into());
        }
        // The release's disposal settlements (T, T_g], earliest first, then
        // the first it bounds without applying at the terminal closeout.
        for priced in scope.disposal.iter().rev() {
            if priced.settlement_ms != settlement_ms
                || settlement_window.0 < priced.earliest_ns || settlement_window.1 > priced.latest_ns
            {
                return Err("Unknown: the official Funding calendar left the priced disposal settlement window".into());
            }
            if settlement_ms == forecast.next_funding_ms {
                let rate = forecast.rate_interval()?;
                if rate.lower < priced.rate.lower || rate.upper > priced.rate.upper {
                    return Err("Unknown: the current Funding forecast left the priced disposal settlement rate".into());
                }
            }
            settlement_ms = settlement_ms.checked_add(regular_cadence()?)
                .ok_or("Unknown: disposal Funding calendar overflow")?;
            settlement_window = clock.exchange_clock_bounds_ns(settlement_ms)
                .filter(|&(earliest, _)| earliest > priced.latest_ns)
                .ok_or("Unknown: following disposal Funding settlement clock is unbounded or overlapping")?;
        }
        // The clock may tighten or move forward without changing any
        // priced cash. Compare in table time, including the rolling shift.
        // Never move an excluded window into (T, T_g] or weaken a bound
        // already relied upon by a terminal certificate within that interval.
        if settlement_window.0 <= scope.disposal_cutoff_ns
            && settlement_window.0 < scope.after_disposal_earliest_ns
        {
            return Err("Unknown: an unpriced Funding settlement entered the disposal horizon".into());
        }
        Ok((forecast, clock, window))
    }
}
