use super::*;

impl State {
    // Duplicates and deferred evidence leave the sequence unchanged.
    pub(super) fn apply_receipt(&mut self, receipt: &Receipt, receive_ns: Option<u64>, joint_frame: bool) -> Result<()> {
        let refusal_without_quantity = receipt.outcome == ReceiptOutcome::Rejected && !receipt.terminal;
        if !(0..=receipt.total).contains(&receipt.filled)
            || receipt.total == 0 && !refusal_without_quantity
        {
            return Err("receipt cumulative quantity outside order total".into());
        }
        if receipt.effective_ms == Some(0) || receipt.placed_ms == Some(0) {
            return Err("receipt contains a zero venue clock".into());
        }
        if receipt.rejection_rule.as_ref().is_some_and(|rule| {
            rule.is_empty() || receipt.outcome != ReceiptOutcome::Rejected
        }) {
            return Err("rejection rule must accompany a rejected command".into());
        }
        let intent = self
            .commands
            .get(&receipt.command_id)
            .ok_or("unknown receipt command")?
            .clone();
        if let Some(receive_ns) = receive_ns
            && intent.attempted_ns.is_none_or(|attempt| receive_ns < attempt)
        {
            return Err("receipt acquisition precedes its durable attempt".into());
        }
        if intent.receipt.as_ref() == Some(receipt)
            && intent.resolved_evidence.is_some()
        {
            return Ok(());
        }
        if intent.status == CommandStatus::Confirmed {
            let (key, expected_total, expected_generation) = match &intent.command.action {
                Action::Amend { key, new_generation, total_lots, .. } => (
                    key,
                    total_lots.checked_mul(self.config.contract.units().lot)
                        .ok_or("receipt quantity overflow")?,
                    Some(*new_generation),
                ),
                Action::Post { key, lots, .. } => (
                    key,
                    lots.checked_mul(self.config.contract.units().lot)
                        .ok_or("receipt quantity overflow")?,
                    None,
                ),
                _ => return Err("only a confirmed post or amendment can receive later evidence".into()),
            };
            let prior = intent.receipt.as_ref().ok_or("confirmed command lacks receipt")?;
            let order = self.orders.get(&key.id).ok_or("receipt order absent")?;
            if receipt.evidence.trim().is_empty()
                || receipt.outcome != ReceiptOutcome::Accepted
                || prior.outcome != ReceiptOutcome::Accepted
                || receipt.total != expected_total
                || prior.total != receipt.total
                || receipt.terminal != prior.terminal
                || prior.terminal && receipt.filled != prior.filled
                // The private NEW event (with its effective time) and
                // the REST acknowledgement (without one) arrive in
                // either order; two stated times must agree.
                || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                || prior.placed_ms.zip(receipt.placed_ms).is_some_and(|(a, b)| a != b)
                || expected_generation.is_some_and(|generation| generation <= key.generation)
                || expected_generation.unwrap_or(key.generation) > order.generation
                // A later amendment has already advanced this order.
                // Historical private evidence can only supply its clock.
                || (expected_generation.unwrap_or(key.generation) < order.generation
                    && (receipt.filled != prior.filled || receipt.effective_ms.is_none()
                        || receipt.placed_ms != prior.placed_ms))
                || receipt.filled < prior.filled
            {
                return Err("later post or amendment evidence conflicts with confirmed command".into());
            }
            // Keep the effective time an earlier receipt stated.
            let missing_fills = receipt.filled > order.order.filled;
            let item = self.commands.get_mut(&receipt.command_id).ok_or("missing receipt command")?;
            let mut updated = receipt.clone();
            updated.effective_ms = updated.effective_ms.or(prior.effective_ms);
            updated.placed_ms = updated.placed_ms.or(prior.placed_ms);
            item.receipt = Some(updated);
            item.resolved_evidence = Some(receipt.evidence.clone());
            if missing_fills {
                self.position_confirmed = false;
                self.health = None;
                self.safety.health = None;
                self.halted.insert("account_refresh_required".into());
            }
            return Ok(());
        }
        if !matches!(
            intent.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || receipt.evidence.trim().is_empty()
        {
            return Err("receipt lacks attempt or authoritative evidence".into());
        }
        if receipt.effective_ms.is_some()
            && (!matches!(intent.command.action, Action::Amend { .. } | Action::Post { .. })
                || receipt.outcome != ReceiptOutcome::Accepted)
        {
            return Err("effective time belongs only to an accepted post or amendment".into());
        }
        if receipt.placed_ms.is_some()
            && (!matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                || receipt.outcome != ReceiptOutcome::Accepted)
        {
            return Err("book entry time belongs only to an accepted post or amendment".into());
        }
        let id = Self::command_order_id(&intent.command);
        let order = self.orders.get(&id).ok_or("receipt order absent")?;
        let booked_filled = order.order.filled;
        // A deferred receipt is already evidence for generation
        // timing. Validate the durable action before retaining it.
        let order_key = match &intent.command.action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => Some(key),
            Action::Reduce { .. } => None,
        };
        if order_key.is_some_and(|key| key.generation != order.generation) {
            return Err("receipt targets a stale order generation".into());
        }
        if receipt.outcome == ReceiptOutcome::Accepted {
            let expected_total = match &intent.command.action {
                Action::Post { lots, .. } | Action::Reduce { lots, .. } => lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("receipt quantity overflow")?,
                Action::Amend { total_lots, .. } => total_lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("receipt quantity overflow")?,
                Action::Cancel { .. } => order.order.total,
            };
            if receipt.total != expected_total {
                return Err("receipt changes durable order quantity".into());
            }
            if matches!(intent.command.action, Action::Cancel { .. }) && !receipt.terminal {
                return Err("cancel receipt is not terminal".into());
            }
        } else if receipt.outcome == ReceiptOutcome::AmendCancelled {
            if !matches!(intent.command.action, Action::Amend { .. })
                || !receipt.terminal || receipt.total != order.order.total
            {
                return Err("invalid amendment cancellation evidence".into());
            }
        } else if receipt.filled > booked_filled
            && (!matches!(intent.command.action, Action::Amend { .. } | Action::Cancel { .. })
                || receipt.terminal && matches!(intent.command.action, Action::Cancel { .. })
                || receipt.total != order.order.total)
        {
            return Err("rejection cannot establish these pending executions".into());
        }
        if receipt.terminal && receipt.filled < booked_filled {
            return Err("terminal cumulative quantity below booked fills".into());
        }
        if let Some(prior) = &intent.receipt
            && (prior.command_id != receipt.command_id
                || prior.outcome != receipt.outcome
                || prior.total != receipt.total
                || prior.terminal && (!receipt.terminal || prior.filled != receipt.filled)
                || prior.effective_ms.zip(receipt.effective_ms).is_some_and(|(a, b)| a != b)
                || prior.placed_ms.zip(receipt.placed_ms).is_some_and(|(a, b)| a != b)
                || prior.filled > receipt.filled)
        {
            return Err("conflicting deferred command receipt".into());
        }
        // The late report may omit a venue clock that was present in the
        // original deferred acknowledgement. Keep it in the resolved record.
        let mut merged = receipt.clone();
        merged.effective_ms = merged.effective_ms.or_else(|| intent.receipt.as_ref()?.effective_ms);
        merged.placed_ms = merged.placed_ms.or_else(|| intent.receipt.as_ref()?.placed_ms);
        let receipt = &merged;
        if receipt.filled > booked_filled {
            let item = self.commands.get_mut(&receipt.command_id).ok_or("missing receipt command")?;
            item.receipt = Some(receipt.clone());
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
            return Ok(());
        }
        let order = self.orders.get_mut(&id).ok_or("receipt order absent")?;
        if receipt.outcome == ReceiptOutcome::Accepted {
            let cumulative_filled = order.order.filled.max(receipt.filled);
            let terminal = receipt.terminal || cumulative_filled == receipt.total;
            order
                .order
                .reconcile(receipt.total, cumulative_filled, terminal)?;
            if let Action::Amend {
                new_generation,
                price,
                ..
            } = intent.command.action
            {
                order.generation = new_generation;
                order.price = price
                    .checked_mul(self.config.contract.units().tick)
                    .ok_or("price overflow")?;
            }
        } else if receipt.outcome == ReceiptOutcome::AmendCancelled {
            let Action::Amend { key, .. } = &intent.command.action else {
                return Err("amendment cancellation applied to another command kind".into());
            };
            if !receipt.terminal
                || key.generation != order.generation
                || receipt.total != order.order.total
                || !matches!(
                    order.order.pending,
                    Pending::Amend { .. } | Pending::UnknownAmend { .. }
                )
            {
                return Err(
                    "amendment cancellation changes the original order identity".into()
                );
            }
            // This confirms the command's cancellation effect, without
            // installing its requested price, total or new generation.
            // reconcile requires every individual execution to be booked.
            let cumulative_filled = order.order.filled.max(receipt.filled);
            order.order.reconcile(receipt.total, cumulative_filled, true)?;
            order.price = intent
                .previous_price
                .ok_or("amendment cancellation lacks original price")?;
        } else {
            let terminal_rejection_matches = match intent.command.action {
                Action::Amend { .. } => {
                    receipt.total == order.order.total
                        && receipt.filled == order.order.filled
                }
                Action::Post { lots, .. } | Action::Reduce { lots, .. } => {
                    lots.checked_mul(self.config.contract.units().lot)
                        == Some(receipt.total)
                        && receipt.total == order.order.total
                        && receipt.filled == 0
                        && order.order.filled == 0
                }
                Action::Cancel { .. } => false,
            };
            if receipt.terminal && !terminal_rejection_matches {
                return Err(
                    "rejected terminal receipt does not match the prior order".into()
                );
            }
            order.order.reject_command()?;
            if let Some(price) = intent.previous_price {
                order.price = price;
            }
            if receipt.terminal {
                let cumulative_filled = order.order.filled.max(receipt.filled);
                order.order.reconcile(receipt.total, cumulative_filled, true)?;
            }
        }
        self.refresh_order_indexes(id);
        let item = self
            .commands
            .get_mut(&receipt.command_id)
            .ok_or("missing receipt command")?;
        item.status = if receipt.outcome.confirms_command() {
            CommandStatus::Confirmed
        } else {
            CommandStatus::Rejected
        };
        if receipt.outcome.confirms_command()
            && matches!(intent.command.action, Action::Reduce { .. })
        {
            self.last_reduce_refusal = None;
        }
        item.resolved_evidence = Some(receipt.evidence.clone());
        item.receipt = Some(receipt.clone());
        self.remove_pending_command(receipt.command_id);
        self.requests.budget.resolve(
            &format!("core/{}", receipt.command_id),
            intent
                .request_serial
                .ok_or("missing receipt request serial")?,
        )?;
        if matches!(intent.command.action, Action::Reduce { .. })
            && receipt.outcome == ReceiptOutcome::Rejected
            && matches!(receipt.rejection_rule.as_deref(),
                Some("binance:-2022" | "binance:-2024" | "binance:-4118"))
        {
            // This refusal makes the current reduction basis uncertain.
            // Reconcile the position and obligations before the next
            // attempt. Repeated refusals latch cancel-only protection.
            self.position_confirmed = false;
            self.health = None;
            self.booked = None;
            self.safety.health = None;
            let repeated_after_reconciliation =
                self.last_reduce_refusal.as_ref().is_some_and(|(position, at, action)| {
                    *position == self.ledger.position && action == &intent.command.action
                        && self.recovery.as_ref().is_some_and(|report| {
                            report.issues.is_empty() && report.started_ns > *at
                                && intent.attempted_ns.is_some_and(|sent| report.completed_ns <= sent)
                        })
                });
            self.last_reduce_refusal = Some((self.ledger.position, self.clock_ns, intent.command.action.clone()));
            if repeated_after_reconciliation {
                self.halted.insert(REDUCE_REFUSED_HALT.into());
                self.safety.emergency_reason = Some(REDUCE_REFUSED_HALT.into());
            }
        }
        // The account health stays: risk checks compare its free
        // margin with every known obligation. Only matching
        // reconciled generations can offset prepaid principal.
        // Fills in the receipt were
        // handled above (`account_refresh_required`). Dropping it
        // here made every acknowledged Post trigger protective
        // cancels of the book until the next refresh.
        self.activate_ready(self.clock_ns)?;
        self.settle_terminal_after_fact(id, joint_frame)?;
        self.advance_sequence()
    }
}
