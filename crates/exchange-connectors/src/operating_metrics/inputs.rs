use super::*;

impl OperatingMetrics {
    /// A relevant change at the end of a turn (`Totals::relevant_changes`).
    pub(super) fn note_inputs(&mut self, state: &State, now_ns: u64, latency: &mut Latency) {
        let valued = self.valued.take();
        let prior = self.inputs.take();
        let mut previous = prior.as_ref();
        // A record applied at the current state in this turn valued every
        // change of the turn before its application, also when its own
        // commands leave nothing decidable at the end of the turn. A change
        // since the last turn end that it did not end as part of an open
        // episode opened and ended at once (latency 0).
        if let Some(Valued { inputs: at_application, current: true }) = &valued
            && let Some(before) = previous
            && before != at_application
        {
            self.each(|totals| totals.relevant_changes += 1);
            if self.revalued_in_turn {
                self.each(|totals| totals.changes_merged += 1);
            } else {
                self.each(|totals| {
                    totals.change_episodes += 1;
                    totals.revaluations += 1;
                });
                latency.record(Stage::ChangeToRevaluation, 0);
            }
            previous = Some(at_application);
        }
        if !self.gates_open || self.command_in_flight {
            if self.change.take().is_some() {
                self.each(|totals| totals.change_episodes_dropped += 1);
            }
            return;
        }
        let (Ok(execution), Ok(economic)) = (state.execution_signature(), state.economic_observation()) else {
            return;
        };
        let inputs = (execution, economic);
        let changed = previous.is_some_and(|previous| previous != &inputs);
        let revalued = changed && valued.is_some_and(|valued| valued.inputs == inputs);
        if !changed {
            self.inputs = Some(inputs);
            return;
        }
        self.each(|totals| totals.relevant_changes += 1);
        if revalued {
            self.inputs = Some(inputs);
            // A record applied in this turn valued the changed state: the
            // open episode, or one opened and closed within this turn, ends
            // revalued.
            let since = match self.change.take() {
                Some((since, _)) => since,
                None => {
                    self.each(|totals| totals.change_episodes += 1);
                    now_ns
                }
            };
            latency.record(Stage::ChangeToRevaluation, now_ns.saturating_sub(since));
            self.each(|totals| totals.revaluations += 1);
            return;
        }
        self.inputs = Some(inputs.clone());
        match &mut self.change {
            Some((_, waiting)) => {
                *waiting = inputs;
                self.each(|totals| totals.changes_merged += 1);
            }
            None => {
                self.change = Some((now_ns, inputs));
                self.each(|totals| totals.change_episodes += 1);
            }
        }
    }

    /// Each sent Post or Amendment once it is settled: the send → effect
    /// delay where the exchange proved the effect time
    /// (`mm_core::learning::command_effect_delay_ns`, an interval because
    /// the exchange time is placed on the local clock through the clock
    /// proof's offset bounds; its upper end is capped by this observation,
    /// which comes at or after the evidence), else counted unproven.
    pub(super) fn note_effects(&mut self, state: &State, now_ns: u64, latency: &mut Latency) {
        if self.awaiting_effect.is_empty() {
            return;
        }
        let mut proven = 0u64;
        let mut unproven = 0u64;
        self.awaiting_effect.retain(|&(command_id, send_ns)| {
            let Some(intent) = state.commands.get(&command_id) else {
                unproven += 1;
                return false;
            };
            let effect = intent.receipt.as_ref()
                .filter(|receipt| receipt.outcome.confirms_command() && receipt.effective_ms.is_some());
            if let Some(receipt) = effect {
                let delay = mm_core::learning::command_effect_delay_ns(state, receipt, send_ns, now_ns);
                if self.touch_log.enabled() {
                    self.touch_log.emit(Event::new(Category::Operating, Reason::CommandTiming)
                        .command(command_id).state_sequence(state.sequence)
                        .diagnostic(serde_json::json!({
                            "stage": "effect", "observed_ns": now_ns, "send_ns": send_ns,
                            "effective_ms": receipt.effective_ms, "placed_ms": receipt.placed_ms,
                            "delay_bounds_ns": delay
                        })));
                }
                match delay {
                    Some([lower, upper]) => {
                        latency.record(Stage::SendToEffectLower, lower);
                        latency.record(Stage::SendToEffectUpper, upper);
                        proven += 1;
                    }
                    None => unproven += 1,
                }
                return false;
            }
            // A confirmed command's effect time can follow its answer (the
            // private order event): it waits while its order is active.
            let order = match &intent.command.action {
                Action::Post { key, .. } | Action::Amend { key, .. } => Some(key.id),
                _ => None,
            };
            let settled = match intent.status {
                CommandStatus::TerminalUnknown | CommandStatus::Rejected | CommandStatus::Abandoned => true,
                CommandStatus::Confirmed => order.is_none_or(|id| state.orders.get(&id).is_none_or(|managed| managed.order.terminal)),
                _ => false,
            };
            unproven += u64::from(settled);
            !settled
        });
        let limit = state.calibration_index_budget_bytes() as usize / size_of::<(u64, u64)>();
        if self.awaiting_effect.capacity() > limit {
            unproven += self.awaiting_effect.len().saturating_sub(limit) as u64;
            self.awaiting_effect.truncate(limit);
            self.awaiting_effect.shrink_to_fit();
        }
        if proven + unproven > 0 {
            self.each(|totals| {
                totals.effects_proven += proven;
                totals.effects_unproven += unproven;
            });
        }
    }

    /// Keeps the largest use of a budget window of each request dimension,
    /// and the largest count the venue itself reported for one window
    /// (`Usage::observed`: the `X-MBX-*` response headers and the ws-fapi
    /// answers' `rateLimits`).
    pub(super) fn note_requests(&mut self, state: &State) {
        for (dimension, windows) in &state.requests.budget.usage {
            if windows.is_empty() { continue; }
            let peak = match self.request_peaks.get_mut(dimension) {
                Some(peak) => peak,
                None => self.request_peaks.entry(dimension.clone()).or_default(),
            };
            for usage in windows.values() {
                peak.0 = peak.0.max(usage.upper_bound().ok());
                peak.1 = peak.1.max(usage.observed);
            }
        }
    }

    /// The request budget: per venue dimension its capacity and window, the
    /// use of its latest window (observed, attempted and reserved together,
    /// the budget's own upper bound) and the largest use of one window seen
    /// in this operating window, the venue's own reported count of the
    /// latest window and its largest in this operating window (the actual
    /// rateLimits readings; 0 where no response reported one), and the
    /// cooldown.
    pub(super) fn requests(&self, state: &State) -> serde_json::Value {
        let budget = &state.requests.budget;
        let dimensions: serde_json::Map<String, serde_json::Value> = budget
            .limits
            .iter()
            .map(|(dimension, limit)| {
                let start = budget.latest_server_lower_ms / limit.window_ms * limit.window_ms;
                let latest = budget.usage.get(dimension).and_then(|windows| windows.get_key_value(&start));
                let last = latest.and_then(|(_, usage)| usage.upper_bound().ok());
                let last_observed = latest.map(|(_, usage)| usage.observed);
                let peak = self.request_peaks.get(dimension);
                (
                    dimension.clone(),
                    serde_json::json!({
                        "capacity": limit.capacity,
                        "window_ms": limit.window_ms,
                        "last_window_used": last,
                        "peak_window_used": peak.and_then(|p| p.0),
                        "last_window_venue_count": last_observed,
                        "peak_window_venue_count": peak.map(|p| p.1),
                    }),
                )
            })
            .collect();
        serde_json::json!({
            "ready": budget.ready,
            "blocked_until_ms": budget.blocked_until_ms,
            "throttle_streak": budget.throttle_streak,
            "reservations": budget.reservations.len(),
            "dimensions": dimensions,
        })
    }

    /// A backlog lasts from the first turn whose drain ended at its bound
    /// to the first turn that emptied the queue. The flag holds from this
    /// observation on: the time before it was already added to what held.
    pub(super) fn note_ingress(&mut self, backlog: bool, shed_total: u64, now_ns: u64, latency: &mut Latency) {
        let shed = shed_total.saturating_sub(self.shed_total);
        self.shed_total = shed_total;
        if shed != 0 {
            self.each(|totals| totals.shed_records += shed);
        }
        match (backlog, self.backlog_since_ns) {
            (true, None) => {
                self.backlog_since_ns = Some(now_ns);
                self.each(|totals| totals.backlog_episodes += 1);
            }
            (false, Some(since)) => {
                self.backlog_since_ns = None;
                latency.record(Stage::BacklogRecovery, now_ns.saturating_sub(since));
            }
            _ => {}
        }
        self.held.backlog = backlog;
    }
}
