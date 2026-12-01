//! Conditional liquidity adjustment for inventory carried at the local cut.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::HorizonFundingEvidence,
    terminal::{
        TerminalExitOutcome, TerminalExitRow, TerminalExitScope, TerminalExitValuation,
        TerminalRemainder,
    },
};

#[derive(Default, Serialize, Deserialize, Clone)]
pub(super) struct ExitLearning {
    open: Option<ExitEpisode>,
    recent: VecDeque<ExitEpisode>,
    evicted_at_ns: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct ExitEpisode {
    started_ns: u64,
    ended_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_sequence: Option<u64>,
    position: i64,
    confirmed_opening: Option<bool>,
    #[serde(deserialize_with = "Option::deserialize")]
    market_scope_sha256: Option<String>,
    exit_policy: Option<String>,
    rule_version: Option<u64>,
    depth: Option<mm_core::engine::TerminalDisposalDepth>,
    opening_wealth: Option<i128>,
    adjustment: Option<ValueVector>,
    cost: ValueVector,
    interrupted: bool,
}

#[derive(Serialize)]
pub(super) struct ExitEvidenceStatus {
    open_position_atoms: Option<i64>,
    settled_by_position_atoms: BTreeMap<i64, usize>,
    censored_by_position_atoms: BTreeMap<i64, usize>,
}

impl ExitLearning {
    pub(super) fn status(&self) -> ExitEvidenceStatus {
        let mut status = ExitEvidenceStatus {
            open_position_atoms: self.open.as_ref().map(|episode| episode.position),
            settled_by_position_atoms: BTreeMap::new(),
            censored_by_position_atoms: BTreeMap::new(),
        };
        for episode in &self.recent {
            let counts = if episode.adjustment.is_some() {
                &mut status.settled_by_position_atoms
            } else {
                &mut status.censored_by_position_atoms
            };
            *counts.entry(episode.position).or_default() += 1;
        }
        status
    }

    pub(super) fn observe(&mut self, sequence: u64, before: &State, after: &State, event: &Event) {
        use mm_core::joint::control::Action;
        let window_start = after.config.mandate.operating.as_ref()
            .map_or(0, |mandate| evidence_window_start(after.clock_ns, mandate));
        prune_evidence_window(&mut self.recent, &mut self.evicted_at_ns, window_start, |row| row.started_ns);
        let attempt = match event {
            Event::Attempt { command_id, .. } => {
                after.commands.get(command_id).map(|i| &i.command.action)
            }
            _ => None,
        };
        if self.open.is_none() && matches!(attempt, Some(Action::Reduce { .. })) {
            let depth = attempt
                .and_then(|action| {
                    before
                        .terminal_reduction_depth_at(
                            action,
                            after.clock_ns,
                            before
                                .config
                                .price_band_gate
                                .maximum_mark_age_ms
                                .checked_mul(1_000_000)?,
                        )
                        .ok()
                })
                .map(|(d, _)| d);
            let opening_wealth = TerminalDisposalObservation::observed_wealth(
                before,
                before.position_confirmed,
                before.official_mark.as_ref(),
            );
            let interrupted = depth.is_none()
                || opening_wealth.is_none()
                || before.ledger.missing_fees() != 0
                || before.active_orders().any(|(id, _)| !matches!(event, Event::Attempt { command_id, .. } if id == command_id))
                || before.pending_commands().any(|(id, _)| !matches!(event, Event::Attempt { command_id, .. } if id == *command_id))
                || before.unsettled_terminal_reports().next().is_some();
            self.open = Some(ExitEpisode {
                started_ns: after.clock_ns,
                ended_ns: after.clock_ns,
                started_sequence: Some(sequence),
                ended_sequence: None,
                position: before.ledger.position,
                confirmed_opening: Some(before.position_confirmed),
                market_scope_sha256: before.model.as_deref()
                    .and_then(|model| trajectory_market_scope(model).ok()),
                exit_policy: before.config.mandate.exit_policy.clone(),
                rule_version: Some(before.config.contract.identity.rules_version),
                opening_wealth,
                depth,
                adjustment: None,
                cost: ValueVector::zero(),
                interrupted,
            });
        }
        let Some(sample) = self.open.as_mut() else {
            return;
        };
        // The opening Mark and depth come from the pre-attempt cut, but
        // time before the durable attempt is outside the exit episode.
        let dt = after.clock_ns.saturating_sub(before.clock_ns.max(sample.started_ns));
        let position_change = i128::from(after.ledger.position) - i128::from(before.ledger.position);
        let booked_position_change = before.ledger.trade_changes(&after.ledger)
            .try_fold(0_i128, |total, (prior, trade)| {
                let reduction_side = trade.managed_order_id.and_then(|id| {
                    let intent = after.commands.get(&id)?;
                    let Action::Reduce { side, .. } = &intent.command.action else {
                        return None;
                    };
                    if intent.attempted_ns.is_none_or(|ns| ns < sample.started_ns)
                        || !after.orders.get(&id).is_some_and(|order| order.reduce_only)
                    {
                        return None;
                    }
                    Some(i64::from(*side))
                });
                // Reconciling an old trade's metadata may leave both cash
                // and inventory untouched. A newly booked fee changes cash.
                if let Some(prior) = prior {
                    let booked_fee = prior.fee.is_none() && trade.fee.is_some();
                    if !booked_fee && reduction_side.is_none() {
                        return Some(total);
                    }
                }
                if reduction_side != Some(trade.side)
                    || trade.side != -sample.position.signum()
                    || trade.quantity <= 0
                    || trade.maker == Some(true)
                {
                    return None;
                }
                if prior.is_some() {
                    return Some(total);
                }
                total.checked_add(i128::from(trade.side) * i128::from(trade.quantity))
            });
        let other_trading_cash = before.ledger.new_cash_ids(&after.ledger).any(|id| {
            mm_core::input::is_funding_cash_identity(id)
                || !after.ledger.recorded_cash(id).is_some_and(|(_, _, capital)| capital)
        });
        // Fee reconciliation can continue after the last fill. Only
        // transitions carrying inventory require a Funding clock enclosure.
        let funding_free = (before.ledger.position == 0 && after.ledger.position == 0)
            || before.model.as_ref().and_then(|model| {
                let (prior, _, (first_possible, _)) =
                    before.current_inventory_funding(model, before.clock_ns).ok()?;
                let (next, _, _) = after.current_inventory_funding(model, after.clock_ns).ok()?;
                Some(prior.next_funding_ms == next.next_funding_ms && after.clock_ns < first_possible)
            }).unwrap_or(false);
        sample.interrupted |= sample.exit_policy.is_none()
            || sample.exit_policy != after.config.mandate.exit_policy
            || sample.rule_version != Some(after.config.contract.identity.rules_version)
            || booked_position_change != Some(position_change)
            || other_trading_cash
            || !funding_free
            || trajectory_market_changed(before, after)
            || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || attempt.is_some_and(|a| !matches!(a, Action::Reduce { .. }))
            || before.ledger.position.unsigned_abs() < after.ledger.position.unsigned_abs()
            || (after.ledger.position != 0
                && after.ledger.position.signum() != sample.position.signum());
        let update = (|| -> Result<()> {
            let contract = &before.config.contract;
            let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
            if before.ledger.position != 0 {
                let mark = before
                    .official_mark
                    .as_ref()
                    .ok_or("missing opening Mark")?;
                let next = after.official_mark.as_ref().ok_or("missing closing Mark")?;
                let maximum = before
                    .config
                    .price_band_gate
                    .maximum_mark_age_ms
                    .saturating_mul(1_000_000);
                if before
                    .clock_ns
                    .checked_sub(mark.receive_ns)
                    .is_none_or(|age| age > maximum)
                    || after
                        .clock_ns
                        .checked_sub(next.receive_ns)
                        .is_none_or(|age| age > maximum)
                {
                    return Err("stale exit Mark".into());
                }
                let quantity = before
                    .ledger
                    .position
                    .checked_abs()
                    .ok_or("exit position overflow")?;
                let opening = contract.notional(mark.price_atoms, quantity)?;
                let change = contract
                    .notional(next.price_atoms, quantity)?
                    .checked_sub(opening)
                    .ok_or("exit risk overflow")?;
                let movement = Interval::from_integer(change).div_positive(scale)?;
                sample.cost.running_risk = sample
                    .cost
                    .running_risk
                    .add(movement.mul(movement)?.max(Interval::point(0.0)))?;
                let margin = Interval::from_integer(contract.required_margin(opening)?)
                    .div_positive(scale)?;
                sample.cost.resources[CAPITAL_SECONDS] = sample.cost.resources[CAPITAL_SECONDS]
                    .add(
                        margin.mul(
                            Interval::from_integer(i128::from(dt))
                                .div_positive(Interval::point(1e9))?,
                        )?,
                    )?;
            }
            if attempt.is_some() {
                sample.cost.resources[REQUESTS] =
                    sample.cost.resources[REQUESTS].add(Interval::point(1.0))?;
            }
            Ok(())
        })();
        sample.interrupted |= update.is_err();
        // Once this attempt has no remaining execution obligations, stop an
        // interrupted sample even with inventory so the next Reduce can
        // start its own sample at the actual residual quantity.
        if !after.position_confirmed
            || after.ledger.missing_fees() != 0
            || after.active_orders().next().is_some()
            || after.pending_commands().next().is_some()
            || after.unsettled_terminal_reports().next().is_some()
            || (after.ledger.position != 0 && !sample.interrupted)
        {
            return;
        }
        let Some(mut sample) = self.open.take() else {
            return;
        };
        sample.ended_ns = after.clock_ns;
        sample.ended_sequence = Some(sequence);
        sample.adjustment = (|| {
            if sample.interrupted {
                return None;
            }
            let cash = after
                .ledger
                .exact_trading_cash_ratio(after.config.contract.money_decimals)
                .ok()?
                .0;
            let realized = Interval::from_integer(cash.checked_sub(sample.opening_wealth?)?)
                .div_positive(Interval::point(1e18))
                .ok()?;
            let mut value = sample.cost.clone();
            value.profit = realized
                .sub(sample.depth.as_ref()?.marked_wealth_change)
                .ok()?;
            Some(value)
        })();
        let started_ns = sample.started_ns;
        retain_evidence(&mut self.recent, &mut self.evicted_at_ns, sample, started_ns, window_start);
    }

    pub(super) fn rows(
        &self,
        state: &State,
        model: &Model,
        through: &Watermark,
        latest_sequence: u64,
        funding: &HorizonFundingEvidence,
        mandate: &OperatingAuthorization,
        mark_variation: Option<f64>,
    ) -> Result<(TerminalExitScope, Vec<TerminalExitRow>)> {
        let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
        let opening_mark = state.official_mark_support_money_per_lot(model)?;
        let start = evidence_window_start(state.clock_ns, mandate);
        if self.evicted_at_ns.is_some_and(|ns| ns >= start) {
            return Err("exit evidence window truncated".into());
        }
        let cutoff = state
            .config
            .mandate
            .disposal_cutoff_ns
            .ok_or("missing authorized exit cutoff")?;
        let end = funding.operating_end_ns;
        let covers_nonflat_disposal = funding.covers_funding_free_disposal(cutoff);
        // The structural exit sweeps at the operating end, so only a
        // settlement at that end can reach it, not every one before the
        // mandate's disposal cutoff.
        let covers_immediate_disposal = funding.covers_funding_free_disposal(end);
        let count = self.recent.len().saturating_add(1);
        let bytes = count
            .saturating_mul(
                std::mem::size_of::<TerminalExitRow>() + std::mem::size_of::<TerminalExitOutcome>(),
            );
        super::super::resource_pressure::check_solver_memory(bytes)?;
        let market_scope_sha256 = trajectory_market_scope(model)?;
        let latest_cut = through.sequence == latest_sequence;
        let comparable = |sample: &ExitEpisode| {
            sample.started_ns >= start && sample.exit_policy == state.config.mandate.exit_policy
                && sample.rule_version == Some(state.config.contract.identity.rules_version)
                && sample.market_scope_sha256.as_ref() == Some(&market_scope_sha256)
                && sample.started_sequence.is_none_or(|sequence| sequence <= through.sequence)
        };
        if self.open.iter().chain(&self.recent).filter(|p| comparable(p))
            .any(|p| p.confirmed_opening != Some(true)) {
            return Err("exit trajectory has unclassified initial inventory".into());
        }
        let mut by_position = BTreeMap::<i64, Vec<&ExitEpisode>>::new();
        for sample in self.recent.iter().filter(|sample| comparable(sample)) {
            by_position.entry(sample.position).or_default().push(sample);
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)
            .map_err(|_| "exit lattice allocation refused")?;
        // Publish the contiguous component around flat. An inventory with a
        // forward-scored exit history uses it; any other inventory in the
        // funded lattice is valued structurally by the displayed exit sweep.
        let mut sizes = if covers_nonflat_disposal || covers_immediate_disposal {
            lattice.clone().collect::<std::collections::BTreeSet<_>>()
        } else {
            std::collections::BTreeSet::new()
        };
        sizes.insert(0);
        for lots in sizes {
            let zero = Interval::point(0.0);
            let valued = (|| -> Result<TerminalExitValuation> {
                if lots == 0 {
                    return Ok(TerminalExitValuation::ConditionalBranches(vec![TerminalExitOutcome {
                        probability: Interval::point(1.0),
                        net_fill_lots: (0, 0),
                        closing_mark_money_per_lot: opening_mark,
                        mark_change_money_per_lot: zero,
                        gross_trade_cash: zero,
                        fees: zero,
                        funding: zero,
                        other_trading_cash: zero,
                        operating_costs: zero,
                        maker_notional: zero,
                        running_risk: zero,
                        requests: zero,
                        capital_seconds: zero,
                        remainder: TerminalRemainder::SettledFlat,
                    }]));
                }
                let depth =
                    state.reference_exit_depth(lots, model.support.maximum_market_age_ns)?;
                let matches = |sample: &ExitEpisode| {
                    sample.position == depth.opening_position_atoms
                        && comparable(sample)
                };
                let samples = by_position.get(&depth.opening_position_atoms).into_iter().flatten();
                if !covers_nonflat_disposal
                    || (samples.clone().next().is_none() && !self.open.as_ref().is_some_and(matches))
                {
                    return structural_exit(
                        state, &depth, lots, opening_mark, mark_variation,
                        covers_nonflat_disposal.then(|| cutoff.saturating_sub(end) as f64 / 1e9),
                        mandate.request_rate_limit,
                    );
                }
                // A retained episode completed after this prefix was still open
                // at the valuation record. Legacy rows lack that distinction.
                if self.open.as_ref().is_some_and(matches)
                    || samples.clone().any(|sample| {
                        !latest_cut && (sample.started_sequence.is_none()
                            || sample.ended_sequence.is_none_or(|sequence| sequence > through.sequence))
                    })
                {
                    return Err("unresolved comparable exit trajectory".into());
                }
                let mut observations = Vec::new();
                let tick = i128::from(state.config.contract.units().tick);
                let geometry = |d: &mm_core::engine::TerminalDisposalDepth| {
                    let mm_core::joint::control::Action::Reduce { limit, side, lots } = &d.action
                        else { return None };
                    let offset = limit.map(|price| i128::from(price) * tick - i128::from(d.mark_price_atoms));
                    Some((*side, *lots, offset))
                };
                let target = geometry(&depth).ok_or("exit depth lacks a reduction action")?;
                for sample in samples {
                    let prior = sample.depth.as_ref().ok_or("censored pre-attempt depth")?;
                    if geometry(prior) != Some(target)
                        || prior.displayed_fill_atoms != depth.displayed_fill_atoms
                        || prior.fee_schedule_sha256 != depth.fee_schedule_sha256
                    {
                        continue;
                    }
                    if sample.ended_ns.saturating_sub(sample.started_ns)
                        > cutoff.saturating_sub(end)
                    {
                        return Err("exit trajectory exceeds authorized disposal time".into());
                    }
                    observations.push(
                        sample
                            .adjustment
                            .as_ref()
                            .ok_or("censored comparable exit trajectory")?,
                    );
                }
                let mut value = scored_exit_value(&observations, mandate.minimum_window_fills, lots)?;
                value.profit = value.profit.add(depth.marked_wealth_change)?;
                Ok(TerminalExitValuation::ForwardScored(value))
            })();
            let Ok(valuation) = valued else { continue };
            rows.push(TerminalExitRow {
                inventory_lots: lots,
                opening_mark_money_per_lot: opening_mark,
                valuation,
            });
        }
        let flat = rows.binary_search_by_key(&0, |row| row.inventory_lots)
            .map_err(|_| "exit evidence lacks the flat boundary")?;
        let mut low = flat;
        while low > 0 && rows[low - 1].inventory_lots.checked_add(1) == Some(rows[low].inventory_lots) {
            low -= 1;
        }
        let mut high = flat;
        while high + 1 < rows.len() && rows[high].inventory_lots.checked_add(1) == Some(rows[high + 1].inventory_lots) {
            high += 1;
        }
        rows.truncate(high + 1);
        rows.drain(..low);
        Ok((
            TerminalExitScope {
                through: through.clone(),
                model_sha256: model.sha256()?,
                authorization_sha256: fingerprint(&state.config.mandate)?,
                operating_end_ns: end,
                disposal_cutoff_ns: cutoff,
                immediate_disposal_end_ns: (!covers_nonflat_disposal).then_some(end),
                conditional_exit_law_sha256: fingerprint(&(
                    "local-retained-inventory-exit-v2",
                    through,
                    end,
                    &rows,
                ))?,
            },
            rows,
        ))
    }
}

/// The exit of `lots` by the authorized reduction against the displayed
/// book, without an exit history at this inventory.
///
/// The displayed sweep is the zero-latency reference: its cash, fees and
/// filled quantity. Depth can be insufficient, or withdrawn before the
/// request arrives, so a second branch keeps any part of that sweep unfilled
/// and values the remainder as an outstanding obligation: it is disposed
/// later at a price between the next displayed levels that cover the whole
/// inventory and the Official Mark support, against a closing Mark anywhere
/// in that support, paying the taker fee and at most the authorized request
/// rate over the disposal window. The remainder is valued only when Funding is
/// free through the authorized disposal cutoff. Inventory held through
/// disposal carries Mark variation: the Official Mark QR rate times the
/// squared exposure over the disposal time bounds the running risk.
fn structural_exit(
    state: &State, depth: &mm_core::engine::TerminalDisposalDepth, lots: i64, opening_mark: Interval,
    mark_rate: Option<f64>, disposal_seconds: Option<f64>, request_rate_limit: f64,
) -> Result<TerminalExitValuation> {
    let contract = &state.config.contract;
    let units = contract.units();
    let lot = units.lot;
    if lot <= 0 || depth.displayed_fill_atoms % lot != 0 || depth.displayed_fill_atoms / lot > lots.abs() {
        return Err("displayed depth does not describe the structural exit".into());
    }
    let filled = depth.displayed_fill_atoms / lot;
    let complete = filled == lots.abs() && depth.remaining_position_atoms == 0 && depth.unfilled_request_atoms == 0;
    if !complete && disposal_seconds.is_none() {
        return Err("displayed depth does not complete the immediate structural exit".into());
    }
    let zero = Interval::point(0.0);
    let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
    let per_tick = Interval::from_integer(contract.notional(units.tick, lot)?).div_positive(scale)?;
    let exposure = Interval::from_integer(i128::from(lots.abs())).mul(per_tick)?;
    let seconds = disposal_seconds.unwrap_or(0.0);
    let running_risk = match mark_rate.filter(|rate| rate.is_finite() && *rate >= 0.0) {
        Some(rate) => Interval::new(0.0, exposure.mul(exposure)?.scale(rate)?.scale(seconds)?.upper)?,
        None => return Err("structural exit lacks an Official Mark variation rate".into()),
    };
    let mark_change = opening_mark.sub(opening_mark)?;
    let net = -lots;
    let mut outcomes = Vec::new();
    if complete {
        outcomes.push(TerminalExitOutcome {
            probability: if disposal_seconds.is_some() { Interval::new(0.0, 1.0)? } else { Interval::point(1.0) },
            net_fill_lots: (net, net),
            closing_mark_money_per_lot: opening_mark,
            mark_change_money_per_lot: mark_change,
            gross_trade_cash: depth.cash_change.add(depth.fees)?,
            fees: depth.fees,
            funding: zero,
            other_trading_cash: zero,
            operating_costs: zero,
            maker_notional: zero,
            running_risk,
            requests: Interval::point(1.0),
            capital_seconds: zero,
            remainder: TerminalRemainder::SettledFlat,
        });
    }
    if let Some(seconds) = disposal_seconds {
        // Price of the later disposal: the deepest displayed level reached
        // when the whole inventory sweeps the side it reduces into, hulled
        // with the Official Mark support. An uncovered sweep reaches the
        // covered book boundary.
        let side = -lots.signum();
        let coverage = state.book.coverage.as_ref().filter(|_| state.book.invalid.is_none())
            .ok_or("structural exit remainder lacks a covered order book")?;
        let needed = lots.unsigned_abs().saturating_mul(lot.unsigned_abs());
        let mut swept = 0u64;
        let mut deepest = None;
        let levels: Box<dyn Iterator<Item = (&i64, &i64)>> = if side < 0 {
            Box::new(state.book.bids.iter().rev())
        } else {
            Box::new(state.book.asks.iter())
        };
        for (&price, &quantity) in levels {
            deepest = Some(price);
            swept = swept.saturating_add(quantity.unsigned_abs());
            if swept >= needed {
                break;
            }
        }
        let boundary = if side < 0 { coverage.bid_floor } else { coverage.ask_ceiling };
        let deepest = if swept >= needed { deepest.unwrap_or(boundary) } else { boundary };
        let deepest = Interval::from_integer(contract.notional(deepest.max(1), lot)?).div_positive(scale)?;
        let price = opening_mark.hull(deepest);
        let fees = contract.fee_schedule.as_ref().ok_or("structural exit lacks a fee schedule")?;
        let taker = Interval::from_integer(i128::from(fees.taker_fee_millibp))
            .div_positive(Interval::from_integer(mm_core::contracts::FEE_RATE_DENOMINATOR))?;
        let remaining = Interval::from_integer(i128::from(lots.abs() - filled))
            .hull(Interval::from_integer(i128::from(lots.abs())));
        // Relative to marking the remainder at the closing Mark.
        let edge = price.sub(opening_mark)?.scale(f64::from(i8::try_from(lots.signum()).unwrap_or(0)))?;
        let slippage_and_fees = remaining.mul(edge.sub(price.mul(taker)?)?)?;
        let mut remainder = ValueVector::zero();
        remainder.profit = slippage_and_fees;
        remainder.resources[mm_core::control::reward::REQUESTS] =
            Interval::new(0.0, (request_rate_limit * seconds).max(0.0))?;
        let partial = if lots > 0 { (-filled, 0) } else { (0, filled) };
        outcomes.push(TerminalExitOutcome {
            probability: if complete { Interval::new(0.0, 1.0)? } else { Interval::point(1.0) },
            net_fill_lots: partial,
            closing_mark_money_per_lot: opening_mark,
            mark_change_money_per_lot: mark_change,
            gross_trade_cash: zero.hull(depth.cash_change.add(depth.fees)?),
            fees: Interval::new(0.0, depth.fees.upper.max(0.0))?,
            funding: zero,
            other_trading_cash: zero,
            operating_costs: zero,
            maker_notional: zero,
            running_risk,
            requests: Interval::point(1.0),
            capital_seconds: zero,
            remainder: TerminalRemainder::Outstanding(Some(remainder)),
        });
    }
    Ok(TerminalExitValuation::ConditionalBranches(outcomes))
}

/// Split by time, fit each component on the earlier half, then calibrate its
/// prediction interval from absolute out-of-sample errors at matching geometry.
fn scored_exit_value(values: &[&ValueVector], minimum: u64, lots: i64) -> Result<ValueVector> {
    let (train, score) = values.split_at(values.len() / 2);
    // Two signs and four components share the family error budget.
    // A denominator above the sample count cannot produce a finite rank.
    let k = u128::from(lots.unsigned_abs());
    if k == 0 { return Err("flat inventory has no exit calibration".into()); }
    let family = 160_u128.saturating_mul(k).saturating_mul(k + 1);
    let count = score.len() as u128 + 1;
    let rank = usize::try_from(count - count / family)
        .map_err(|_| "exit calibration rank exceeds address space")?;
    if train.len() < usize::try_from(minimum).unwrap_or(usize::MAX).max(2) || rank > score.len() {
        return Err("insufficient forward exit calibration".into());
    }
    let component = |get: fn(&ValueVector) -> Interval, positive: bool| -> Result<Interval> {
        let mut mean = Interval::point(0.0);
        for value in train {
            mean = mean.add(get(value))?;
        }
        mean = mean.div_positive(Interval::from_integer(train.len() as i128))?;
        let mut errors = score
            .iter()
            .map(|v| {
                let gap = get(v).sub(mean)?;
                Ok(gap.lower.abs().max(gap.upper.abs()))
            })
            .collect::<Result<Vec<_>>>()?;
        let (_, &mut radius, _) = errors.select_nth_unstable_by(rank - 1, f64::total_cmp);
        let interval = mean.add(Interval::new(-radius, radius)?)?;
        if positive {
            Ok(interval.max(Interval::point(0.0)))
        } else {
            Ok(interval)
        }
    };
    Ok(ValueVector {
        maker_notional: Interval::point(0.0),
        profit: component(|v| v.profit, false)?,
        running_risk: component(|v| v.running_risk, true)?,
        resources: [
            component(|v| v.resources[REQUESTS], true)?,
            component(|v| v.resources[CAPITAL_SECONDS], true)?,
        ],
    })
}
