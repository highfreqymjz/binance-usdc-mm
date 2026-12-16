use super::*;

impl State {
    /// A disputed reduction requires a later complete reconciliation.
    pub fn reduce_reconciliation_required_after(&self) -> Option<u64> {
        let &(_, refused_ns, _) = self.last_reduce_refusal.as_ref()?;
        self.recovery.as_ref().is_none_or(|report| {
            !report.issues.is_empty() || report.started_ns <= refused_ns
        }).then_some(refused_ns)
    }

    /// The one reduce-only order the verified capabilities allow right now,
    /// with its quantity in atoms, or the reason none can be sent.
    pub(super) fn exit_reduce(&self, now: u64) -> std::result::Result<(Action, i64), &'static str> {
        if !self.position_confirmed {
            return Err("position_unconfirmed");
        }
        if self.halted.contains(REDUCE_REFUSED_HALT) {
            return Err(REDUCE_REFUSED_HALT);
        }
        if self.reduce_reconciliation_required_after().is_some() {
            return Err("reduce_refusal_requires_complete_reconciliation");
        }
        if self
            .pending_commands()
            .any(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
        {
            return Err("reduce_in_flight");
        }
        let position = self.ledger.position;
        let side = -position.signum();
        if self.has_unsettled_terminal_reports() {
            return Err("terminal_execution_unreconciled");
        }
        let obligations = self.execution_obligations().map_err(|_| "execution_obligations_unknown")?;
        let obligations = obligations.values()
            .map(|order| Ok((i64::from(order.side), i64::try_from(order.size).map_err(|_| "execution_quantity_overflow")?)))
            .collect::<std::result::Result<Vec<_>, &'static str>>()?;
        let available = disposal_available(position, obligations)?;
        crate::control::terminal::reduce_for_available(
            &self.config.contract, side as i8, available, || self.reduce_touch(now, side),
        )
    }
    fn reduce_touch(&self, now: u64, side: i64) -> crate::control::terminal::ReduceTouch {
        use crate::control::terminal::ReduceTouch;
        if self.book.invalid.is_some()
            || self
                .system_health
                .as_ref()
                .is_some_and(|h| !h.book.is_usable(now))
        {
            return ReduceTouch::UnusableBook;
        }
        let touch = if side < 0 {
            self.book.bids.last_key_value()
        } else {
            self.book.asks.first_key_value()
        };
        touch.map_or(ReduceTouch::EmptySide, |(&price, _)| ReduceTouch::PriceAtoms(price))
    }
    /// One cancel per live own order whose state is settled, numbered from
    /// `first_command_id`. Orders with a pending/UNKNOWN command are skipped
    /// until that command is reconciled. Used by the latched emergency and by
    /// the model-outage path, which cancels without any halt being latched.
    pub fn resting_cancels(&self, first_command_id: u64) -> Result<Vec<Command>> {
        let mut commands = Vec::new();
        if !self.config.contract.capabilities.cancel {
            return Ok(commands);
        }
        let mut id = first_command_id;
        for (order_id, managed) in self.active_orders() {
            if managed.order.pending != Pending::None {
                continue;
            }
            commands.push(Command {
                id,
                    action: Action::Cancel {
                    key: OrderKey {
                        id: *order_id,
                        generation: managed.generation,
                    },
                },
            });
            id = id.checked_add(1).ok_or("emergency identity overflow")?;
        }
        Ok(commands)
    }
    // Share the same durable trigger with valuation. Publication expiry,
    // Funding and inventory age never grant authority to take liquidity.
    pub(super) fn exit_tier(&self) -> ExitTier {
        self.halted.iter().filter(|r| r.as_str() != "reconciliation_required")
            .map(|reason| if self.reduce_halts.contains(reason) { ExitTier::Reduce } else { ExitTier::of(reason) })
            .max().unwrap_or_default()
    }

    /// Emergency derived from durable facts alone: the latched tier, its
    /// reasons, the next bounded step and the inventory that step leaves.
    /// Cancels go first and never wait for reconciliation. An order with a
    /// pending/UNKNOWN command is skipped until that command is reconciled;
    /// a cancel request never proves the inventory disappeared.
    pub fn exit_plan(
        &self,
        now_ns: u64,
        first_command_id: u64,
    ) -> Result<Option<(SafeExit, Plan)>> {
        let reasons: Vec<String> = self
            .halted
            .iter()
            .filter(|r| r.as_str() != "reconciliation_required")
            .cloned()
            .collect();
        if reasons.is_empty() {
            return Ok(None);
        }
        let tier = self.exit_tier();
        let mut commands = self.resting_cancels(first_command_id)?;
        let id = first_command_id
            .checked_add(commands.len() as u64)
            .ok_or("emergency identity overflow")?;
        let position = self.ledger.position;
        let mut exit = SafeExit {
            tier,
            reasons,
            residual_position: position,
            residual_reason: None,
        };
        if position == 0 {
            return Ok(Some((exit, Plan { commands })));
        }
        if tier == ExitTier::CancelOnly {
            exit.residual_reason = Some("cancel_only_tier".into());
        } else if !commands.is_empty() {
            exit.residual_reason = Some("cancelling_own_orders_first".into());
        } else {
            match self.exit_reduce(now_ns) {
                Ok((action, quantity)) => {
                    commands.push(Command {
                        id,
                                    action,
                    });
                    exit.residual_position = position - position.signum() * quantity;
                    if exit.residual_position != 0 {
                        exit.residual_reason = Some("beyond_one_reduce_order".into());
                    }
                }
                Err(reason) => exit.residual_reason = Some(reason.into()),
            }
        }
        Ok(Some((exit, Plan { commands })))
    }
}
