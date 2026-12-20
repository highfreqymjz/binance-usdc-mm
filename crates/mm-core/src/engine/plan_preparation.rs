use super::*;

impl State {
    pub(crate) fn learns_order(&self, id: u64) -> bool {
        self.learning_origin.is_some_and(|origin| id > origin.order)
    }

    pub(crate) fn learns_command(&self, command: &Command) -> bool {
        self.learning_origin.is_some_and(|origin| command.id > origin.command)
            && self.learns_order(Self::command_order_id(command))
    }

    /// Exclude reconciliation actions targeting orders from a previous run.
    pub fn learning_commands(&self) -> impl Iterator<Item = (&u64, &Intent)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let floor = self.learning_origin.map_or(u64::MAX, |origin| origin.command);
        self.commands.range((Excluded(floor), Unbounded))
            .filter(move |(_, intent)| self.learns_command(&intent.command))
    }

    pub fn next_command_id(&self) -> Result<u64> {
        // A protective Reduce uses its command ID as its order ID.
        self.identity_watermarks.command.max(self.identity_watermarks.order)
            .checked_add(1).ok_or_else(|| "command id overflow".into())
    }

    pub(super) fn next_order_id(&self) -> Result<u64> {
        self.identity_watermarks.order
            .checked_add(1).ok_or_else(|| "order id overflow".into())
    }

    pub(super) fn check_new_identities(&self, plan: &Plan) -> Result<()> {
        let mut ids = self.identity_watermarks;
        for command in &plan.commands {
            if command.id <= ids.command || IdentityWatermarks::new_order(command).is_some_and(|id| id <= ids.order) {
                return Err("command or new order identity is below the durable allocation frontier".into());
            }
            ids.note(command);
        }
        Ok(())
    }

    /// Whether the last decision's `plan` still stands at `now`, for the
    /// status page. Once committed its commands are in the Core: each must
    /// be alive (not rejected or abandoned, and not past its expiry while
    /// unsent) and the Core's risk gate must hold on the obligations they
    /// left (`check_risk`). Before that, the plan must lie in the live
    /// decision's legal domain until `expires_ns` under the installed
    /// model (`check_live_plan`, with this cut's account and risk base).
    pub(crate) fn check_decision_plan_now(&self, plan: &Plan, now: u64, expires_ns: u64) -> Result<()> {
        let committed = plan.commands.iter().filter(|command| self.commands.contains_key(&command.id)).count();
        if committed == plan.commands.len() && committed > 0 {
            for command in &plan.commands {
                let intent = &self.commands[&command.id];
                match intent.status {
                    CommandStatus::Rejected | CommandStatus::Abandoned => {
                        return Err("a command of the last decision failed".into());
                    }
                    CommandStatus::TerminalUnknown => {
                        return Err("last decision command exhausted without a confirmed outcome".into());
                    }
                    CommandStatus::Waiting | CommandStatus::Prepared if now >= intent.expires_ns => {
                        return Err("a command of the last decision expired unsent".into());
                    }
                    _ => {}
                }
            }
            return self.check_risk(now);
        }
        if committed > 0 {
            return Err("the last decision's plan is only partly in the Core".into());
        }
        let model = self.model.as_deref().ok_or("no installed model")?;
        let account = self.account_obligations(now)?;
        let risk = self.check_model_available()
            .and_then(|_| self.plan_risk_cut(now, account.depth, account.funded_account.map(|(health, _, _)| health)));
        let mut overlay = Vec::new();
        self.check_live_plan(plan, now, expires_ns, model, &account.obligations, &risk, &self.maker_market(now), &mut overlay, None)
    }
    pub(super) fn venue_order_limit(&self, now: u64) -> usize {
        self.authority_sources.get("/fapi/v1/exchangeInfo")
            .filter(|proof| proof.receive_ns <= now && proof.valid_until_ns.is_some_and(|end| now < end))
            .and_then(|proof| proof.max_open_orders)
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(0)
    }

    /// Protect every live, pending or unsettled identity. A fresh Prepared
    /// Post occupies its side's already reserved prospective slot. Attempt
    /// turns it into a live liability and the next tick reserves a new slot
    /// before admitting more work. Real footprint changes remain durable.
    pub fn protection_order_scope(&self) -> Result<u64> {
        let mut ids: std::collections::BTreeSet<_> = self.active_order_ids().iter().copied().collect();
        ids.extend(self.unsettled_terminal_ids().iter().copied());
        let mut prospective = [1u64; 2];
        for (_, intent) in self.pending_commands() {
            let id = Self::command_order_id(&intent.command);
            ids.insert(id);
            // activate_prechecked has already installed the local Place
            // in orders and active_order_ids. It is still unsent.
            if intent.status == CommandStatus::Prepared && intent.is_ordinary()
                && intent.attempted_ns.is_none()
                && let Action::Post { key, side, .. } = intent.command.action
                && self.orders.get(&id).is_some_and(|m| m.generation == key.generation
                    && m.order.pending == Pending::Place && !m.order.terminal
                    && m.order.filled == 0 && m.order.side == i64::from(side))
            {
                prospective[usize::from(side < 0)] = 0;
            }
        }
        u64::try_from(ids.len()).ok().and_then(|count| count.checked_add(prospective.iter().sum()))
            .ok_or_else(|| "protection order scope overflow".into())
    }

    /// A quote replacement can carry a cancel for the old order and a post
    /// for the replacement. The venue-backed order limit bounds both sets.
    pub(super) fn pending_command_headroom(&self) -> usize {
        self.venue_order_limit(self.clock_ns).saturating_mul(2)
            .saturating_sub(self.pending_command_index().ids.len())
    }

    pub(super) fn validate_plan_prefix(&self, plan: &Plan, now: u64, expires: u64) -> Result<usize> {
        if now < self.clock_ns {
            return Err("core monotonic clock regression".into());
        }
        if expires <= now {
            return Err("expired core intent".into());
        }
        // Reject identities known to the Core and duplicates within this plan.
        plan.validate_after(|id| self.commands.contains_key(&id))?;
        let makers = plan.commands.iter().filter(|command| {
            matches!(command.action, Action::Post { .. } | Action::Amend { .. })
        }).count();
        let headroom = if makers > 0 {
            self.pending_command_headroom()
        } else {
            // One cancel per live target and at most one position reduction.
            self.active_order_ids().len().saturating_add(1)
        };
        if plan.commands.len() > headroom {
            return Err("plan exceeds available command capacity".into());
        }
        Ok(makers)
    }

    pub(super) fn prepare(&mut self, plan: &Plan, now: u64, expires: u64, origin: CommandOrigin, decision_sequence: Option<u64>) -> Result<()> {
        self.validate_plan_prefix(plan, now, expires)?;
        self.clock_ns = now;
        for command in &plan.commands {
            let cancel = matches!(command.action, Action::Cancel { .. });
            let version = if cancel {
                self.health.as_ref().map_or(0, |h| h.facts_version)
            } else if matches!(command.action, Action::Reduce { .. }) {
                // Reducing needs a confirmed position, not fresh health, fees
                // or a clean order reconciliation: those only gate new risk.
                if !self.position_confirmed {
                    return Err("reduce requires a reconciled position".into());
                }
                self.health.as_ref().map_or(0, |h| h.facts_version)
            } else {
                self.healthy(now)?.facts_version
            };
            if let Some(index) = self.pending_command_index.get_mut() {
                let order_id = Self::command_order_id(command);
                index.note_command(command);
                index.insert(command.id, order_id);
            }
            self.identity_watermarks.note(command);
            self.commands.insert(
                command.id,
                Intent {
                    origin,decision_sequence,
                    protection_reason: match origin {
                        CommandOrigin::Protective if self.protective_cancel_ttl_ns.is_none() =>
                            Some("maker_review_expired".into()),
                        CommandOrigin::Protective => self.protection_reason.clone(),
                        _ => None,
                    },
                    decision_certificate: None,
                    command: command.clone(),
                    status: CommandStatus::Waiting,
                    created_ns: now,
                    attempted_ns: None,
                    sent_ns: None,
                    expires_ns: expires,
                    rule_version: self.config.contract.identity.rules_version,
                    account_version: version,
                    resolved_evidence: None,
                    receipt: None,
                    request_serial: None,
                    previous_price: None,
                    economic_cancel_filled: None,
                    prepared_working_cut: None,
                },
            );
        }
        self.activate_ready(now)?;
        self.invalidate_decision_inputs();
        if let Some(reason) = plan.commands.iter().find_map(|c| {
            self.commands
                .get(&c.id)
                .filter(|i| i.status == CommandStatus::Abandoned)
                .map(|i| i.resolved_evidence.clone().unwrap_or_default())
        }) {
            return Err(
                format!("control plan contains an illegal execution prefix: {reason}").into(),
            );
        }
        Ok(())
    }
    pub(super) fn activate_ready(&mut self, now: u64) -> Result<()> {
        let ids: Vec<_> = self
            .pending_commands()
            .filter(|(_, intent)| intent.status == CommandStatus::Waiting)
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            let intent = self.commands[&id].clone();
            if intent.status != CommandStatus::Waiting {
                continue;
            }
            let maker = matches!(
                intent.command.action,
                Action::Post { .. } | Action::Amend { .. }
            );
            if (maker
                && (self.healthy(now).is_err()
                    || self.waiting_quote_gate(&intent.command.action, now).is_err()))
                || (matches!(intent.command.action, Action::Reduce { .. })
                    && !self.position_confirmed)
            {
                continue;
            }
            // A fact event must never be rejected because a subsequent command
            // is now illegal. Activation failures abandon only the unsent child.
            match self.activate_prechecked(&intent, now) {
                Ok(()) => {
                    self.commands.get_mut(&id).ok_or("missing intent")?.status =
                        CommandStatus::Prepared;
                }
                Err(reason) => {
                    let item = self.commands.get_mut(&id).ok_or("missing intent")?;
                    item.status = CommandStatus::Abandoned;
                    item.resolved_evidence = Some(reason);
                    self.remove_pending_command(id);
                }
            }
        }
        Ok(())
    }
}
