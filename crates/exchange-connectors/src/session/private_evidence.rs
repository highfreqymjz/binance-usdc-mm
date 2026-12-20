use super::*;

impl Session {
    fn private_facts(
        &self,
        state: &mm_core::engine::State,
        evidence: &private::PrivateEvidence,
        receive_ns: u64,
    ) -> Result<private::FillBatch> {
        let update = &evidence.update;
        // A queued TRADE_LITE or TRADE can predate a new placement even
        // if its server timestamp overlaps the accounting uncertainty.
        // Never use a subsequent amend or cancel to exclude an earlier fill.
        for fill in &evidence.fills {
            if let Some(id) = fill.client_id.as_deref().and_then(|client| self.binding.order_id(client).ok())
                && let Some((command, _)) = crate::reconcile::placement_interval(state, id)
                && state.commands.get(&command).and_then(crate::reconcile::command_bound_ns)
                    .is_none_or(|bound| receive_ns < bound)
            {
                return Err("private execution predates the managed placement".into());
            }
        }
        let mut batch = private::stage_fills(&self.binding, state, &evidence.fills)?;
        if let Some(account) = evidence.account.as_ref().filter(|a| a.reason.as_deref() == Some("FUNDING_FEE"))
            && let Some(transaction_ms) = evidence.transaction_ms
            && let Some(positions) = &account.positions
        {
            let mut own = positions.iter().filter(|p| p.symbol.as_deref() == Some(&self.binding.contract.identity.instrument)
                && p.position_side.as_deref() == Some("BOTH"));
            if let Some(position) = own.next() && own.next().is_none() && let Some(amount) = &position.amount {
                batch.facts.push(mm_core::input::Fact::FundingPosition {
                    transaction_ms, quantity_atoms: mm_core::atoms(amount, self.binding.contract.units().quantity_decimals)?,
                });
            }
        }
        // Keep the terminal in the very same canonical/WAL transaction as
        // its last TRADE. The joint law consumes one notification, not two
        // independent hazards; the ledger still books only the actual fill.
        // Another contract's order update carries no order state of ours:
        // it is account evidence only (`evidence.foreign` latches the
        // account refresh).
        if evidence.event == "ORDER_TRADE_UPDATE" && !evidence.foreign {
            // Keep independently identified fills, but never release a resting
            // order or acknowledge a command from an incoherent event pair.
            if !matches!(
                (update.execution.as_deref(), update.status.as_deref()),
                (Some("NEW"), Some("NEW"))
                    | (Some("TRADE"), Some("PARTIALLY_FILLED" | "FILLED"))
                    | (Some("AMENDMENT"), Some("NEW" | "PARTIALLY_FILLED"))
                    | (Some("CANCELED"), Some("CANCELED"))
                    | (Some("EXPIRED"), Some("EXPIRED" | "EXPIRED_IN_MATCH"))
                    | (Some("REJECTED"), Some("REJECTED"))
            ) || update.transaction_ms.is_none_or(|ms| ms == 0)
            {
                batch.requires_account_refresh = true;
                return Ok(batch);
            }
            if update.execution.as_deref() == Some("AMENDMENT") {
                let raw_id = update.modify_id.ok_or("amendment lacks modifyId")?;
                let observed = evidence.orders.first().ok_or("amendment lacks order state")?;
                if evidence.orders.len() != 1 {
                    return Err("amendment has ambiguous order state".into());
                }
                let order_id = observed
                    .client_id
                    .as_deref()
                    .and_then(|client_id| self.binding.order_id(client_id).ok())
                    .ok_or("amendment has unknown client order identity")?;
                let intent = state.commands.get(&raw_id).ok_or("unknown amendment modifyId")?;
                // Never reinterpret historical ticks/lots using the current rules.
                if intent.rule_version != self.binding.contract.identity.rules_version
                    || crate::reconcile::command_bound_ns(intent).is_none_or(|bound| receive_ns < bound)
                {
                    batch.requires_account_refresh = true;
                    return Ok(batch);
                }
                let (key, new_generation, expected_price, expected_total) = match &intent.command.action {
                    Action::Amend { key, new_generation, price, total_lots } => (
                        key,
                        *new_generation,
                        price.checked_mul(self.binding.contract.units().tick).ok_or("amendment price overflow")?,
                        total_lots.checked_mul(self.binding.contract.units().lot).ok_or("amendment quantity overflow")?,
                    ),
                    _ => return Err("modifyId identifies a non-amendment command".into()),
                };
                let effective_ms = update.transaction_ms.ok_or("amendment lacks transaction time")?;
                let managed = state.orders.get(&order_id).ok_or("unknown amended order")?;
                let current_generation = managed.generation;
                let unresolved = matches!(
                    intent.status,
                    mm_core::engine::CommandStatus::Attempted
                        | mm_core::engine::CommandStatus::Unknown
                );
                let confirmed_duplicate = intent.status == mm_core::engine::CommandStatus::Confirmed
                    && intent.receipt.as_ref().is_some_and(|receipt| {
                        receipt.outcome == ReceiptOutcome::Accepted
                            && receipt.effective_ms.is_none_or(|time| time == effective_ms)
                    })
                    && current_generation >= new_generation;
                // A complete recovery can retire indistinguishable, fully
                // filled generations without a receipt. A delayed amendment
                // must neither reopen that order nor invent a winning generation.
                let exhausted = intent.status == mm_core::engine::CommandStatus::TerminalUnknown
                    && intent.receipt.is_none()
                    && intent.previous_price == Some(expected_price)
                    && current_generation == key.generation
                    && managed.order.terminal && managed.order.pending == Pending::None
                    && managed.order.total == expected_total && managed.order.filled == expected_total
                    && (0..expected_total).contains(&observed.filled);
                if intent.command.id != raw_id || key.id != order_id
                    || unresolved && key.generation != current_generation
                    || new_generation <= key.generation
                    || !unresolved && !confirmed_duplicate && !exhausted
                    || observed.side != managed.order.side
                    || observed.total != expected_total
                    || observed.price != Some(expected_price)
                {
                    return Err("amendment event conflicts with durable command".into());
                }
                if !exhausted {
                    stage_private_entry(
                        &mut batch, intent, observed, effective_ms, receive_ns, &evidence.evidence_hash,
                    )?;
                }
            } else if update.execution.as_deref() == Some("NEW")
                && update.status.as_deref() == Some("NEW")
            {
                let observed = evidence.orders.first().ok_or("new order event lacks order state")?;
                if evidence.orders.len() != 1 {
                    return Err("new order event has ambiguous order state".into());
                }
                if let Some(order_id) = observed.client_id.as_deref()
                    .and_then(|client_id| self.binding.order_id(client_id).ok())
                {
                    let mut matching = state.order_generation_commands(order_id).filter(|intent| {
                        (matches!(intent.status,
                            mm_core::engine::CommandStatus::Attempted
                                | mm_core::engine::CommandStatus::Unknown)
                            || intent.status == mm_core::engine::CommandStatus::Confirmed
                                && intent.receipt.as_ref().is_some_and(|receipt| {
                                    receipt.outcome == ReceiptOutcome::Accepted
                                }))
                            && matches!(&intent.command.action, Action::Post { key, .. } if key.id == order_id)
                    });
                    if let Some(intent) = matching.next() {
                        if matching.next().is_some() {
                            return Err("new order event matches multiple attempted posts".into());
                        }
                        // Never reinterpret historical ticks/lots using the current rules.
                        if intent.rule_version != self.binding.contract.identity.rules_version
                            || crate::reconcile::command_bound_ns(intent).is_none_or(|bound| receive_ns < bound)
                        {
                            batch.requires_account_refresh = true;
                            return Ok(batch);
                        }
                        let (side, price, lots) = match &intent.command.action {
                            Action::Post { side, price, lots, .. } => (*side,
                                price.checked_mul(self.binding.contract.units().tick).ok_or("new order price overflow")?,
                                lots.checked_mul(self.binding.contract.units().lot).ok_or("new order quantity overflow")?),
                            _ => return Err("new order event matched a non-post command".into()),
                        };
                        if observed.side != i64::from(side) || observed.price != Some(price) || observed.total != lots {
                            return Err("new order event conflicts with attempted post".into());
                        }
                        let effective_ms = update.transaction_ms.ok_or("new order event lacks transaction time")?;
                        // Local receive time cannot distinguish a delayed NEW for
                        // a historical namesake from the current placement.
                        if matches!(intent.status, mm_core::engine::CommandStatus::Attempted
                            | mm_core::engine::CommandStatus::Unknown)
                            && crate::reconcile::placement_interval(state, order_id).is_none_or(|(id, interval)| {
                                id != intent.command.id || !crate::reconcile::placement_time_matches(interval, effective_ms)
                            })
                        {
                            batch.requires_account_refresh = true;
                            return Ok(batch);
                        }
                        stage_private_entry(
                            &mut batch, intent, observed, effective_ms, receive_ns, &evidence.evidence_hash,
                        )?;
                    }
                }
            }
            let status = update.status.as_deref().ok_or("private order status absent")?;
            if matches!(
                status,
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            ) {
                let event_ms = update.transaction_ms.ok_or("terminal lacks transaction time")?;
                for observed in &evidence.orders {
                    let Some(id) = observed
                        .client_id
                        .as_deref()
                        .and_then(|id| self.binding.order_id(id).ok())
                    else {
                        continue;
                    };
                    let managed = state
                        .orders
                        .get(&id)
                        .ok_or("terminal for unknown managed order")?;
                    if observed.side != managed.order.side {
                        return Err("terminal side conflicts with managed order".into());
                    }
                    let cancelled_amendment = correlated_cancelled_amendment(
                        &self.binding,
                        state,
                        receive_ns,
                        evidence,
                    )?;
                    if let Some((command, _, _)) = cancelled_amendment
                        && state.commands.get(&command).and_then(crate::reconcile::command_bound_ns)
                            .is_none_or(|bound| receive_ns < bound)
                    {
                        batch.requires_account_refresh = true;
                        continue;
                    }
                    let generation = if cancelled_amendment.is_some() {
                        Some(managed.generation)
                    } else {
                        private::order_generation(state, id, event_ms, None)
                    };
                    let Some(generation) = generation else {
                        batch.requires_account_refresh = true;
                        continue;
                    };
                    // An amend in flight reserves the more expensive price.
                    // Its cancellation was checked against the previous limit.
                    if generation != managed.generation
                        || (cancelled_amendment.is_none()
                            && !matches!(managed.order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. })
                            && observed.price != Some(state.venue_order_price(id)?))
                    {
                        batch.requires_account_refresh = true;
                        continue;
                    }
                    let mut receipts =
                        state
                            .attempted_commands_for_order(id)
                            .filter_map(|command_id| {
                                let intent = state.commands.get(&command_id)?;
                                if matches!(intent.command.action, Action::Amend { .. }) {
                                    return None;
                                }
                                crate::reconcile::private_terminal_receipt(
                                    &self.binding,
                                    state,
                                    command_id,
                                    observed,
                                    receive_ns,
                                )
                                .ok()
                            });
                    let mut receipt = receipts.next();
                    if receipts.next().is_some() {
                        return Err("ambiguous private terminal command".into());
                    }
                    // A failed placement match must not fall through to a
                    // receipt-less terminal fact for that same pending order.
                    // Independently identified fills above remain in the batch.
                    if receipt.is_none() && matches!(managed.order.pending, Pending::Place | Pending::UnknownPlace) {
                        batch.requires_account_refresh = true;
                        continue;
                    }
                    if receipt.is_none() {
                        if let Some((command_id, total, filled)) = cancelled_amendment {
                            receipt = Some(Receipt {
                                command_id,
                                outcome: ReceiptOutcome::AmendCancelled,
                                rejection_rule: None,
                                total,
                                filled,
                                terminal: true,
                                effective_ms: None,
                                placed_ms: None,
                                evidence: evidence.evidence_hash.clone(),
                            });
                        }
                    }
                    if status == "REJECTED" {
                        if let Some(receipt) = &mut receipt {
                            receipt.outcome = ReceiptOutcome::Rejected;
                        }
                    }
                    batch.facts.push(mm_core::input::Fact::OrderTerminal {
                        transaction_ms: Some(event_ms),
                        order: OrderKey {
                            id,
                            generation,
                        },
                        total: observed.total,
                        filled: observed.filled,
                        status: status.into(),
                        receipt,
                    });
                }
            }
        }
        Ok(batch)
    }
    pub(super) fn private_inner(
        &mut self,
        engine: &mut Engine,
        evidence: Result<private::PrivateEvidence>,
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        let evidence = evidence?;
        // The name of an unknown event is the venue's own text: it is
        // logged, never a key of the journal's source table.
        let source = if evidence.unknown {
            "private/unknown".to_owned()
        } else {
            format!("private/{}", evidence.event.trim_end_matches("_snapshot"))
        };
        let private::FillBatch {
            facts,
            external,
            requires_account_refresh: private_refresh,
        } = self.private_facts(engine.state(), &evidence, receive_ns)?;
        let event = Some(evidence.event.as_str());
        let foreign_contract_event = evidence.foreign;
        // An ORDER delta carries no ledger fact. Check the booked position,
        // fee and equivalent cash before publishing this frame's health.
        use crate::binance_account::{check_order_delta, OrderDelta};
        let paired_account = event == Some("ACCOUNT_UPDATE")
            && evidence.account.as_ref().is_some_and(|account| {
                check_order_delta(&self.binding, engine.state(), account) == Ok(OrderDelta::Confirmed)
            });
        // A fill reaches us as TRADE_LITE (no fee), ORDER_TRADE_UPDATE (fee)
        // and an order-caused ACCOUNT_UPDATE, in any order and with venue
        // times up to a millisecond apart (Tokyo WAL). An ACCOUNT_UPDATE that
        // cannot pair yet is held and corroborated against the ledger once
        // the own fill frames have booked it; any other private event first,
        // or a mismatch once the fee is booked, latches the refresh. The fill
        // voids the account health, so no risk is admitted meanwhile. Every
        // own fill used to force a minute-spaced full reconciliation.
        let deferred = self.account_update_pending();
        let own_fill_frame = !evidence.fills.is_empty() && external == 0;
        let fee_booked = evidence.fills.iter().any(|f| f.fee.is_some());
        if deferred && !own_fill_frame {
            eprintln!("account refresh required: held ACCOUNT_UPDATE not followed by its fill");
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
            self.deferred_account = None;
        }
        let defer_account = event == Some("ACCOUNT_UPDATE")
            && !paired_account
            && evidence
                .account
                .as_ref()
                .is_some_and(|account| account.reason.as_deref() == Some("ORDER"));
        if defer_account {
            // Before the first fill the previous health grant can still be
            // live. Block its use through this frame and any later recheck.
            let cursor = engine.state().source_sequences.get("private/ACCOUNT_UPDATE")
                .map_or(Some(1),|(n,_)| n.checked_add(1)).ok_or("private account sequence overflow")?;
            self.deferred_account = evidence.account.clone().map(|a| (cursor,evidence.transaction_ms,a));
        }
        // The fill classifier cannot see an external resting order before its
        // first execution. A namespace match alone is not proof of ownership.
        let unknown_order = evidence.orders.iter().any(|order| {
            order
                .client_id
                .as_deref()
                .and_then(|client| self.binding.order_id(client).ok())
                .is_none_or(|id| !engine.state().orders.contains_key(&id))
        });
        let requires_account_refresh = private_refresh
            || foreign_contract_event || evidence.unknown || external > 0 || unknown_order
            || evidence.update.execution.as_deref() == Some("CALCULATED")
            || matches!(
                event,
                Some("MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            ) || (event == Some("ACCOUNT_UPDATE") && !paired_account && !defer_account);
        // Commit the risk lock before this private frame can advance the
        // model. Otherwise a stale account health snapshot could authorize a
        // decision in between observing the event and applying its halt.
        if requires_account_refresh {
            eprintln!(
                "account refresh required: private event {event:?}, external {external}, unknown order \
                 {unknown_order}, foreign contract {foreign_contract_event}, private evidence refresh \
                 {private_refresh}"
            );
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        let halt = match event {
            Some("MARGIN_CALL") => Some(MARGIN_CALL_HALT),
            Some("ACCOUNT_CONFIG_UPDATE") => Some(ACCOUNT_MODE_HALT),
            Some("listenKeyExpired") => Some("private_connection_lost"),
            Some(
                "ALGO_UPDATE"
                | "STRATEGY_UPDATE"
                | "GRID_UPDATE"
                | "CONDITIONAL_ORDER_TRIGGER_REJECT",
            ) => Some(EXTERNAL_ALGO_HALT),
            _ => None,
        };
        if let Some(reason) = halt {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        // A venue forced close (ADL, liquidation, settlement) is a fact of its
        // own: it halts new risk with its cause, not only an account refresh.
        let mut forced: Vec<&'static str> = evidence
            .fills
            .iter()
            .filter_map(|f| f.client_id.as_deref())
            .chain(
                evidence
                    .orders
                    .iter()
                    .filter_map(|o| o.client_id.as_deref()),
            )
            .filter_map(forced_close_halt)
            .collect();
        // CALCULATED can identify a liquidation execution independently
        // of the shape of its client order ID. It proves a venue event,
        // not its cash settlement or the account's terminal wealth.
        if forced.is_empty() && !foreign_contract_event
            && evidence.update.execution.as_deref() == Some("CALCULATED")
        {
            forced.push(LIQUIDATION_EXECUTION_HALT);
        }
        forced.sort_unstable();
        forced.dedup();
        for reason in forced {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("private source sequence overflow")
            })?;
        let frame = Frame {
            epoch: self.private_epoch,
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: wall_time_ns.unwrap_or(0),
            exchange_time_ns: evidence
                .transaction_ms
                .or(evidence.event_ms)
                .map(|ms| {
                    ms.checked_mul(1_000_000)
                        .ok_or("private exchange timestamp overflow")
                })
                .transpose()?,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
        };
        let source = frame.source.clone();
        let evidence_hash = frame.evidence_hash.clone();
        let prior_booking = engine.state().operating_ledger.last_booking_sequence();
        let execution = if own_fill_frame && fee_booked && !requires_account_refresh {
            match frame.facts.as_slice() {
                [mm_core::input::Fact::Fill { generation: Some(_), trade, .. }, ..]
                    if trade.maker == Some(true) && trade.fee.is_some()
                        && trade.managed_order_id.is_some() && trade.native_trade_id.is_some()
                        && trade.forced_close_reason.is_none() => trade.execution_ms.map(|ms| (trade.id,ms)),
                _ => None,
            }
        } else { None };
        let delta = self.own_execution.filter(|cut| paired_account && !requires_account_refresh
            && frame.facts.is_empty() && Some(cut.transaction_ms) == evidence.transaction_ms);
        let result = self.apply_frame(engine, frame, apply_ns, false, true);
        let committed = engine
            .state()
            .source_sequences
            .get(&source)
            .is_some_and(|(s, h)| *s == sequence && *h == evidence_hash);
        if committed {
            // A post-commit model or health error cannot roll back the facts.
            self.last_private_transport_ns = receive_ns;
            let state = engine.state();
            self.own_execution = execution.and_then(|(trade,transaction_ms)| {
                let booking = state.operating_ledger.last_booking_sequence()?;
                if Some(booking) == prior_booking || result.is_err() { return None; }
                let cut = BookingCut { transaction_ms, trade, booking,
                    position:state.ledger.position, cash_events:state.ledger.cash_event_count() };
                cut.current(state).then_some(cut)
            });
            self.paired_delta = delta.filter(|cut| result.is_ok() && cut.current(state))
                .and_then(|cut| evidence.account.clone().map(|a| (sequence,cut,a)));
            if own_fill_frame && let Some((cursor,ms,packet)) = self.deferred_account.take() {
                let proof = check_order_delta(&self.binding, state, &packet);
                if proof == Ok(OrderDelta::Confirmed) && let Some(cut) = self.own_execution.filter(|cut| Some(cut.transaction_ms) == ms) {
                    self.paired_delta = Some((cursor,cut,packet));
                    self.own_execution = None;
                } else if proof != Ok(OrderDelta::Confirmed) {
                    // A fee-bearing report can settle just one of several
                    // already booked TRADE_LITEs. No refreshed authority or
                    // new risk while the matching packet is held.
                    if result.is_ok() && !requires_account_refresh
                        && (!fee_booked || (proof == Ok(OrderDelta::AwaitingFees)
                            && state.halted.is_empty() && state.position_confirmed
                            && ms.is_some() && ms == evidence.transaction_ms))
                    {
                        self.deferred_account = Some((cursor,ms,packet));
                        return result;
                    }
                    let reason = proof.err().unwrap_or_else(|| "unresolved fee lineage".into());
                    eprintln!("account refresh required: held ACCOUNT_UPDATE: {reason}");
                    engine.apply(Event::Trip {
                        reason: "account_refresh_required".into(),
                    })?;
                }
            }
        } else if defer_account || deferred {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        result
    }
}
