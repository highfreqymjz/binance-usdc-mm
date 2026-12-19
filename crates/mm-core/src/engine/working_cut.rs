use super::*;

impl State {
    /// Fingerprint of the own order and command facts a decision was taken
    /// on: a change ends the hold on the decision before its review.
    /// Identity of the own orders, commands and venue sweep a decision acts
    /// on. Version 2 leaves out when conditional orders were last read: the
    /// light refresh renews that every few seconds without changing what
    /// exists, and its freshness is enforced by account health instead.
    pub fn execution_signature(&self) -> Result<String> {
        self.execution_signature_cache
            .get_or_init(|| {
                let sweep = &self.venue_sweep;
                self.execution_fingerprint(&sweep.execution_key())
                    .map(|fingerprint| format!("active-v2:{fingerprint}"))
                    .map_err(|error| error.to_string())
            })
            .clone()
            .map_err(Into::into)
    }

    /// Scheduling only. A fresh reconciliation sweep alone does not change
    /// the outstanding generations or the pending-command support.
    pub fn release_order_root(&self) -> Result<Option<String>> {
        if self.active_orders().len() == 0 && self.pending_commands().next().is_none() {
            return Ok(None);
        }
        self.execution_fingerprint(&()).map(Some)
    }

    fn execution_fingerprint(&self, sweep: &impl Serialize) -> Result<String> {
        let orders = SerializeIterator(self.active_orders().map(|(id, order)| (
            *id, order.generation, order.price, order.order.total, order.order.filled,
            order.order.pending,
        )));
        let commands = SerializeIterator(self.pending_commands().map(|(id, intent)| (id, intent.status)));
        crate::joint::controller::fingerprint(&(orders, commands, sweep))
    }

    /// The market and account facts a decision binds (`DecisionRecord::
    /// economic_observation`), as of this state.
    pub fn economic_observation(&self) -> Result<String> {
        let headroom = self.pending_command_headroom();
        self.economic_observation_with_headroom(headroom)
    }

    pub(super) fn economic_observation_with_headroom(&self, pending_command_headroom: usize) -> Result<String> {
        if let Some((cached_headroom, result)) = self.economic_observation_cache.get()
            && *cached_headroom == pending_command_headroom
        {
            return result.clone().map_err(Into::into);
        }
        let result = crate::joint::controller::fingerprint(&(
            (self.book.epoch, self.book.sequence, self.book.receive_ns, &self.book.invalid),
            (&self.last_ticker, &self.last_public_trade, self.service_through_ms),
            (&self.official_mark, &self.reference_price, &self.funding_forecast),
            (&self.health, self.position_confirmed, self.ledger.position, self.ledger.cash_product_atoms),
            pending_command_headroom,
        )).map_err(|error| error.to_string());
        let _ = self.economic_observation_cache.set((pending_command_headroom, result.clone()));
        result.map_err(Into::into)
    }


    /// The only permitted delta is rollback of the unsent peer. This
    /// detaches the working fingerprint, never renews the authorization.
    /// The surviving maker must still pass current_target and funding.
    pub(super) fn independent_peer(&self, id: u64) -> Option<u64> {
        let local = self.commands.get(&id)?;
        let peer = local.prepared_working_cut.as_ref()?.peer?;
        let other = self.commands.get(&peer)?;
        if local.status != CommandStatus::Prepared || local.attempted_ns.is_some()
            || local.sent_ns.is_some() || other.sent_ns.is_some()
            || !matches!(other.status, CommandStatus::Prepared | CommandStatus::Attempted)
            || other.prepared_working_cut.as_ref()?.peer != Some(id)
            || !other.is_ordinary() || !local.is_ordinary()
            || local.decision_certificate.is_none()
            || other.decision_certificate != local.decision_certificate
            || other.decision_sequence != local.decision_sequence
            || Self::command_order_id(&local.command) == Self::command_order_id(&other.command)
        {
            return None;
        }
        self.check_prepared_working_cut(other).ok()?;
        Some(peer)
    }

    pub(super) fn prepared_working_cut(&self, command_id: u64, peer: Option<u64>) -> Result<PreparedCut> {
        // Normalize only the acceptance of the exact unfilled sibling Post.
        // Its price, size, identity and funded liability stay in the cut.
        let mut accepted = None;
        if let Some(id) = peer {
            let other = self.commands.get(&id).ok_or("prepared sibling absent")?;
            if other.status == CommandStatus::Confirmed {
                let Action::Post {key,..} = &other.command.action else {
                    return Err("prepared sibling changed generation or cancelled".into());
                };
                let same = self.commands.get(&command_id).is_some_and(|this|
                    this.is_ordinary() && this.decision_certificate == other.decision_certificate
                    && this.created_ns == other.created_ns);
                if !same || other.sent_ns.is_none()
                    || !other.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::Accepted
                        && !r.terminal && r.filled == 0)
                    || !self.orders.get(&key.id).is_some_and(|o| o.generation == key.generation
                        && o.order.pending == Pending::None && !o.order.terminal && o.order.filled == 0)
                { return Err("prepared sibling changed exposure".into()); }
                accepted = Some(key.id);
            } else if !matches!(other.status,CommandStatus::Prepared|CommandStatus::Attempted) {
                return Err("prepared sibling no longer available".into());
            }
        }
        let orders = SerializeIterator(self.active_orders().map(|(id, order)| {
            let pending = if accepted == Some(*id) { Pending::Place } else { order.order.pending };
            (*id, order.generation, order.price, order.order.total, order.order.filled, pending)
        }));
        let other_commands = SerializeIterator(self.pending_commands()
            .filter(|(id, _)| *id != command_id && Some(*id) != peer)
            .map(|(id, intent)| (id,intent.status)));
        // What the command means and whether it may be sent: the book's
        // identity and validity, the model, the position, every own order
        // and every other command. The public market's content (book
        // levels, tickers, prints, marks, features) is not part of it: it
        // changes every few milliseconds, the command waits 70–150 ms for
        // its attempt to become durable, and bound to that content 9 of 11
        // commands were revoked before they left (Tokyo 01:51 UTC). A quote
        // priced a moment ago is re-priced by the next decision; the price
        // band, the risk gates and the review deadline are checked at the
        // send on their own.
        let market_inputs = self.market.as_ref().map(|market| (&market.model_sha256, &market.degraded));
        use crate::joint::controller::fingerprint;
        Ok(PreparedCut {
            peer,
            book: fingerprint(&(self.book.epoch, &self.book.invalid))?,
            market: fingerprint(&(market_inputs, self.model_since_ns))?,
            position: (self.position_confirmed, self.ledger.position),
            orders: fingerprint(&orders)?,
            commands: fingerprint(&other_commands)?,
            sweep: self.venue_sweep.execution_key(),
            execution: fingerprint(&SerializeIterator(self.execution.orders.values().map(|order| {
                (order.order_id, order.generation, order.side, order.price_ticks, order.remaining_lots,
                    order.filled_lots, order.resting && accepted != Some(order.order_id),
                    order.command_pending || accepted == Some(order.order_id), order.reduce_only)
            })))?,
        })
    }

    pub(super) fn check_prepared_working_cut(&self, intent: &Intent) -> Result<()> {
        if let Some(cut) = &intent.prepared_working_cut {
            cut.verify(&self.prepared_working_cut(intent.command.id,cut.peer)?)?;
        } else if intent.decision_certificate.is_some() {
            return Err("ordinary economic command lacks its prepared valuation cut".into());
        }
        Ok(())
    }


    pub fn working_transition_cut(&self) -> Result<String> {
        if let Some(cut) = self.working_transition_cut_cache.get() {
            return cut.clone();
        }
        let execution_signature = self.execution_signature()?;
        let economic_observation = self.economic_observation()?;
        self.working_transition_cut_from(&execution_signature, &economic_observation)
    }

    pub(super) fn working_transition_cut_from(&self, execution_signature: &str, economic_observation: &str) -> Result<String> {
        self.working_transition_cut_cache.get_or_init(|| {
            crate::joint::controller::fingerprint(&(
                execution_signature, economic_observation, SerializeIterator(self.execution.orders.values()),
            ))
        }).clone()
    }

    pub fn decision_review_at(&self, now_ns: u64) -> Result<u64> {
        let Some(last) = &self.last_decision else {
            return Ok(now_ns);
        };
        // An elapsed deadline already forces a decision. At the same
        // timestamp still compare the facts before coalescing events.
        if now_ns != last.decision.now_ns && now_ns >= last.reevaluate_ns {
            return Ok(now_ns);
        }
        // A fill and a market update may share the decision timestamp.
        // Coalesce identical observations only after comparing their state.
        if last.execution_signature != self.execution_signature()?
            || last.economic_observation != self.economic_observation()?
            || !self.decision_basis_sha256(now_ns)
                .is_ok_and(|basis| basis == last.decision.basis_sha256)
        {
            return Ok(now_ns);
        }
        if last.decision.now_ns == now_ns {
            return now_ns.checked_add(1).ok_or_else(|| "decision review clock exhausted".into());
        }
        Ok(last.reevaluate_ns)
    }

    /// Exclusive write deadline shared with recovery. Send-time checks
    /// separately revalidate the current model, control and authorization.
    pub fn feedback_review_deadline_ns(&self, id: u64) -> Result<u64> {
        let intent = self.commands.get(&id).ok_or("missing feedback intent")?;
        if intent.command.id != id { return Err("invalid originating Maker intent".into()); }
        self.maker_review(intent).map(|(_, _, deadline)| deadline)
    }

    pub(super) fn maker_review<'a>(&self, intent: &'a Intent) -> Result<(&'a DecisionCertificate, &Model, u64)> {
        let certificate = intent.decision_certificate.as_ref().ok_or("missing Maker certificate")?;
        // apply_decision checks the chosen plan and binds the certificate and
        // its review deadline to this intent in the same durable transition.
        if !matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
            || certificate.checked_ns > intent.created_ns
            || !certificate.risk_increasing
        {
            return Err("invalid originating Maker intent".into());
        }
        let model = self.model.as_deref().ok_or("no installed model for new risk")?;
        Ok((certificate, model, intent.expires_ns.min(certificate.expires_ns)))
    }
    pub fn safety_sendable(&self, command_id: u64, now: u64) -> bool {
        let Some(intent) = self.commands.get(&command_id) else {
            return false;
        };
        if intent.status != CommandStatus::Prepared
            || now >= intent.expires_ns
            || intent.rule_version != self.config.contract.identity.rules_version
            || self.check_installation_flags(intent).is_err()
        {
            return false;
        }
        match &intent.command.action {
            Action::Cancel { .. } => self.check_cancel_intent(intent, now).is_ok(),
            Action::Reduce { side, lots, .. } => lots
                .checked_mul(self.config.contract.units().lot)
                .is_some_and(|quantity| self.check_reduce(command_id, *side, quantity).is_ok()),
            _ => false,
        }
    }
}
