use super::*;

impl State {
    pub(super) fn check_order_capacity(&self, now: u64, count: usize) -> Result<()> {
        if count > self.venue_order_limit(now) {
            return Err("active order capacity exceeded".into());
        }
        Ok(())
    }

    /// Prefix exposure and visible exit liquidity need no private balance.
    /// They do not establish margin, reconciliation or whole-path safety.
    pub(super) fn check_prefix_exposure(&self, now: u64, obligations: Obligations<'_>, active: usize, known: Option<(i64, i64)>) -> Result<((i64, i64), i64)> {
        self.check_order_capacity(now, active.max(obligations.len()))?;
        let (low, high) = match known {
            Some(bounds) => bounds,
            None => self.reachable_inventory_from(obligations)?,
        };
        // Gross: |position| plus every remaining order on both sides.
        let gross = i128::from(high) - i128::from(low) + i128::from(self.ledger.position).abs();
        let gross = i64::try_from(gross).map_err(|_| "funding quantity overflow")?;
        Ok(((low, high), gross))
    }

    /// All executable passive obligations, including commands waiting for
    /// dependencies. Amend generations are alternatives for one order, so
    /// reserve the largest residual and every old/prospective price.
    pub(super) fn execution_obligations(&self) -> Result<BTreeMap<u64, OwnDisplay>> {
        let mut obligations = BTreeMap::new();
        for (&id, managed) in self.active_orders() {
            if let Some(display) = self.own_displayed_contribution(id, managed)? { obligations.insert(id, display); }
        }
        for (_, intent) in self.pending_commands() {
            match &intent.command.action {
                Action::Post { key, side, price, lots } if !self.orders.contains_key(&key.id) => {
                    let (price, quantity) = self.units(*price, *lots)?;
                    obligations.insert(key.id, OwnDisplay {
                        side: i64::from(*side), prices: OwnPrices::one(price), size: i128::from(quantity),
                    });
                }
                Action::Amend { key, price, total_lots, .. } => {
                    let managed = self.orders.get(&key.id).ok_or("pending amendment lacks an order")?;
                    if managed.order.terminal { continue; }
                    let (price, total) = self.units(*price, *total_lots)?;
                    let residual = total.checked_sub(managed.order.filled).ok_or("pending residual overflow")?.max(0);
                    let display = obligations.entry(key.id).or_insert_with(|| OwnDisplay {
                        side: managed.order.side, prices: OwnPrices::one(managed.price), size: 0,
                    });
                    display.size = display.size.max(i128::from(residual));
                    display.prices.insert(price)?;
                    if let Some(previous) = intent.previous_price {
                        display.prices.insert(previous)?;
                    }
                }
                _ => {}
            }
        }
        Ok(obligations)
    }

    pub(super) fn reachable_inventory_from(&self, obligations: Obligations<'_>) -> Result<(i64, i64)> {
        let mut buy = 0i128;
        let mut sell = 0i128;
        for (_, display) in obligations.iter() {
            let total = if display.side > 0 { &mut buy } else { &mut sell };
            *total = total.checked_add(display.size).ok_or("exposure overflow")?;
        }
        let position = i128::from(self.ledger.position);
        let low = i64::try_from(position.checked_sub(sell).ok_or("exposure overflow")?)
            .map_err(|_| "exposure overflow")?;
        let high = i64::try_from(position.checked_add(buy).ok_or("exposure overflow")?)
            .map_err(|_| "exposure overflow")?;
        Ok((low, high))
    }

    /// The reconciled inventory lattice and gross obligations used to size
    /// a continuation. The gross count must fit the continuation's encoding.
    pub fn funded_continuation_domain(&self, now_ns: u64)
        -> Result<(std::ops::RangeInclusive<i64>, u32)> {
        let account = self.control_account_cut(now_ns)?;
        self.continuation_domain_at(&account)
    }

    pub(super) fn continuation_domain_at(&self, account: &ControlAccountCut)
        -> Result<(std::ops::RangeInclusive<i64>, u32)> {
        let lattice = self.funded_inventory_lattice(account)?;
        // Buy and sell residuals can coexist. At this cut their joint
        // upper bound is the width of the reachable interval, which
        // already includes live orders. Count the booked position once.
        let held = self.ledger.position / self.config.contract.units().lot;
        let gross = held.unsigned_abs().checked_add(lattice.end().abs_diff(*lattice.start()))
            .ok_or("funded gross support overflow")?;
        let gross = u32::try_from(gross).map_err(|_| "funded gross lots exceed continuation encoding")?;
        Ok((lattice, gross))
    }

    pub(super) fn check_account_lattice(&self, account: &ControlAccountCut) -> Result<()> {
        let (low, high) = account.reachable;
        self.check_complete_mandate()?;
        if !self.position_confirmed || self.unsettled_terminal_ids().iter().any(|id| {
            self.orders.get(id).is_none_or(|managed| {
                let report = &self.terminal_reports[id];
                report.order.generation != managed.generation
                    || report.filled < managed.order.filled || report.filled > report.total
            })
        }) {
            return Err("Unknown: inventory lattice requires confirmed inventory and bounded execution obligations".into());
        }
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        if lot <= 0 || low % lot != 0 || high % lot != 0 || self.ledger.position % lot != 0 {
            return Err("Unknown: account obligations outside the inventory lot lattice".into());
        }
        Ok(())
    }

    pub(super) fn funded_inventory_lattice(
        &self,
        account: &ControlAccountCut,
    ) -> Result<std::ops::RangeInclusive<i64>> {
        let (low, high) = account.reachable;
        let mandate = &self.config.mandate;
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        let (health, margin, price) = account.funded_account.as_ref()
            .ok_or("Unknown: inventory lattice requires a reconciled private account")?;
        let marks = self.risk_marks(health)?;
        let price = *price;
        let position = self.ledger.position;
        // Search additional lots. The current endpoints already contain
        // existing same-side orders, so never append their residual twice.
        let gross_base = (i128::from(high) - i128::from(low) + i128::from(position).abs())
            / i128::from(lot);
        let gross_base = i64::try_from(gross_base).map_err(|_| "inventory obligation overflow")?;
        let capacity = (i64::MAX / lot - gross_base).max(0);
        let liability = |signed| {
            account.depth.exit_cost(self, signed, marks[usize::from(signed >= 0)])
        };
        let held_exit = liability(position);
        // Per direction: the liability of each current extreme is read
        // only where it is defined. Expanding one direction does not change
        // the other extreme, which was funded when its order was admitted
        // and stays under its own protection; an opposite extreme whose
        // exit is not certifiable now (its reducing book side) is that
        // side's Unknown and does not veto this direction. A defined
        // opposite liability still enters the max: only one extreme is
        // realized, and the larger one is what the account must carry.
        let extremes = [low.min(0), high.max(0)];
        let extreme_exit = extremes.map(|q| if q == position { held_exit.clone() } else { liability(q) });
        let funded_in = |direction: i64| -> i64 {
            if !mandate.allows_side(direction) { return 0; }
            let Ok(held) = held_exit.as_ref() else { return 0 };
            let side = usize::from(direction > 0);
            let Ok(same) = extreme_exit[side].as_ref() else { return 0 };
            let existing = extreme_exit[1 - side].as_ref().map_or(*same, |other| (*same).max(*other));
            let can_fund = |lots: i64| -> bool {
                let gross = (gross_base + lots) * lot;
                let endpoints = if direction > 0 { (low, high + lots * lot) } else { (low - lots * lot, high) };
                let Some(reserved) = margin_reserve_atoms(gross, position, endpoints.0, endpoints.1) else { return false };
                let signed = if direction > 0 { endpoints.1.max(0) } else { endpoints.0.min(0) };
                let net = signed.abs().max(low.abs()).max(high.abs());
                contract.notional(price, net)
                    .and_then(|notional| crate::risk::maintenance(notional, &contract.maintenance))
                    .and_then(|_| if signed == extremes[side] { Ok(*same) } else { liability(signed) })
                    .and_then(|exit| margin.check_obligations(contract, price, reserved, [exit.max(existing), *held]))
                    .and_then(Funding::require)
                    .is_ok()
            };
            // Bracket the funded size before bisecting the arithmetic ceiling.
            let mut funded = 0;
            let mut upper = capacity.min(1);
            while upper > funded {
                if !can_fund(upper) {
                    upper -= 1;
                    break;
                }
                funded = upper;
                upper = upper.saturating_mul(2).min(capacity);
            }
            while funded < upper {
                let middle = upper - (upper - funded) / 2;
                if can_fund(middle) {
                    funded = middle;
                } else {
                    upper = middle - 1;
                }
            }
            funded
        };
        // Retain the booked position, all live obligations and the path
        // to flat even when no further opening capacity is certifiable.
        let minimum = (low / lot - funded_in(-1)).min(0);
        let maximum = (high / lot + funded_in(1)).max(0);
        Ok(minimum..=maximum)
    }

    /// The safety exit liability of the signed inventory `position`
    /// (quantity atoms; final closeout §4): what reducing it now costs
    /// beyond its value at `reference` (price atoms, the Mark the check
    /// values the inventory at), in money atoms. Its slippage is the adverse
    /// part of sweeping |position| through the authoritative covered book
    /// on the reducing side, the maximum own displayed quantity excluded
    /// (`Book::sweep_prefix`). It is a liability on the observed depth, not an
    /// expectation: the expected exit cost under the conditional disposal
    /// depth law, command latency and price evolution is valued once, in V
    /// (the disposal terminal G); the authorized stress price move is
    /// charged by the stress check, and the slippage is measured against
    /// the book the move would carry with it. Err (Unknown) when the book
    /// is not valid or its covered depth does not absorb the quantity: the
    /// liability is then not certifiable and whatever new risk depends on
    /// it is refused. Cancels and reductions never read it.
    pub(crate) fn exit_liability(&self, position: i64, reference: i64) -> Result<i128> {
        let depth = ExitDepth::default();
        depth.exit_cost(self, position, reference)
    }
}
