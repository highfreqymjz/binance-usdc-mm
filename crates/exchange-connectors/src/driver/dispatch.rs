use super::*;

/// The common identity check for staging a pair and sending its second leg.
/// Never retain these references across an Attempt or an ingress update.
fn prepared_pair(
    state: &mm_core::engine::State, command_id: u64,
) -> Option<(&mm_core::joint::control::Command, &mm_core::engine::Intent, &mm_core::engine::Intent)> {
    let record = state.last_decision.as_ref()?;
    let [a, b] = record.plan.commands.as_slice() else { return None };
    let (first, next) = if a.id == command_id { (a, b) }
        else if b.id == command_id { (b, a) } else { return None };
    let head = state.commands.get(&first.id)?;
    let peer = state.commands.get(&next.id)?;
    (peer.command == *next
        && head.decision_certificate == record.certificate
        && peer.decision_certificate == record.certificate
        && peer.status == mm_core::engine::CommandStatus::Prepared
        && peer.attempted_ns.is_none() && peer.sent_ns.is_none())
        .then_some((first, head, peer))
}

impl Driver {
    /// Authorize overlap only for the two actual commands of one
    /// economic decision. The regular scheduler still admits the next
    /// command, and its own durable Attempt and final checks still apply.
    pub(super) fn prepared_sibling(
        state: &mm_core::engine::State, first: &crate::execution::AsyncDispatch, now: u64,
    ) -> Option<u64> {
        use mm_core::engine::CommandStatus;
        if !first.awaiting_ws_answer() { return None; }
        let (sent, issued, pending) = prepared_pair(state, first.command_id())?;
        (issued.decision_certificate.is_some() && &issued.command == sent
            && issued.status == CommandStatus::Attempted && issued.sent_ns.is_some()
            && now < pending.expires_ns && now < issued.expires_ns)
            .then_some(pending.command.id)
    }

    /// A Maker command no Attempt was recorded for, which the venue gate
    /// refuses at `now`: Attempt checks it at a later clock than the
    /// scheduler that selected it, and a ticker received in between can put
    /// the quote at or through the opposite touch.
    pub(super) fn quote_refused(state: &mm_core::engine::State, command_id: u64, now: u64) -> bool {
        use mm_core::joint::control::Action;
        state.commands.get(&command_id).is_some_and(|intent|
            intent.status == mm_core::engine::CommandStatus::Prepared
                && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
                && state.quote_gate(&intent.command.action, now).is_err())
    }

    pub(super) fn withdraw_command(
        &self, engine: &mut Engine, command_id: u64, now: u64,
    ) -> Result<()> {
        use crate::runlog::{Category, Event, Reason};
        let sequence = engine.withdraw_unsent(command_id, now)?;
        // An invalidated sibling can leave the opposite side uncovered.
        // Re-enter the scheduler on the current cut without waiting for
        // more market data. Never resubmit the withdrawn command.
        if let Some(waker) = &self.waker { waker.wake(); }
        let state = engine.state();
        let reason = state.commands.get(&command_id)
            .and_then(|intent| intent.resolved_evidence.as_deref())
            .unwrap_or("unknown");
        self.runlog.emit(Event::new(Category::Command, Reason::CommandWithdrawnBeforeAttempt)
            .command(command_id)
            .wal_seq(sequence)
            .state_sequence(state.sequence)
            .detail(reason));
        Ok(())
    }

    pub(super) fn start_dispatch(
        &mut self, engine: &mut Engine, session: &Session, command_id: u64,
        time: TimeRange, timestamp: u64,
    ) -> Result<()> {
        if self.dispatch.is_some() {
            return Err("occupied command writer".into());
        }
        let sibling = if let Some(first) = &self.sent_leg
            && engine.state().commands.get(&command_id).is_some_and(|i| i.is_ordinary())
        {
            if Self::prepared_sibling(engine.state(), first, self.clock.now_ns()?) != Some(command_id) {
                return Err(crate::execution::WRITE_NOT_COVERED.into());
            }
            Some(first.ws_handoff().ok_or(crate::execution::WRITE_NOT_COVERED)?)
        } else { None };
        let options = self.config.dispatch_options(&self.authority, self.term, self.maximum_bytes, time, timestamp)?;
        let group = (|| {
            use mm_core::joint::control::Action;
            if self.sent_leg.is_some() || self.config.emergency_only || self.staged_leg.is_some() {return None}
            let (_, head, peer) = prepared_pair(engine.state(), command_id)?;
            let compatible=matches!((&head.command.action,&peer.command.action),
                (Action::Post{..}|Action::Amend{..},Action::Post{..}|Action::Amend{..})
                | (Action::Cancel{..},Action::Cancel{..}));
            (compatible && head.is_ordinary() && head.created_ns == peer.created_ns
                && self.route_ready(peer)
                && self.clock.now_ns().ok()? < peer.expires_ns)
                .then_some(peer.command.id)
        })();
        let mut dispatch = crate::execution::AsyncDispatch::start(
            engine, session.binding(), command_id, &self.client, &self.credentials, options,
            &self.clock, self.config.authority.clone(), self.watchdog.clone(),
            self.dispatch_paused, self.waker.clone(),
            // A safety-priority cancel can still be an economic order.cancel.
            // The durable intent alone selects the wire and its request pool.
            self.command_io.as_ref(), sibling,
        )?;
        dispatch.bind_decision_ingress(session.take_command_receive_ns(command_id));
        self.hold.bind(&dispatch);
        self.dispatch = Some(dispatch);
        if let Some(next)=group {
            let options=self.config.dispatch_options(&self.authority,self.term,self.maximum_bytes,time,timestamp)?;
            let result=crate::execution::AsyncDispatch::start(
                engine,session.binding(),next,&self.client,&self.credentials,options,
                &self.clock,self.config.authority.clone(),self.watchdog.clone(),
                true,self.waker.clone(),self.command_io.as_ref(),None);
            match result {
                Ok(mut peer)=>{
                    peer.bind_decision_ingress(session.take_command_receive_ns(next));
                    self.staged_leg=Some(peer);
                }
                Err(reason) if reason==crate::execution::WRITE_NOT_COVERED || budget_refused(&reason)=>{}
                // The first leg is already admitted. A sibling the venue
                // gate now refuses was never written: withdraw it and let
                // the first leg go alone (Tokyo 2026-12-17 02:40 UTC: the
                // touch moved under the second leg of a pair while an
                // account refresh held both back, and this stopped the
                // Trader).
                Err(reason)=>{
                    let now=self.clock.now_ns()?;
                    if !Self::quote_refused(engine.state(),next,now) { return Err(reason); }
                    self.withdraw_command(engine,next,now)?;
                }
            }
        }
        Ok(())
    }
}
