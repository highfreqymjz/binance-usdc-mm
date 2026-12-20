use super::*;

impl State {
    /// Recover the settled native boundary for an exact generation from the
    /// durable terminal index, including when its WAL record was compacted.
    pub fn settled_native_terminal(&self, key: &OrderKey) -> Result<Option<SettledNativeTerminal>> {
        Ok(self.settled_reports.get(&key.id)?
            .filter(|report| &report.order == key)
            .and_then(|report| self.attributed_terminal(&report)))
    }

    // Exhaustion settles the native quantity, but is not proof that the
    // previous generation won the amendment race. Keep the archive intact
    // without emitting a generation-specific label, including after restart.
    fn attributed_terminal(&self, report: &TerminalReport) -> Option<SettledNativeTerminal> {
        let terminal = report.settled_native_terminal()?;
        if self.order_generation_commands(report.order.id)
            .any(|intent| intent.status == CommandStatus::TerminalUnknown)
        {
            return None;
        }
        Some(terminal)
    }

    /// Venue price in atoms. A market reduction stores the risk mark in
    /// ManagedOrder, but the venue reports zero for its absent limit.
    pub fn venue_order_price(&self, id: u64) -> Result<i64> {
        let managed = self.orders.get(&id).ok_or("unknown venue order")?;
        if managed.reduce_only {
            match self.commands.get(&id).map(|intent| &intent.command.action) {
                Some(Action::Reduce { limit: None, .. }) => return Ok(0),
                Some(Action::Reduce { limit: Some(_), .. }) => {}
                _ => return Err("reduce order lacks its originating command".into()),
            }
        }
        Ok(managed.price)
    }

    pub fn terminal_report_count(&self) -> usize {
        self.terminal_reports.len() + self.settled_reports.len()
    }

    /// The ledger checks net position and each order checks its cumulative
    /// quantity independently. Also prove the identity join in both directions,
    /// without building another index over historical executions.
    pub(crate) fn validate_execution_ownership(&self) -> Result<()> {
        let mut remaining = self.orders.values().try_fold(0usize, |count, managed| {
            count.checked_add(managed.order.trades().count())
                .ok_or("recovered execution count overflow")
        })?;
        self.ledger.visit_executions(|trade| {
            if trade.forced_close_reason.is_some() { return Ok(()); }
            let managed = trade.managed_order_id.and_then(|id| self.orders.get(&id))
                .ok_or("recovered execution lacks a managed order")?;
            if managed.order.side != trade.side || managed.order.trade_quantity(trade.id) != Some(trade.quantity) {
                return Err("recovered order and ledger execution disagree".into());
            }
            remaining = remaining.checked_sub(1).ok_or("execution missing from recovered orders")?;
            Ok(())
        })?;
        if remaining != 0 { return Err("recovered order execution lacks a unique ledger entry".into()); }
        Ok(())
    }

    pub(crate) fn validate_settled_reports(&self) -> Result<()> {
        self.settled_reports.visit(|id, report| {
            if self.terminal_reports.contains_key(id) || self.terminal_report_unsettled(*id, report) {
                return Err("archived terminal report conflicts with recovered order".into());
            }
            Ok(())
        })
    }

    pub(crate) fn archive_recovered_terminal_reports(&mut self) -> Result<()> {
        let reports = self.terminal_reports.clone();
        for (&id, report) in &reports {
            if !self.terminal_report_unsettled(id, report) {
                self.settled_reports.insert(&id, report)?;
                self.terminal_reports.remove(&id);
            }
        }
        Ok(())
    }

    pub(crate) fn release_recovered_send_state(&mut self) {
        for (&id, intent) in &self.commands.clone() {
            if intent.has_retired_send_state() {
                if let Some(current) = self.commands.get_mut(&id) {
                    current.release_send_state();
                }
            }
        }
    }

    pub(super) fn record_terminal_report(&mut self, report: TerminalReport, joint_frame: bool) -> Result<()> {
        let id = report.order.id;
        let managed = self.orders.get(&id).ok_or("terminal order unknown")?;
        if managed.generation != report.order.generation
            || report.evidence.trim().is_empty()
            || report.total <= 0
            || report.total != managed.order.total
                && !matches!(managed.order.pending,
                Pending::Amend { new_total } | Pending::UnknownAmend { new_total } if new_total == report.total)
            || report.filled < managed.order.filled
            || report.filled > report.total
            || !matches!(
                report.status.as_str(),
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            )
            || report.status == "FILLED" && report.filled != report.total
            || report.status == "REJECTED" && report.filled != 0
        {
            return Err("terminal evidence conflicts with managed order".into());
        }
        let archived = if self.terminal_reports.contains_key(&id) { None }
            else { self.settled_reports.get(&id)? };
        if let Some(receipt) = &report.receipt {
            let intent = self
                .commands
                .get(&receipt.command_id)
                .ok_or("terminal command unknown")?;
            let repeated_receipt = self.terminal_reports.get(&id).or(archived.as_ref()).is_some_and(|old| {
                old.order == report.order
                    && old.total == report.total
                    && old.filled == report.filled
                    && old.status == report.status
                    && old.receipt.as_ref().is_some_and(|r| {
                        r.command_id == receipt.command_id && r.outcome == receipt.outcome
                    })
            }) && intent.receipt.as_ref().is_some_and(|r| {
                r.command_id == receipt.command_id
                    && r.outcome == receipt.outcome
                    && r.total == receipt.total
                    && r.filled == receipt.filled
                    && r.terminal == receipt.terminal
            });
            if receipt.total != report.total
                || receipt.filled != report.filled
                || !receipt.terminal
                || receipt.evidence != report.evidence
                || Self::command_order_id(&intent.command) != id
                || !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) && !repeated_receipt
            {
                return Err("terminal receipt identity mismatch".into());
            }
            if receipt.outcome == ReceiptOutcome::AmendCancelled
                && (report.status != "CANCELED"
                    || !matches!(&intent.command.action, Action::Amend { key, .. }
                        if key == &report.order))
            {
                return Err(
                    "amendment cancellation must identify the original cancelled order".into(),
                );
            }
            let expected_total = match &intent.command.action {
                Action::Post { lots, .. } | Action::Reduce { lots, .. } => {
                    lots.checked_mul(self.config.contract.units().lot)
                }
                Action::Amend { total_lots, .. } if receipt.outcome == ReceiptOutcome::Accepted => {
                    total_lots.checked_mul(self.config.contract.units().lot)
                }
                _ => Some(managed.order.total),
            };
            if expected_total != Some(report.total)
                || receipt.outcome == ReceiptOutcome::Rejected
                    && !matches!(
                        intent.command.action,
                        Action::Amend { .. } | Action::Post { .. } | Action::Reduce { .. }
                    )
                || receipt.outcome == ReceiptOutcome::Rejected
                    && matches!(
                        intent.command.action,
                        Action::Post { .. } | Action::Reduce { .. }
                    )
                    && report.filled != 0
            {
                return Err("terminal receipt changes durable command".into());
            }
        }
        let has_missing_fills = managed.order.filled < report.filled;
        let mut archived = archived;
        if let Some(previous) = self.terminal_reports.get_mut(&id).or(archived.as_mut()) {
            if previous.order != report.order
                || previous.total != report.total
                || previous.filled != report.filled
                || previous.status != report.status
                || previous
                    .receipt
                    .as_ref()
                    .zip(report.receipt.as_ref())
                    .is_some_and(|(a, b)| a.command_id != b.command_id || a.outcome != b.outcome)
            {
                return Err("conflicting cumulative terminal evidence".into());
            }
            let mut updated = false;
            if previous.receipt.is_none() && report.receipt.is_some() {
                previous.receipt = report.receipt;
                updated = true;
            }
            let new_native_time = previous.native_zero_fill_ms.is_none()
                && previous.native_positive_fill_ms.is_none()
                && (report.native_zero_fill_ms.is_some() || report.native_positive_fill_ms.is_some());
            if new_native_time {
                previous.native_zero_fill_ms = report.native_zero_fill_ms;
                previous.native_positive_fill_ms = report.native_positive_fill_ms;
                updated = true;
            }
            if updated && let Some(archived) = &archived {
                self.settled_reports.replace(&id, archived)?;
                if new_native_time && let Some(terminal) = self.attributed_terminal(archived) {
                    self.settled_native_terminals.push(terminal);
                }
            }
        } else {
            self.terminal_reports.insert(id, report);
            self.refresh_order_indexes(id);
        }
        if has_missing_fills {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
        }
        self.settle_terminal_after_fact(id, joint_frame)
    }

    pub(super) fn settle_terminal_after_fact(&mut self, id: u64, joint_frame: bool) -> Result<()> {
        if let Err(reason) = self.settle_terminal_report(id, joint_frame) {
            if reason.starts_with(crate::history_file::STORAGE_ERROR) {
                return Err(reason);
            }
            self.refresh_order_indexes(id);
            // A delayed or ambiguous amendment can prevent matching a terminal
            // claim to the current generation. Keep authoritative executions
            // and receipts; reconciliation must resolve the conflict, never
            // roll those financial facts back to preserve a model projection.
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
            self.apply_inner(&Event::ModelFault {
                reason: format!("terminal settlement: {reason}"),
            })?;
        } else if let Some(report) = self.terminal_reports.get(&id)
            && !self.terminal_report_unsettled(id, report)
        {
            self.settled_reports.insert(&id, report)?;
            if let Some(terminal) = self.attributed_terminal(report) {
                self.settled_native_terminals.push(terminal);
            }
            self.terminal_reports.remove(&id);
            self.refresh_order_indexes(id);
        }
        Ok(())
    }

    fn settle_terminal_report(&mut self, id: u64, joint_frame: bool) -> Result<()> {
        let Some(report) = self.terminal_reports.get(&id).cloned() else {
            return Ok(());
        };
        let managed = self.orders.get(&id).ok_or("terminal order disappeared")?;
        if managed.generation != report.order.generation || managed.order.filled > report.filled {
            return Err("execution exceeds reported terminal identity or quantity".into());
        }
        if managed.order.filled < report.filled {
            return Ok(());
        }
        if managed.order.terminal
            && managed.order.pending == Pending::None
            && managed.order.total == report.total
        {
            return Ok(());
        }
        let closed = || Event::OrderClosed {
            order_id: id,
            generation: report.order.generation,
            total: report.total,
            filled: report.filled,
            evidence: report.evidence,
        };
        if let Some(receipt) = report.receipt {
            let intent = self
                .commands
                .get(&receipt.command_id)
                .ok_or("terminal command disappeared")?;
            if matches!(
                intent.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            ) {
                self.apply_scoped(&Event::Receipt(receipt), joint_frame)?;
            } else if intent.status == CommandStatus::Confirmed
                && receipt.outcome.confirms_command()
                && managed.order.pending == Pending::None
            {
                // A nonterminal ACK/query can confirm the command between
                // the terminal notification and its late executions. Keep
                // that command receipt, then close from the cumulative report.
                self.apply_scoped(&closed(), joint_frame)?;
            } else if !managed.order.terminal
                || managed.order.total != report.total
                || (intent.status == CommandStatus::Rejected) == receipt.outcome.confirms_command()
            {
                return Err("resolved command conflicts with terminal report".into());
            }
        } else if managed.order.pending == Pending::None {
            self.apply_scoped(&closed(), joint_frame)?;
        } else {
            self.position_confirmed = false;
            self.health = None;
            self.safety.health = None;
            self.halted.insert("account_refresh_required".into());
        }
        Ok(())
    }
}
