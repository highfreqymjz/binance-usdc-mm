use super::*;

impl OperatingMetrics {
    /// Reads what holds from `now_ns`: each side's quote, the causes of an
    /// empty side and the refill of a side whose order is gone.
    pub(super) fn read(&mut self, state: &State, now_ns: u64, review_due: bool, mut latency: Option<&mut Latency>) {
        let mandate = &state.config.mandate;
        let authorized = mandate.operating.is_some()
            && state.operating_opening.is_some() && state.operating_ledger.closing.is_none();
        let private_usable = state.position_confirmed
            && state
                .system_health
                .as_ref()
                .is_some_and(|health| health.private.is_usable(now_ns) && health.account.is_usable(now_ns));
        // The ordinary order of each side: confirmed and idle ranks first.
        let mut seen: [(Quote, Option<u64>); 2] = [(Quote::Empty, None); 2];
        let mut filled = [false; 2];
        let mut reduce_order = false;
        for (id, managed) in state.active_orders() {
            if managed.reduce_only {
                reduce_order = true;
                continue;
            }
            let quote = match managed.order.pending {
                Pending::None if private_usable => Quote::Resting,
                Pending::None => Quote::Unverified,
                Pending::Place | Pending::UnknownPlace => Quote::Placing,
                Pending::Cancel
                | Pending::UnknownCancel
                | Pending::Amend { .. }
                | Pending::UnknownAmend { .. } => Quote::Changing,
            };
            let side = usize::from(managed.order.side > 0);
            if quote as usize >= seen[side].0 as usize {
                seen[side] = (quote, Some(*id));
                filled[side] = managed.order.filled > 0;
            }
        }
        if let Some((s, since)) = self.reverse_since {
            if !authorized || state.ledger.position == 0 || (state.ledger.position > 0) != (s == ASK) {
                self.reverse_since = None;
                if authorized { self.each(|t| t.reverse_closed_before_refill += 1); }
            } else if seen[s].0 == Quote::Resting {
                self.reverse_since = None;
                self.each(|t| {
                    t.reverse_refill_count += 1;
                    t.reverse_refill_ns = t.reverse_refill_ns.saturating_add(now_ns.saturating_sub(since));
                });
            }
        }
        let position_abs = state.ledger.position.unsigned_abs();
        let transition = self.held.authorized != authorized
            || self.held.position_abs != position_abs
            || self.held.long != (state.ledger.position > 0)
            || [ASK, BID].iter().any(|&i| (self.held.quotes[i], self.sides[i].order) != seen[i]);
        let mut pending_side = [false; 2];
        let mut command_in_flight = false;
        let mut unknown_command = false;
        for (_, intent) in state.pending_commands() {
            command_in_flight = true;
            match &intent.command.action {
                Action::Post { side, .. } => pending_side[usize::from(*side > 0)] = true,
                Action::Cancel { key } | Action::Amend { key, .. } => {
                    if let Some(order) = state.orders.get(&key.id) {
                        pending_side[usize::from(order.order.side > 0)] = true;
                    }
                }
                Action::Reduce { .. } => pending_side = [true; 2],
            }
            unknown_command |= intent.status == CommandStatus::Unknown;
        }
        // A change of the orders, the commands or the position ends what the
        // last decision said: it bound the ones it was applied to.
        if command_in_flight != self.command_in_flight
            || position_abs != self.held.position_abs
            || [ASK, BID].iter().any(|&side| self.sides[side].order != seen[side].1
                || (self.held.quotes[side] == Quote::Empty) != (seen[side].0 == Quote::Empty))
        {
            self.valuation = None;
        }
        self.command_in_flight = command_in_flight;

        for side in [ASK, BID] {
            let (quote, order) = seen[side];
            let track = &mut self.sides[side];
            // The life of an order whose post this run sent: first fill,
            // full fill, or its end without one.
            if track.order != order || quote != Quote::Resting {
                if let Some(start) = track.resting_since.take()
                    && let Some(latency) = latency.as_deref_mut()
                {
                    latency.record(Stage::RestingSpell, now_ns.saturating_sub(start));
                }
            }
            if quote == Quote::Resting {
                track.resting_since.get_or_insert(now_ns);
            }
            let ended = track.order.filter(|_| track.order != order);
            let ended_filled = ended
                .and_then(|id| state.orders.get(&id))
                .is_some_and(|managed| managed.order.filled == managed.order.total);
            if let Some((sent_order, send_ns)) = track.sent
                && let Some(latency) = latency.as_deref_mut()
            {
                let since_send = now_ns.saturating_sub(send_ns);
                let fill = (order == Some(sent_order) && filled[side])
                    || (ended == Some(sent_order) && ended_filled);
                if fill && !std::mem::replace(&mut track.fill_seen, true) {
                    latency.record(Stage::SendToFirstFill, since_send);
                }
                if ended == Some(sent_order) {
                    if ended_filled {
                        latency.record(Stage::SendToFilled, since_send);
                    } else if track.confirmed {
                        latency.record(Stage::SendToCancelled, since_send);
                    }
                    track.sent = None;
                }
            }
            // A confirmed order that is no longer the side's active order
            // ended: filled, cancelled or expired.
            if track.confirmed && track.order != order {
                let filled = ended_filled;
                if track.refill.is_none() {
                    let since_ns = track.booked_fill.filter(|&(id,t)| filled && Some(id) == ended && t <= now_ns)
                        .map_or(now_ns, |(_,t)| t);
                    track.refill = Some(Refill { after_fill: filled, since_ns, valued: false, sent: false });
                }
                let totals = [&mut self.window.sides[side], &mut self.run.sides[side]];
                for totals in totals {
                    if filled {
                        totals.refills_after_fill += 1;
                    } else {
                        totals.refills_after_cancel += 1;
                    }
                }
                track.confirmed = false;
            }
            track.order = order;
            if matches!(quote, Quote::Resting | Quote::Unverified | Quote::Changing) {
                track.confirmed = true;
            }
            if quote == Quote::Resting && let Some(refill) = track.refill.take() {
                let dt = now_ns.saturating_sub(refill.since_ns);
                if let Some(latency) = latency.as_deref_mut() {
                    latency.record(Stage::RefillToResting, dt);
                    if refill.after_fill { latency.record(Stage::FillToResting, dt); }
                }
                if refill.after_fill {
                    for totals in [&mut self.run.sides[side], &mut self.window.sides[side]] {
                        totals.filled_refill_completed += 1;
                        totals.filled_refill_ns = totals.filled_refill_ns.saturating_add(dt);
                    }
                }
            }
        }

        // Causes that close the gates before any decision, as the engine
        // orders its own work (`Engine::next_work`).
        let mut gates = 0u32;
        if state.operating_opening.is_none() {
            gates |= bit(Gap::PeriodNotOpen);
        }
        if state.book.invalid.is_some()
            || state.system_health.as_ref().is_none_or(|health| !health.book.is_usable(now_ns))
        {
            gates |= bit(Gap::FeedGap);
        }
        if !private_usable
            || state.recovery.is_none()
            || !state.authority_faults.is_empty()
            || state.health.as_ref().is_none_or(|health| health.expired(now_ns))
        {
            gates |= bit(Gap::AccountGap);
        }
        if !state.halted.is_empty() {
            gates |= bit(Gap::Halted);
        }
        // The cooldown end is venue time and the service clock is local Unix
        // time (`daemon::absolute_clock_base`): the boundary is placed
        // within the clock offset.
        if state.requests.budget.blocked_until_ms > now_ns / 1_000_000 {
            gates |= bit(Gap::RequestCooldown);
        }
        if state.safety.renewal_needed_at(now_ns / 1_000_000) {
            gates |= bit(Gap::Deadman);
        }
        if state.model_fault.is_some()
            || state.model_unavailable.is_some()
            || state.model.is_none()
        {
            gates |= bit(Gap::ModelUnavailable);
        }
        match &state.control {
            None => gates |= bit(Gap::ControlMissing),
            Some(control) if !control.covers(now_ns) => {
                gates |= bit(Gap::ControlExpired);
            }
            Some(_) => {}
        }
        let feed_gap = gates & bit(Gap::FeedGap) != 0;
        let account_gap = gates & bit(Gap::AccountGap) != 0;
        let (feed_began, account_began) = (feed_gap && !self.held.feed_gap, account_gap && !self.held.account_gap);
        if feed_began || account_began {
            self.each(|totals| {
                totals.feed_gap_episodes += u64::from(feed_began);
                totals.account_gap_episodes += u64::from(account_began);
            });
        }
        let open = gates == 0;
        self.gates_open = open;
        if !open || self.valuation.is_some_and(|valuation| now_ns > valuation.review_ns) {
            self.valuation = None;
        }
        let mut causes = pending_side.map(|pending| {
            if pending { gates | bit(Gap::CommandInFlight) } else { gates }
        });
        if let Some(sides) = mandate.quote_sides {
            if !sides.ask {
                causes[ASK] |= bit(Gap::SideNotAuthorized);
            }
            if !sides.bid {
                causes[BID] |= bit(Gap::SideNotAuthorized);
            }
        } else {
            causes = causes.map(|mask| mask | bit(Gap::SideNotAuthorized));
        }
        if open {
            for side in [ASK, BID] {
                causes[side] |= match self.valuation {
                    Some(valuation) => valuation.causes[side],
                    None if review_due => bit(Gap::DecisionPending),
                    None => bit(Gap::NoReviewDue),
                };
            }
        }
        // Preserve actual observed transitions, including moves to Empty.
        // The timeline is keyed by local observation time, not trade time.
        if self.touch_log.enabled() && transition {
            let side = |i: usize| {
                let (quote, id) = seen[i];
                let label = match quote {
                    Quote::Empty => "empty", Quote::Placing => "placing",
                    Quote::Changing => "changing", Quote::Unverified => "unverified",
                    Quote::Resting => "resting",
                };
                let order = id.and_then(|id| state.orders.get(&id));
                serde_json::json!({
                    "status": label, "order_id": id, "generation": order.map(|o| o.generation),
                    "price_atoms": order.map(|o| o.price),
                    "remaining_atoms": order.map(|o| o.order.total - o.order.filled),
                    "refill_since_ns": self.sides[i].refill.map(|r| r.since_ns),
                    "after_fill": self.sides[i].refill.map(|r| r.after_fill)
                })
            };
            self.touch_log.emit(Event::new(Category::Operating, Reason::QuoteState)
                .state_sequence(state.sequence)
                .diagnostic(serde_json::json!({
                    "observed_ns": now_ns, "authorized": authorized,
                    "position_atoms": state.ledger.position,
                    "bid": side(BID), "ask": side(ASK)
                })));
        }
        let last = state.last_decision.as_ref();
        let live = last.filter(|r| r.review_ns > now_ns
            && state.protective_cancel_ttl_ns.is_none() && state.halted.is_empty());
        self.held = Held {
            // A Keep seed alone is not a completed valuation. Record
            // pre-admission intent only after a real comparison.
            economic_dual: live
                .and_then(|r| r.decision.live_scan.as_ref())
                .filter(|scan| scan.evidence.economic_valued > 0)
                .and_then(|scan| scan.evidence.economic_quotes)
                .map(|quotes| quotes.iter().all(Option::is_some)),
            desired_until_ns: last.map_or(0, |r| r.review_ns),
            desired_dual: live
                .filter(|r| matches!(r.decision.choice, Choice::Baseline | Choice::Candidate(_)))
                .and_then(|r| r.decision.desired_state.as_ref()).map(|target| target.dual()),
            authorized,
            quotes: [seen[ASK].0, seen[BID].0],
            causes,
            position_abs,
            long: state.ledger.position > 0,
            backlog: self.held.backlog,
            feed_gap,
            account_gap,
            halted_with_position: !state.halted.is_empty() && position_abs != 0,
            reduce_order,
            unknown_command,
            // Closed gates end both: no decision stands while they hold.
            positive_b: open && self.positive_b,
            valued: open && self.valued_decision,
        };
    }
}
