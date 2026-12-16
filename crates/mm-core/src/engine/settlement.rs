use super::*;

impl State {
    pub(super) fn terminal_report_unsettled(&self, id: u64, report: &TerminalReport) -> bool {
        self.orders.get(&id).is_none_or(|managed| {
            report.order.id != id
                || managed.generation != report.order.generation
                || !managed.order.terminal
                || managed.order.pending != Pending::None
                || managed.order.total != report.total
                || managed.order.filled != report.filled
        })
    }

    pub(super) fn unsettled_terminal_ids(&self) -> &imbl::OrdSet<u64> {
        self.unsettled_terminal_ids.get_or_init(|| {
            self.terminal_reports
                .iter()
                .filter_map(|(&id, report)| {
                    self.terminal_report_unsettled(id, report).then_some(id)
                })
                .collect()
        })
    }

    /// The support of the lots by which the inventory at the cut differs
    /// from the booked position (#407 K7, final design §6: an unknown order
    /// obligation is not zero), [lower, upper]: every unsettled terminal
    /// report's executions the ledger has not booked yet (a cumulative venue
    /// claim, exactly its difference), plus up to every remaining lot of a
    /// protective reduce-only order or Reduce command, which may have
    /// filled. Unknown when an unsettled report names no order of the Core,
    /// whose side and booked part are then unknown.
    pub(crate) fn unallocated_inventory_lots(&self) -> Result<[i64; 2]> {
        let lot = self.config.contract.units().lot;
        let lots = |atoms: i64| -> Result<i64> {
            if lot <= 0 || atoms < 0 || atoms % lot != 0 {
                return Err("Unknown: unallocated quantity outside the lot lattice".into());
            }
            Ok(atoms / lot)
        };
        let mut support = [0_i64; 2];
        let mut widen = |side: i64, low: i64, high: i64| -> Result<()> {
            if !matches!(side, -1 | 1) || low < 0 || low > high {
                return Err("Unknown: invalid unallocated execution support".into());
            }
            let (a, b) = (side * low, side * high);
            support[0] = support[0].checked_add(a.min(b)).ok_or("inventory lower bound overflow")?;
            support[1] = support[1].checked_add(a.max(b)).ok_or("inventory upper bound overflow")?;
            Ok(())
        };
        let terminal = self.unsettled_terminal_ids();
        for (id, report) in self.unsettled_terminal_reports() {
            let managed = self.orders.get(&id).filter(|managed| managed.generation == report.order.generation)
                .ok_or("Unknown: an unsettled terminal report names no order generation of the Core")?;
            let unbooked = lots(report.filled.checked_sub(managed.order.filled)
                .filter(|atoms| *atoms >= 0 && report.filled <= report.total)
                .ok_or("Unknown: terminal quantity inconsistent with booked and outstanding fills")?)?;
            widen(managed.order.side, unbooked, unbooked)?;
        }
        // A terminal cumulative fill fixes the quantity even when the
        // order and the command still await local settlement. Account for
        // that identity once, then live orders, then command-only bounds.
        for (&id, managed) in self.active_orders().filter(|(_, managed)| managed.reduce_only) {
            if !terminal.contains(&id) {
                widen(managed.order.side, 0, lots(managed.order.remaining_bound())?)?;
            }
        }
        for (id, intent) in self.pending_commands() {
            if let Action::Reduce { side, lots: requested, .. } = intent.command.action
                && !terminal.contains(&id)
            {
                let booked = if let Some(managed) = self.orders.get(&id) {
                    if !managed.reduce_only || managed.order.side != i64::from(side) {
                        return Err("Unknown: pending reduction disagrees with its order".into());
                    }
                    if self.active_order_ids().contains(&id) { continue; }
                    lots(managed.order.filled)?
                } else { 0 };
                let left = requested.checked_sub(booked).ok_or("reduction quantity overflow")?;
                widen(i64::from(side), 0, left)?;
            }
        }
        Ok(support)
    }

    pub(crate) fn has_unsettled_terminal_reports(&self) -> bool {
        !self.unsettled_terminal_ids().is_empty()
    }

    pub fn unsettled_terminal_reports(&self) -> impl Iterator<Item = (u64, &TerminalReport)> + '_ {
        self.unsettled_terminal_ids().iter().map(|&id| (id, &self.terminal_reports[&id]))
    }

    /// Native cumulative terminals whose identity and quantity are complete
    /// in this record, including native timestamps added to archived reports.
    pub fn settled_native_terminals(&self) -> &[SettledNativeTerminal] {
        &self.settled_native_terminals
    }

    /// Whether a reconciled flat account has settled its orders, commands and fees.
    pub fn confirmed_flat_disposal(&self, now: u64) -> bool {
        self.position_confirmed && self.session_settled()
            && self.ledger.missing_fees() == 0
            && self.reconciled(now).is_ok_and(|health| now < health.private_valid_until_ns)
    }

    pub fn session_settled(&self) -> bool {
        self.ledger.position == 0 && self.execution_settled()
    }

    /// Both venue acknowledgements must precede the full account read.
    /// A read already in flight can still contain pre-cancellation orders.
    pub fn settled_after_sweeps(&self, started_ns: u64) -> bool {
        let sweep = &self.venue_sweep;
        let Some((ordinary, algo)) = sweep.ordinary_ns.zip(sweep.algo_ns) else {
            return false;
        };
        let last = ordinary.max(algo);
        ordinary.min(algo) >= started_ns
            && self.halted.contains(SHUTDOWN_HALT)
            && self.session_settled() && self.ledger.missing_fees() == 0
            && sweep.open_algo_orders == Some(0)
            && sweep.algo_checked_ns.is_some_and(|checked| checked >= last)
            && self.recovery.as_ref().is_some_and(|report|
                report.issues.is_empty() && report.started_ns >= last)
    }

    /// Teardown disconnected the private stream. Use the final committed
    /// stop receipt, not the invalidated connection flag, as the exit proof.
    pub fn certified_stop(&self) -> bool {
        self.service_stop.as_ref().is_some_and(|s| s.clean && s.sequence == self.sequence)
            && self.settled_after_sweeps(0)
    }

    /// A crash between BeginSession and ServiceIdentity must not consume the
    /// only receipt authorizing an executable change. Accept exactly that
    /// one transition, with no intervening record or active trading state.
    pub fn awaiting_identity_after_stop(&self) -> bool {
        self.service_identity.is_none() && self.service_stop.is_none()
            && self.previous_service_stop.as_ref().is_some_and(|stop|
                stop.clean && stop.sequence.checked_add(1) == Some(self.sequence))
            && self.halted.contains(SHUTDOWN_HALT)
            && self.halted.contains("reconciliation_required")
            && !self.halted.contains(WATCHDOG_TAKEOVER_HALT)
            && self.handback_sequence.is_none()
            && !self.position_confirmed && self.recovery.is_none()
            && self.session_settled() && self.ledger.missing_fees() == 0
            && self.model.is_none() && self.control.is_none()
    }

    /// No resting order, unsettled terminal report or pending command.
    pub fn execution_settled(&self) -> bool {
        self.active_order_ids().is_empty()
            && !self.has_unsettled_terminal_reports()
            && self.pending_command_index().ids.is_empty()
    }
}
