use super::*;

impl State {
    pub(super) fn restore_runtime_indexes(&self) {
        self.pending_command_index();
        self.active_order_ids();
        self.unsettled_terminal_ids();
    }

    pub(super) fn order_indexes(&self) -> &OrderIndexes {
        self.order_indexes.get_or_init(|| {
            let mut indexes = OrderIndexes::default();
            for (&id, order) in &self.orders {
                indexes.update(id, Some(order));
            }
            indexes
        })
    }

    pub(super) fn active_order_ids(&self) -> &imbl::OrdSet<u64> {
        &self.order_indexes().active
    }

    pub(super) fn refresh_order_indexes(&mut self, id: u64) {
        self.refresh_order_membership(id);
        self.refresh_own_displayed(id);
    }

    pub(super) fn refresh_order_membership(&mut self, id: u64) {
        if let Some(indexes) = self.order_indexes.get_mut() {
            indexes.update(id, self.orders.get(&id));
        }
        if self.unsettled_terminal_ids.get().is_some() {
            let unsettled = self
                .terminal_reports
                .get(&id)
                .is_some_and(|report| self.terminal_report_unsettled(id, report));
            if let Some(ids) = self.unsettled_terminal_ids.get_mut() {
                if unsettled {
                    ids.insert(id);
                } else {
                    ids.remove(&id);
                }
            }
        }
    }

    pub(super) fn refresh_own_displayed(&mut self, id: u64) {
        if let Some(cached) = self.own_displayed.take() {
            if let Ok(mut index) = cached {
                let next = match self.orders.get(&id) {
                    Some(managed) => self.display_bounds_for_order(id, managed),
                    None => Ok((None, None)),
                };
                let updated = next.and_then(|(next, certain)| index.replace(id, next, certain)).map(|_| index);
                self.own_displayed = OnceLock::from(updated);
            }
        }
    }

    /// Managed orders that may still execute, in ascending order ID.
    pub fn active_orders(&self) -> impl ExactSizeIterator<Item = (&u64, &ManagedOrder)> + Clone + '_ {
        self.active_order_ids()
            .iter()
            .map(|id| (id, &self.orders[id]))
    }

    /// Orders requiring a venue lookup when omitted from a recovery window.
    pub fn recovery_order_ids(&self) -> impl Iterator<Item = u64> + '_ {
        let indexes = self.order_indexes();
        indexes.active.iter().chain(indexes.terminal_pending.iter()).copied()
    }

    pub(super) fn pending_command_index(&self) -> &PendingCommandIndex {
        self.pending_command_index.get_or_init(|| {
            let mut index = PendingCommandIndex::default();
            for (&id, intent) in &self.commands {
                let order_id = Self::command_order_id(&intent.command);
                index.note_command(&intent.command);
                if matches!(
                    intent.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                ) {
                    index.insert(id, order_id);
                }
            }
            index
        })
    }

    /// Unknown delivery never enters a non-delivery cell. The control
    /// inputs consume only the handoff counts, never reason strings.
    pub fn peer_delivery_metrics(&self)->serde_json::Value {
        serde_json::json!({
            "state_version": STATE_VERSION,
            "operations": ["post","cancel","amend"],
            "outcomes": ["not_sent","sent"],
            "by_first_second_outcome": self.delivery.paired.each_ref().map(|r|r.each_ref().map(|v|{
                let sent = v.iter().flatten().count();
                [v.len()-sent,sent]
            })),
            "protection_ns": self.delivery.protection_ns,
            "protection_observations": self.delivery.protection.len(),
            "single_observations": self.delivery.single.each_ref().map(|v|v.len()),
            "not_sent_reasons": self.pair_withdrawals,
        })
    }

    pub(super) fn remove_pending_command(&mut self, id: u64) {
        // A failed activation, local non-write, rejection or cancelled
        // amendment cannot expose the proposed generation. Retire only
        // its unexposed window, never its predecessor or an unknown send.
        if let Some(intent) = self.commands.get(&id)
            && (matches!(intent.status, CommandStatus::Abandoned | CommandStatus::Rejected)
                || intent.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::AmendCancelled))
            && let Some(sequence) = intent.decision_sequence
        {
            let proposed = match &intent.command.action {
                Action::Post { key, .. } => Some(*key),
                Action::Amend { key, new_generation, .. } => Some(crate::joint::control::OrderKey {
                    id: key.id, generation: *new_generation,
                }),
                Action::Cancel { .. } | Action::Reduce { .. } => None,
            };
            if let Some(key) = proposed {
                self.realized.attribution.abandon_entry(key, sequence);
            }
        }
        // Only retirement consumes delivery evidence. A proven local
        // non-write is a dispatch observation, never a venue rejection.
        let retired = self.commands.get(&id).filter(|i| i.has_retired_send_state());
        if let Some(next) = retired.filter(|i| i.is_ordinary())
            && let Some(cut) = &next.prepared_working_cut
        {
            let written = next.sent_ns.is_some();
            let not_sent = !written && next.receipt.as_ref()
                .is_some_and(|r| r.evidence.starts_with("not-sent:"));
            if cut.peer.is_none() && next.attempted_ns.is_some() && (written || not_sent) {
                Delivery::record(&mut Arc::make_mut(&mut self.delivery).single[delivery_op(next)],
                    next.sent_ns.map(|t| t.saturating_sub(next.created_ns)));
            } else if let Some(peer) = cut.peer
                && let Some(first) = self.commands.get(&peer)
                && let Some(first_sent) = first.sent_ns
                && next.sent_ns.is_none_or(|sent| (sent,id) > (first_sent,peer))
                && first.decision_sequence == next.decision_sequence
                && first.decision_certificate == next.decision_certificate
                && (written || next.status == CommandStatus::Abandoned || not_sent)
            {
                if next.sent_ns.is_none() {
                    let reason=next.resolved_evidence.as_deref().unwrap_or_default();
                    let cause=if first.status == CommandStatus::Rejected { "peer_rejected" }
                        else if matches!(first.command.action, Action::Post { .. })
                            && first.receipt.as_ref().is_some_and(|r|r.filled>0) { "peer_fill_observed" }
                        else if reason.contains("book epoch") { "book_changed" }
                        else if reason.contains("rate limit") || reason.contains("quota") { "request_quota" }
                        else if reason.contains("model") || reason.contains("publication") { "model_or_publication" }
                        else if reason.contains("margin") || reason.contains("equity") || reason.contains("funded") { "funding" }
                        else if reason.contains("inventory") || reason.contains("position") { "inventory" }
                        else if reason.contains("working generation") || reason.contains("sibling") { "working_change" }
                        else if reason.contains("WAL") { "wal" }
                        else if reason.contains("expired") || reason.contains("deadline") || reason.contains("window") { "deadline" }
                        else if reason.contains("ws-fapi") { "transport" }
                        else if next.attempted_ns.is_none() { "unclassified_before_attempt" }
                        else { "unclassified_after_attempt" };
                    let count=self.pair_withdrawals.entry(cause.to_owned()).or_default();
                    *count=count.saturating_add(1);
                }
                Delivery::record(&mut Arc::make_mut(&mut self.delivery).paired[delivery_op(first)][delivery_op(next)],
                    next.sent_ns.map(|t| t.saturating_sub(first.created_ns)));
            }
        }
        if retired.is_some() && let Some(intent) = self.commands.get_mut(&id) {
            intent.release_send_state();
        }
        if let Some(index) = self.pending_command_index.get_mut() {
            index.remove(id, Self::command_order_id(&self.commands[&id].command));
        }
    }

    /// A Post or Amend that is prepared or attempted but not yet answered.
    pub fn maker_write_in_flight(&self) -> bool {
        self.pending_commands().any(|(_, intent)| {
            matches!(intent.status, CommandStatus::Prepared | CommandStatus::Attempted)
                && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
        })
    }
    /// Unresolved commands in ascending command ID order.
    pub fn pending_commands(&self) -> impl Iterator<Item = (u64, &Intent)> + Clone + '_ {
        self.pending_command_index()
            .ids
            .iter()
            .map(|&id| (id, &self.commands[&id]))
    }

    /// Post and amendment intents for this order, including resolved attempts.
    pub fn order_generation_commands(&self, order_id: u64) -> impl Iterator<Item = &Intent> + '_ {
        self.pending_command_index()
            .generation_commands
            .get(&order_id)
            .into_iter()
            .flatten()
            .map(|id| &self.commands[id])
    }

    pub(crate) fn pending_commands_for_order(
        &self,
        order_id: u64,
    ) -> impl Iterator<Item = (u64, &Intent)> + '_ {
        self.pending_command_index()
            .by_order
            .get(&order_id)
            .into_iter()
            .flatten()
            .map(|&id| (id, &self.commands[&id]))
    }

    /// Unresolved send attempts for this managed order, ordered by command ID.
    pub fn attempted_commands_for_order(&self, order_id: u64) -> impl Iterator<Item = u64> + '_ {
        self.pending_commands_for_order(order_id)
            .filter(|(_, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                )
            })
            .map(|(id, _)| id)
    }

    /// Active and unknown send attempts in ascending command ID order.
    pub fn outstanding_attempts(&self) -> impl Iterator<Item = (u64, &Intent)> + '_ {
        self.pending_commands().filter(|(_, intent)| {
            matches!(
                intent.status,
                CommandStatus::Attempted | CommandStatus::Unknown
            )
        })
    }

    /// Attempts whose acknowledgement deadline elapsed, in command order.
    pub fn expired_attempts(&self, now_ns: u64) -> Vec<u64> {
        self.outstanding_attempts()
            .filter(|(_, intent)| {
                intent.status == CommandStatus::Attempted && now_ns >= intent.expires_ns
            })
            .map(|(id, _)| id)
            .collect()
    }

    pub fn command_order_id(command: &Command) -> u64 {
        match &command.action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => key.id,
            Action::Reduce { .. } => command.id,
        }
    }

    pub const MAX_CALIBRATION_INDEX_BYTES: u32 = 4 * 1024 * 1024;

    pub fn calibration_index_budget_bytes(&self) -> u32 {
        self.calibration_index_budget.unwrap_or(0)
    }
}
