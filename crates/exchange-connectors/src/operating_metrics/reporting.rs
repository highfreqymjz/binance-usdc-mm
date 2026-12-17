use super::*;

impl OperatingMetrics {
    /// What is read from the state and the host now, once for every summary:
    /// levels, the wealth and the resource counters.
    fn now(&self, state: &State, log: &RunLog) -> Now {
        let mut levels = vec![
            ("position_lots", i128::from(state.ledger.position)),
            ("effects_awaiting", self.awaiting_effect.len() as i128),
            ("roles_awaiting", self.pending_roles.len() as i128),
            ("roles_spilled", self.pending_roles.spilled() as i128),
            // The ledger books only inside an open operating period.
            (
                "ledger_projecting",
                i128::from(state.operating_opening.is_some() && state.operating_ledger.closing.is_none()),
            ),
        ];
        // The exchange clock apart from the local one (#408): the
        // `server − local` offset interval of the clock proof in force (ms;
        // `GET /fapi/v1/time`), kept apart from the delays measured on the
        // local clock. Absent without a proof.
        if let Some((lower, upper)) = state.authority_sources.get("/fapi/v1/time")
            .and_then(|proof| proof.clock_offset_ms)
        {
            levels.push(("server_clock_offset_lower_ms", i128::from(lower)));
            levels.push(("server_clock_offset_upper_ms", i128::from(upper)));
        }
        let mut level = |name: &'static str, value: i128| {
            if value != 0 {
                levels.push((name, value));
            }
        };
        for side in [ASK, BID] {
            if let Some(refill) = &self.sides[side].refill {
                level(REFILL_FIELDS[side][2], i128::from(self.last_ns.saturating_sub(refill.since_ns)));
            }
        }
        if let Some((_, since)) = self.reverse_since {
            level("reverse_refill_open_ns", i128::from(self.last_ns.saturating_sub(since)));
        }
        level("missing_fees", state.ledger.missing_fees() as i128);
        if let Some(since) = self.backlog_since_ns {
            level("backlog_open_ns", i128::from(self.last_ns.saturating_sub(since)));
        }
        // Exit and risk responsibility now: loss consumed of the mandate,
        // the ledger's observed marked drawdown, unresolved commands,
        // latched halts, and inventory whose opening predates this run.
        level("consumed_loss_atoms", state.safety.consumed_loss);
        if let Some(drawdown) = &state.operating_ledger.observed_drawdown {
            level("observed_drawdown_18", drawdown.maximum_drawdown_18);
            level("drawdown_skipped_cuts", i128::from(drawdown.skipped_cuts));
        }
        level("halts", state.halted.len() as i128);
        let (mut pending, mut unknown) = (0i128, 0i128);
        for (_, intent) in state.pending_commands() {
            pending += 1;
            unknown += i128::from(intent.status == CommandStatus::Unknown);
        }
        level("pending_commands", pending);
        level("unknown_commands", unknown);
        // Only the opening anchor can be inherited. New lots append at the back.
        level(
            "open_inherited_lots",
            i128::from(self.open_lots.front().filter(|lot| lot.opened_ns.is_none()).map_or(0, |lot| lot.lots)),
        );
        if let Some(Lot { opened_ns: Some(opened_ns), .. }) = self.open_lots.front() {
            level("oldest_open_lot_ns", i128::from(self.last_ns.saturating_sub(*opened_ns)));
        }
        level("fill_position_lots", i128::from(self.position));
        let wealth = Self::wealth_of(state, self.position, &self.open_lots);
        if let Some(unpaired) = wealth.unpaired_18 {
            levels.push(("unpaired_mtm_18", unpaired));
        }
        state.surface_metrics(&mut levels);
        let required_atoms_per_second = state.config.volume_progress.as_ref()
            .and_then(|v| v.required_rate(state, self.last_ns))
            .map(|rate| rate * 10_f64.powi(i32::from(state.config.contract.money_decimals)))
            .filter(|rate| rate.is_finite() && *rate > 0.);
        Now { levels, wealth, resources: Resources::read(log), required_atoms_per_second }
    }

    fn summary(
        totals: &Totals,
        open_ns: u64,
        wealth: &Wealth,
        resources: &Resources,
        now: &Now,
    ) -> Vec<(&'static str, i128)> {
        let mut out = vec![
            ("open_ns", i128::from(open_ns)),
            ("window_ns", i128::from(totals.elapsed_ns)),
            ("authorized_ns", i128::from(totals.authorized_ns)),
        ];
        out.extend_from_slice(&now.levels);
        totals.fields(&mut out);
        totals.continuous(wealth, &now.wealth, &mut out);
        // A projection at the current reconciled target rate. These are
        // operational opportunity proxies, never actual matched fills.
        if totals.print_gaps == 0 && totals.unclassified_print_atoms == 0 && totals.elapsed_ns > 0 {
            let market = totals.ordinary_print_atoms;
            let available = totals.available_print_atoms;
            let resting = totals.resting_print_atoms;
            if market > 0 {
                out.push(("available_share_ppm", (available as f64 / market as f64 * 1e6) as i128));
            }
            if available > 0 {
                out.push(("resting_share_ppm", (resting as f64 / available as f64 * 1e6) as i128));
            }
            if let Some(rate) = now.required_atoms_per_second {
                let target = rate * totals.elapsed_ns as f64 / 1e9;
                out.push(("projected_target_atoms", target.ceil() as i128));
                out.push(("resting_capacity_shortfall", i128::from(target > resting as f64)));
                if resting > 0 {
                    out.push(("required_resting_capture_ppm", (target / resting as f64 * 1e6).ceil() as i128));
                }
            }
        }
        now.wealth.change(wealth, totals, &mut out);
        now.resources.change(resources, &mut out);
        out
    }

    /// The current window and the run so far.
    pub fn status(&self, state: &State, latency: &Latency, log: &RunLog, emergency: bool) -> OperatingStatus {
        let now = self.now(state, log);
        // Use only already priced single legs. Endpoint units are utility,
        // not basis points. Unpriced or omitted actions have no estimate.
        let quote = state.last_decision.as_ref().filter(|_| !emergency).and_then(|record| {
            let scan = record.decision.live_scan.as_ref()?;
            let mut best = [None::<i128>;2];
            for (plan, value) in scan.candidates.iter().zip(&scan.candidate_values_pico) {
                let Some([_,gain]) = value else { continue };
                let side = match (plan[0],plan[2]) {
                    (bid,-1) if bid > 0 => 0,
                    (-1,ask) if ask > 0 => 1,
                    _ => continue,
                };
                let value = i128::from(*gain);
                best[side] = Some(best[side].map_or(value, |b| b.max(value)));
            }
            Some(serde_json::json!({
                "sequence": record.sequence, "bid_utility_pico": best[0],
                "ask_utility_pico": best[1], "positive": scan.positive_gain,
                "numerical": scan.numerical_gain, "nonpositive": scan.nonpositive_gain,
                "first_refusal": scan.first_refusal,
                "fifo_unavailable": scan.evidence.fifo_unavailable,
                "preserve_reserve": scan.evidence.preserve_reserve,
                "joint_principal_excluded": scan.evidence.joint_principal_excluded,
                "price_capacity_reduced": scan.evidence.price_capacity_reduced,
                "illegal": scan.legal_refused, "unpriced": scan.score_unavailable,
                "no_service": scan.no_service, "quota_refused": scan.plans_quota_refused,
                "mandate_refused": scan.mandate_refused,
            }))
        });
        OperatingStatus {
            sequence: state.sequence,
            as_of_ns: self.last_ns,
            account: serde_json::json!({
                "money_decimals":state.config.contract.money_decimals,
                "position_confirmed":state.position_confirmed,
                "health":state.health.as_ref().map(|h| serde_json::json!({
                    "observed_ns":h.observed_ns,"valid_until_ns":h.valid_until_ns,
                    "equity_atoms":h.equity,"free_margin_atoms":h.free_margin,
                    "reconciled_position":h.reconciled_position,
                })),
            }),
            quote,
            installed_market: if emergency { serde_json::Value::Null } else { state.hawkes_diagnostics(self.last_ns) },
            depth_evidence: state.depth_diagnostics(self.last_ns),
            window_depth_unknown_ns: self.window.depth_reason_ns.clone(),
            run_depth_unknown_ns: self.run.depth_reason_ns.clone(),
            peer_delivery:state.peer_delivery_metrics(),
            run_dual_by_position: self.run.dual_by_position.iter()
                .map(|(&(held,b,a,d),&ns)| (held,b,a,d,ns)).collect(),
            run_joint_quotes: self.run.joint_quotes.iter().map(|(&(b,a,p),&ns)|(b,a,p,ns)).collect(),
            feature_calibration: if emergency { serde_json::Value::Null } else { state.scale_metrics() },
            latest_scan: self.run.latest_scan,
            window_inventory_release: self.release_window.clone()
                .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok()),
            run_inventory_release: self.release_run.clone()
                .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok()),
            window: Self::summary(&self.window, self.window_open_ns, &self.wealth_window, &self.resources_window, &now)
                .into_iter()
                .collect(),
            run: Self::summary(&self.run, self.run_open_ns, &self.wealth_run, &self.resources_run, &now)
                .into_iter()
                .collect(),
            segments: latency.segments(),
            requests: self.requests(state),
            service_identity: state.service_identity.clone(),
        }
    }

    /// Ends the window: its record (`Latency::flush` adds the window's
    /// latency segments and emits it) and a new window from now.
    pub fn close_window(&mut self, state: &State, log: &RunLog) -> Event {
        // Separate payloads retain independent runlog size bounds.
        for (reason, value) in [
            (Reason::InstalledMarket, state.hawkes_diagnostics(self.last_ns)),
            (Reason::FeatureCalibration, state.scale_metrics()),
            (Reason::MarketEvidence, serde_json::json!({
                "unknown_ns_by_reason": self.window.depth_reason_ns,
                "depth": state.depth_diagnostics(self.last_ns), "last_scan": self.window.latest_scan,
            })),
        ] {
            log.emit(Event::new(Category::Operating, reason).state_sequence(state.sequence).diagnostic(value));
        }
        let mut event = Event::new(Category::Operating, Reason::OperatingWindow)
            .state_sequence(state.sequence);
        let now = self.now(state, log);
        for (name, value) in
            Self::summary(&self.window, self.window_open_ns, &self.wealth_window, &self.resources_window, &now)
        {
            event = event.value(name, value);
        }
        if let Some(peak) = log.take_rss_window_peak() {
            event = event.value("rss_window_peak_bytes", peak);
        }
        // What the window ran: the service identity record, the model and
        // the control snapshot of the decision in force.
        let decision = state.last_decision.as_ref();
        let booked_inventory_release = self.release_window.take()
            .and_then(|clock| clock.finish(self.last_ns, state.ledger.position).ok());
        self.release_window = state.operating_ledger.first_unprojected_sequence.is_none()
            .then(|| ReleaseClock::new(self.last_ns, state.ledger.position));
        event = event.diagnostic(serde_json::json!({
            "booked_inventory_release": booked_inventory_release,
            "requests": self.requests(state),
            "service_identity": state.service_identity,
            "model_sha256": decision.map(|record| &record.decision.model_sha256),
            "basis_sha256": decision.map(|record| &record.decision.basis_sha256),
            "decision_sequence": decision.map(|record| record.sequence),
            // The installed release's reduction readings (§5.0): its
            // refusals by name, rows, nonzeros, structural bound and work.
            "execution_surface": state.control.as_ref()
                .and_then(|control| control.continuation.released.as_ref())
                .map(|table| table.surface_summary()),
        }));
        if let Some(identity) = &state.service_identity {
            event = event.value("service_identity_sequence", identity.sequence);
        }
        self.window = Totals::default();
        self.window_after = self.booked_through;
        self.window_open_ns = self.last_ns;
        self.wealth_window = now.wealth;
        // Lots that no longer make up the ledger's position, or hold a lot
        // without a price once a Mark is known, are anchored again so the
        // next window can be checked.
        let unpriced = state.official_mark.is_some() && self.open_lots.front().is_some_and(|lot| lot.price.is_none());
        if !now.wealth.inventory_matches || unpriced {
            (self.position, self.open_lots) = Self::anchor(state);
            self.wealth_window = Self::wealth_of(state, self.position, &self.open_lots);
            self.run.attribution_reanchors += 1;
            event = event.value("attribution_reanchored", 1);
        }
        self.resources_window = now.resources;
        for (used, observed) in self.request_peaks.values_mut() {
            *used = used.map(|_| 0);
            *observed = 0;
        }
        event
    }
}
