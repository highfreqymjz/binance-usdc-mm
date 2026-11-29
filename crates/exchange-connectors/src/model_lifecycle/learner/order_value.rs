//! Time and resource cost to clear a joint passive portfolio. A sample
//! stays open across partial fills, missing results and late fee reports.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::{
        ContinuationLotBounds, HorizonFundingEvidence, OrderContinuationEvidence,
        RestingOrderBounds,
    },
    terminal::{TerminalExitRow, TerminalRemainder},
};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct OrderLearning {
    open: Option<Clearance>,
    recent: VecDeque<Clearance>,
    evicted_ns: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Clearance {
    started_ns: u64,
    end_ns: u64,
    market: Option<String>,
    rule_version: u64,
    command_scope: Option<(CommandOperation, CommandGeometry, [u8; 32])>,
    authorization: Option<String>,
    gross_order_atoms: i64,
    opening_position_atoms: Option<i64>,
    opening_wealth_18: Option<i128>,
    cash: Option<TerminalCashFlows>,
    resting: Option<RestingCut>,
    net_execution_18: Option<i128>,
    realized_wealth_change_18: Option<i128>,
    managed_ids: Option<Vec<u64>>,
    requests: u64,
    mark_variation: f64,
    censored: bool,
}

/// One predictable sampling cut per clearance, taken before its subsequent
/// fills. An outstanding result and an accepted resting order have different laws.
#[derive(Serialize, Deserialize)]
struct RestingCut {
    quote: CommandQuote,
    spread: i64,
    price_ticks: i64,
    queue: Interval,
    age_ns: u64,
    position_lots: i64,
    opening_wealth_18: i128,
    funding_at_start: i128,
    other_cash_at_start: i128,
    cleared_profit_18: Option<i128>,
}

impl RestingCut {
    fn capture(state: &State, cash: TerminalCashFlows) -> Option<Self> {
        if !state.position_confirmed || state.ledger.missing_fees() != 0
            || state.pending_commands().next().is_some() || state.unsettled_terminal_reports().next().is_some()
            || state.active_orders().len() != 1 || state.execution.orders.len() != 1 {
            return None;
        }
        let order = state.execution.orders.values().next()?;
        if !order.resting || order.command_pending || order.reduce_only { return None; }
        let touch = state.external_touch().ok()?;
        let lot = state.config.contract.units().lot;
        let q = state.ledger.position;
        if lot <= 0 || q % lot != 0 { return None; }
        let queue = order.queue_ahead_lots?;
        queue.validate().ok()?;
        let age_ns = state.clock_ns.checked_sub(order.confirmed_resting_since_ns?)?;
        Some(Self {
            quote: CommandQuote::from_ticks(order.side, order.price_ticks, order.remaining_lots, &touch).ok()?,
            spread: touch.spread_ticks(), price_ticks: order.price_ticks, queue, age_ns, position_lots: q / lot,
            opening_wealth_18: TerminalDisposalObservation::observed_wealth(state, true, state.official_mark.as_ref())?,
            funding_at_start: cash.funding_18, other_cash_at_start: cash.other_trading_cash_18, cleared_profit_18: None,
        })
    }
}

impl OrderLearning {
    pub(super) fn observe(&mut self, before: &State, after: &State, event: &Event, origin: Option<&AttemptOrigin>) {
        let action = if let Event::Attempt { command_id, .. } = event {
            after.commands.get(command_id).map(|i| &i.command.action)
        } else {
            None
        };
        use mm_core::joint::control::Action;
        let passive = matches!(
            action,
            Some(Action::Post { .. } | Action::Cancel { .. } | Action::Amend { .. })
        );
        if self.open.is_none() && passive {
            let gross = after.executable_order_quantity().ok();
            self.open = Some(Clearance {
                started_ns: after.clock_ns,
                end_ns: after.clock_ns,
                market: before
                    .model
                    .as_ref()
                    .map(|m| m.market.parameters_sha256.clone()),
                rule_version: before.config.contract.identity.rules_version,
                command_scope: origin.and_then(|origin| {
                    let op = match origin.action {
                        Action::Post { .. } => CommandOperation::Post,
                        Action::Cancel { .. } => CommandOperation::Cancel,
                        Action::Amend { .. } => CommandOperation::Amend,
                        Action::Reduce { .. } => return None,
                    };
                    Some((op, origin.command_geometry(&before.config.contract.units())?,
                        origin.concurrent_orders_sha256))
                }),
                authorization: fingerprint(&before.config.mandate).ok(),
                gross_order_atoms: gross.unwrap_or(0),
                opening_position_atoms: Some(before.ledger.position),
                opening_wealth_18: TerminalDisposalObservation::observed_wealth(
                    before, before.position_confirmed, before.official_mark.as_ref()),
                cash: TerminalCashFlows::start(before),
                resting: None,
                net_execution_18: None,
                realized_wealth_change_18: None,
                managed_ids: Some(after.active_orders().map(|(&id, _)| id).collect()),
                requests: 0,
                mark_variation: 0.0,
                censored: gross.is_none(),
            });
        } else if let Some(path) = self.open.as_mut() {
            if action.is_some() {
                path.requests = path.requests.saturating_add(1);
            }
            // A cancellation or same-order amendment can belong to the clearing policy.
            // A new Post starts another risk position. Mixing it with the initial
            // portfolio could charge its cash and risk to the wrong decision.
            path.censored |= matches!(action, Some(Action::Post { .. } | Action::Reduce { .. }))
                || matches!(action, Some(Action::Amend { .. }))
                    && after
                        .executable_order_quantity()
                        .map_or(true, |gross| gross > path.gross_order_atoms);
        }
        let Some(path) = self.open.as_mut() else {
            return;
        };
        path.cash = path.cash.and_then(|cash| cash.advance(before, after));
        path.censored |= path.cash.is_none()
            || before.ledger.trade_changes(&after.ledger).any(|(_, trade)| {
                trade.maker != Some(true) || !trade.managed_order_id.is_some_and(|id|
                    path.managed_ids.as_ref().is_some_and(|ids| ids.binary_search(&id).is_ok()))
            })
            || (!Arc::ptr_eq(&before.config, &after.config)
                && fingerprint(&after.config.mandate).ok() != path.authorization)
            || before.model.as_ref().map(|m| &m.market.parameters_sha256)
                != after.model.as_ref().map(|m| &m.market.parameters_sha256)
            || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.config.contract.identity.rules_version != path.rule_version;
        let observed = before
            .official_mark
            .as_ref()
            .zip(after.official_mark.as_ref())
            .filter(|(a, b)| {
                let age = before
                    .config
                    .price_band_gate
                    .maximum_mark_age_ms
                    .saturating_mul(1_000_000);
                before
                    .clock_ns
                    .checked_sub(a.receive_ns)
                    .is_some_and(|v| v <= age)
                    && after
                        .clock_ns
                        .checked_sub(b.receive_ns)
                        .is_some_and(|v| v <= age)
            });
        if let Some((a, b)) = observed {
            let ticks = (i128::from(a.price_atoms) - i128::from(b.price_atoms)) as f64
                / after.config.contract.units().tick as f64;
            path.mark_variation += ticks * ticks;
        } else {
            path.censored = true;
        }
        if path.resting.is_none() && !path.censored {
            path.resting = path.cash.and_then(|cash| RestingCut::capture(after, cash));
        }
        if after.active_orders().len() != 0
            || after.pending_commands().next().is_some()
            || after.unsettled_terminal_reports().next().is_some()
            || after.ledger.missing_fees() != 0
        {
            return;
        }
        if let Some(mut path) = self.open.take() {
            path.end_ns = after.clock_ns;
            let accounting = (|| {
                let flows = path.cash?;
                let position = path.opening_position_atoms?;
                let (cash, _) = after.ledger.exact_trading_cash_ratio(after.config.contract.money_decimals).ok()?;
                if !flows.matches(cash, i128::from(after.ledger.position) - i128::from(position)) {
                    return None;
                }
                let mark = after.official_mark.as_ref()?;
                let wealth = TerminalDisposalObservation::observed_wealth(after, after.position_confirmed, Some(mark))?;
                let delta = wealth.checked_sub(path.opening_wealth_18?)?;
                let marked_fills = flows.net_fill_atoms.checked_mul(i128::from(mark.price_atoms))?
                    .checked_mul(AttemptAccountingBasis::capture(after)?.multiplier_18)?;
                let net = flows.gross_trade_cash_18.checked_add(marked_fills)?.checked_sub(flows.booked_fees_18)?;
                if let Some(resting) = &mut path.resting {
                    resting.cleared_profit_18 = wealth.checked_sub(resting.opening_wealth_18)
                        .and_then(|v| v.checked_sub(flows.funding_18.checked_sub(resting.funding_at_start)?))
                        .and_then(|v| v.checked_sub(flows.other_trading_cash_18.checked_sub(resting.other_cash_at_start)?));
                }
                Some((delta, net))
            })();
            if let Some((delta, net)) = accounting {
                path.realized_wealth_change_18 = Some(delta);
                path.net_execution_18 = Some(net);
            } else {
                path.censored = true;
            }
            if self.recent.len() >= 8192 {
                self.evicted_ns = self.recent.pop_front().map(|p| p.started_ns);
            }
            self.recent.push_back(path);
        }
    }

    pub(super) fn evidence(
        &self,
        state: &State,
        model: &Model,
        through: &Watermark,
        funding: &HorizonFundingEvidence,
        rows: &[TerminalExitRow],
        mandate: &OperatingAuthorization,
    ) -> Result<OrderContinuationEvidence> {
        let now = state.clock_ns;
        let start = now.saturating_sub((mandate.evidence_window_seconds * 1e9) as u64);
        let proof = model
            .execution
            .qualification
            .as_ref()
            .ok_or("missing scored command paths")?;
        let (lattice, gross) = state.funded_continuation_domain(now, model.support.maximum_inventory_lots)?;
        let contract = &state.config.contract;
        let units = contract.units();
        let mut maximum_duration = 0;
        let mut maximum_requests = 0.0_f64;
        let mut variation = 0.0_f64;
        let authorization = fingerprint(&state.config.mandate)?;
        let matches = |path: &Clearance| {
            path.market.as_ref() == Some(&model.market.parameters_sha256)
                && path.authorization.as_ref() == Some(&authorization)
                && path.rule_version == contract.identity.rules_version
                && path.started_ns >= start
        };
        if self.evicted_ns.is_some_and(|at| at >= start) {
            return Err("joint clearance evidence window truncated".into());
        }
        let open = self.open.as_ref().filter(|p| matches(p));
        if open.is_some_and(|path| path.gross_order_atoms <= 0 || path.gross_order_atoms % units.lot != 0) {
            return Err("unresolved joint clearance has unknown size".into());
        }
        let samples: Vec<_> = self.recent.iter().filter(|p| matches(p))
            .filter(|p| p.opening_position_atoms.is_none_or(|q| q % units.lot != 0
                || (q / units.lot).unsigned_abs() <= u64::from(gross))).collect();
        let mut by_command = BTreeMap::new();
        for &path in &samples {
            if path.opening_position_atoms.is_none_or(|q| q % units.lot != 0
                || (q / units.lot).unsigned_abs() > u64::from(gross)) {
                continue;
            }
            if let Some(key) = path.command_scope {
                by_command.entry(key).or_insert_with(Vec::new).push(path);
            }
        }
        let mut by_size = BTreeMap::<i64, Vec<&Clearance>>::new();
        for path in &samples {
            if path.gross_order_atoms <= 0 || path.gross_order_atoms % units.lot != 0 {
                return Err("unpriced or censored joint clearance path".into());
            }
            by_size
                .entry(path.gross_order_atoms / units.lot)
                .or_default()
                .push(path);
        }
        let mut covered = 0;
        for (size, paths) in by_size {
            if size != covered + 1
                || paths.iter().any(|p| p.censored || p.net_execution_18.is_none() || p.realized_wealth_change_18.is_none())
                || open.is_some_and(|p| p.gross_order_atoms / units.lot == size)
            {
                break;
            }
            let (train, score) = paths.split_at(paths.len() / 2);
            let rank = ((score.len() + 1) * 95).div_ceil(100);
            if train.len()
                < usize::try_from(mandate.minimum_window_fills)
                    .unwrap_or(usize::MAX)
                    .max(2)
                || rank > score.len()
            {
                break;
            }
            // Marginal upper prediction quantiles under stationary clearance
            // conditional on size, market basis and current contract rules.
            let upper = |get: fn(&Clearance) -> f64| -> f64 {
                let fitted = train.iter().map(|p| get(p)).sum::<f64>() / train.len() as f64;
                let mut errors: Vec<_> = score.iter().map(|p| (get(p) - fitted).max(0.0)).collect();
                errors.sort_by(f64::total_cmp);
                (fitted + errors[rank - 1]).next_up()
            };
            maximum_duration =
                maximum_duration.max(upper(|p| (p.end_ns - p.started_ns) as f64).ceil() as u64);
            maximum_requests = maximum_requests.max(upper(|p| p.requests as f64));
            variation = variation.max(upper(|p| p.mark_variation));
            covered = size;
        }
        if covered == 0 {
            return Err("no scored joint clearance size".into());
        }
        let end = funding.operating_end_ns;
        if end.checked_add(maximum_duration).is_none_or(|last| {
            state
                .config
                .mandate
                .disposal_cutoff_ns
                .is_none_or(|cut| last > cut)
                || last >= funding.first_excluded_earliest_ns
        }) {
            return Err("joint clearance exceeds exit or Funding coverage".into());
        }
        let time = Interval::new(0.0, (end - now) as f64 / 1e9)?;
        let mark = state.official_mark_support_money_per_lot(model)?;
        let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
        let per_tick = Interval::from_integer(contract.notional(units.tick, units.lot)?)
            .div_positive(scale)?;
        let exposure = Interval::from_integer(i128::from(gross));
        let upper = |value: f64| Interval::new(0.0, value);
        let mut terminal = ValueVector::zero();
        for row in rows {
            for outcome in &row.outcomes {
                match &outcome.remainder {
                    TerminalRemainder::SettledFlat => (),
                    TerminalRemainder::Outstanding(Some(v)) => terminal = terminal.hull(v)?,
                    TerminalRemainder::Outstanding(None) => {
                        return Err("joint path lacks inventory exit valuation".into());
                    }
                }
            }
        }
        let touch = state.external_touch()?;
        // A fill or a favorable clearing result at a different price or under
        // another command cannot qualify the actual net cash forecast.
        by_command.retain(|key, paths| {
            if open.is_some_and(|p| p.command_scope.is_none() || p.command_scope == Some(*key)) {
                return false;
            }
            clearance_cash_scored(paths, mandate.minimum_window_fills)
        });
        let mut geometries = BTreeMap::new();
        let mut price_support: Option<(i64, i64)> = None;
        for cell in &proof.command_effects {
            let key = (cell.key.operation, cell.key.geometry, cell.key.concurrent_orders_sha256);
            if cell.key.geometry.spread_ticks != touch.spread_ticks() {
                continue;
            }
            for quote in cell
                .key
                .geometry
                .previous
                .iter()
                .chain(&cell.key.geometry.requested)
            {
                if quote.remaining_lots > covered {
                    continue;
                }
                let price = if quote.side == 1 {
                    touch.bid_ticks.checked_sub(quote.passive_offset_ticks)
                } else {
                    touch.ask_ticks.checked_add(quote.passive_offset_ticks)
                };
                let Some(price) = price.filter(|v| *v > 0) else {
                    continue;
                };
                price_support = Some(price_support.map_or((price, price), |(lo, hi)| {
                    (lo.min(price), hi.max(price))
                }));
                if !by_command.contains_key(&key) { continue; }
                let atoms = price
                    .checked_mul(units.tick)
                    .ok_or("joint price overflow")?;
                let Some(depth) = mm_core::control::execution::covered_depth_lots(
                    &state.book,
                    quote.side,
                    atoms,
                    units.lot,
                ) else {
                    continue;
                };
                geometries.insert((quote.side, price, quote.remaining_lots), depth);
            }
        }
        if geometries.is_empty() {
            return Err("no forward-scored joint order geometry at the current spread".into());
        }
        // The unresolved path still owns quotes without a calibrated result.
        let (low, high) = price_support.ok_or("missing joint price support")?;
        let max_price = high.checked_mul(units.tick).ok_or("joint price overflow")?;
        let execution_price = per_tick.mul(
            Interval::from_integer(i128::from(low)).hull(Interval::from_integer(i128::from(high))),
        )?;
        let notional = Interval::from_integer(contract.notional(max_price, units.lot)?)
            .div_positive(scale)?
            .mul(Interval::from_integer(i128::from(covered)))?;
        let fees = contract
            .fee_schedule
            .as_ref()
            .ok_or("joint path lacks fee evidence")?;
        let fee_rate = Interval::from_integer(i128::from(fees.maker_fee_millibp).abs())
            .div_positive(Interval::from_integer(
                mm_core::contracts::FEE_RATE_DENOMINATOR,
            ))?;
        let rounding = Interval::from_integer(i128::from(covered) * i128::from(units.lot))
            .div_positive(Interval::from_integer(
                10_i128.pow(u32::from(fees.rounding_scale)),
            ))?;
        // Mark initial inventory by its change. Each passive fill contributes
        // only its execution-to-closing-Mark difference to self-financing wealth.
        let fill_move = mark.sub(execution_price)?;
        let fill_cost = fill_move.lower.abs().max(fill_move.upper.abs());
        let span = mark.sub(mark)?.upper;
        let mut wealth = exposure
            .scale(span)?
            .add(Interval::from_integer(i128::from(covered)).scale(fill_cost)?)?
            .add(notional.mul(fee_rate)?)?
            .add(rounding)?;
        // Forward outcomes must agree with the proposed self-financing support.
        // Check execution separately, so a favorable move on the initial
        // inventory cannot hide a fee, price or side attribution error.
        for path in samples.iter().filter(|p| p.gross_order_atoms / units.lot <= covered) {
            let size = Interval::from_integer(i128::from(path.gross_order_atoms / units.lot));
            let execution_bound = size.scale(fill_cost)?.add(notional.mul(fee_rate)?)?.add(rounding)?;
            let money = |atoms| Interval::from_integer(atoms).div_positive(Interval::point(1e18));
            let execution = money(path.net_execution_18.ok_or("missing joint execution label")?)?;
            let flows = path.cash.ok_or("missing joint cash attribution")?;
            let pnl = path.realized_wealth_change_18
                .and_then(|v| v.checked_sub(flows.funding_18))
                .and_then(|v| v.checked_sub(flows.other_trading_cash_18))
                .ok_or("missing non-Funding joint wealth label")?;
            let pnl = money(pnl)?;
            if execution.lower < -execution_bound.upper || execution.upper > execution_bound.upper
                || pnl.lower < -wealth.upper || pnl.upper > wealth.upper {
                return Err("observed joint execution or marked wealth outside proposed support".into());
            }
        }
        let pre_funding_support = Interval::new(-wealth.upper, wealth.upper)?;
        let mut funding_span = Interval::point(0.0);
        for settlement in &funding.settlements {
            let r = settlement.rate.lower.abs().max(settlement.rate.upper.abs());
            let amount = mark.mul(exposure)?.scale(r)?;
            funding_span = funding_span.add(Interval::new(-amount.upper, amount.upper)?)?;
            wealth = wealth.add(amount)?;
        }
        let margin = Interval::from_integer(
            contract.required_margin(
                contract.notional(
                    max_price.max(
                        model
                            .support
                            .maximum_mark_ticks
                            .checked_add(1)
                            .and_then(|p| p.checked_mul(units.tick))
                            .ok_or("joint margin price overflow")?,
                    ),
                    i64::from(gross)
                        .checked_mul(units.lot)
                        .ok_or("joint inventory overflow")?,
                )?,
            )?,
        )
        .div_positive(scale)?;
        let duration = time.add(Interval::new(0.0, maximum_duration as f64 / 1e9)?)?;
        let tick_exposure = exposure.mul(per_tick)?;
        let mut path = ValueVector {
            maker_notional: upper(notional.upper)?,
            profit: Interval::new(-wealth.upper, wealth.upper)?,
            running_risk: upper(tick_exposure.mul(tick_exposure)?.scale(variation)?.upper)?,
            resources: [
                upper(maximum_requests)?,
                upper(margin.mul(duration)?.upper)?,
            ],
        };
        path = path.add(&terminal)?;
        let reference = path.hull(&ValueVector::zero())?;
        let residual = path.sub(&reference)?.hull(&ValueVector::zero())?;
        let bounds = ContinuationLotBounds {
            maximum_concurrent_lots: Some(covered.min(i64::from(gross)) as u32),
            remaining_seconds: time,
            per_second: ValueVector::zero(),
            before_end_jumps: ValueVector::zero(),
            disposal: path,
        };
        let mut resting = geometries
            .iter()
            .map(|(&(side, price_ticks, remaining), &depth)| {
                Ok(RestingOrderBounds {
                    side,
                    price_ticks,
                    ahead_lots: Interval::new(0.0, depth as f64)?,
                    exact_queue: false,
                    minimum_observed_age_ns: 0,
                    maximum_observed_age_ns: maximum_duration,
                    minimum_remaining_lots: remaining,
                    maximum_remaining_lots: remaining,
                    per_second: ValueVector::zero(),
                    before_end_jumps: ValueVector::zero(),
                    disposal: residual.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // A fitted mean for one source inventory cannot price a different
        // inventory in the kernel. Require coverage of the whole feasible
        // lattice for this quote and hull its conditional means across lots.
        let mut cells = BTreeMap::new();
        for path in samples.iter().copied().chain(open) {
            let Some(cut) = &path.resting else { continue; };
            if cut.spread != touch.spread_ticks() || !lattice.contains(&cut.position_lots)
                || cut.quote.remaining_lots > covered || cut.age_ns > maximum_duration {
                continue;
            }
            let price = if cut.quote.side == 1 { touch.bid_ticks.checked_sub(cut.quote.passive_offset_ticks) }
                else { touch.ask_ticks.checked_add(cut.quote.passive_offset_ticks) };
            if price != Some(cut.price_ticks) { continue; }
            let key = (cut.quote, cut.price_ticks, cut.queue.lower.to_bits(), cut.queue.upper.to_bits(), cut.age_ns);
            let label = (!path.censored).then_some(cut.cleared_profit_18).flatten();
            cells.entry(key).or_insert_with(BTreeMap::new)
                .entry(cut.position_lots).or_insert_with(Vec::new).push(label);
        }
        let cell_count = cells.values().map(|rows| rows.len()).sum::<usize>();
        for ((quote, price_ticks, lo, hi, age), positions) in cells {
            if !geometries.contains_key(&(quote.side, price_ticks, quote.remaining_lots)) { continue; }
            let room = i64::from(gross) - quote.remaining_lots;
            let low = (*lattice.start()).max(-room);
            let high = (*lattice.end()).min(room);
            if low > high { continue; }
            let required = usize::try_from(i128::from(high) - i128::from(low) + 1)
                .map_err(|_| "conditional inventory lattice exceeds address space")?;
            if positions.len() < required { continue; }
            let mut mean = None::<Interval>;
            let mut fitted = 0usize;
            for (_, labels) in positions.range(low..=high) {
                let Some(value) = forward_cash_mean(labels, pre_funding_support, cell_count, mandate.minimum_window_fills)? else {
                    break;
                };
                mean = Some(mean.map_or(value, |prior| prior.hull(value)));
                fitted += 1;
            }
            if fitted != required { continue; }
            let Some(mean) = mean else { continue; };
            let mut value = residual.clone();
            value.profit = mean.add(funding_span)?.add(terminal.profit)?.sub(reference.profit)?
                .clamp(residual.profit.lower, residual.profit.upper)?;
            resting.push(RestingOrderBounds {
                side: quote.side, price_ticks, ahead_lots: Interval::new(f64::from_bits(lo), f64::from_bits(hi))?,
                exact_queue: true, minimum_observed_age_ns: age, maximum_observed_age_ns: age,
                minimum_remaining_lots: quote.remaining_lots, maximum_remaining_lots: quote.remaining_lots,
                per_second: ValueVector::zero(), before_end_jumps: ValueVector::zero(), disposal: value,
            });
        }
        Ok(OrderContinuationEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            valuation_cut_sha256: state.working_transition_cut()?,
            joint_path_law_sha256: fingerprint(&(
                "local-joint-clearance-v2",
                through,
                &samples,
                &proof.scored_through,
                funding,
                rows,
                &bounds,
                &resting,
            ))?,
            operating_end_ns: end,
            valid_until_ns: end.min(proof.valid_until_ns),
            maximum_gross_lots: gross,
            maximum_order_portfolio_lots: covered.min(i64::from(gross)) as u32,
            resting_orders: resting,
            inventory_reference: reference,
            joint_resting_residual: residual,
            pending_command: bounds.clone(),
            uncovered_command: bounds,
        })
    }
}

// Under a stable conditional law, score the later half against a prediction
// fixed from the earlier half. Use the entire observed cash distribution,
// including zero executions. This qualifies the geometry, not a hard bound
// on future cash or on the duration of a still-open obligation.
fn clearance_cash_scored(paths: &[&Clearance], minimum: u64) -> bool {
    let (train, forward) = paths.split_at(paths.len() / 2);
    if train.len() < usize::try_from(minimum).unwrap_or(usize::MAX).max(2)
        || forward.is_empty() || paths.iter().any(|path| path.censored) {
        return false;
    }
    let Some(mut fitted) = train.iter().map(|path| path.net_execution_18).collect::<Option<Vec<_>>>() else {
        return false;
    };
    fitted.sort_unstable();
    // An exchangeable rank prediction has one tail beyond each extreme.
    // Refuse a scope too small to give the training interval 95% coverage.
    if fitted.len() < 39 { return false; }
    let lower = fitted[0];
    let upper = fitted[fitted.len() - 1];
    let mut misses = 0usize;
    for path in forward {
        let Some(net) = path.net_execution_18 else { return false; };
        misses += usize::from(net < lower || net > upper);
    }
    misses.saturating_mul(20) <= forward.len()
}

/// Bounded conditional-mean intervals for a stable clearance law. Evaluate
/// the fit prospectively; a disjoint forward interval withdraws refinement.
/// Missing outcomes contribute their whole supported interval to both means.
fn forward_cash_mean(labels: &[Option<i128>], support: Interval, cells: usize, minimum: u64) -> Result<Option<Interval>> {
    let (train, forward) = labels.split_at(labels.len() / 2);
    if train.len() < usize::try_from(minimum).unwrap_or(usize::MAX).max(2) { return Ok(None); }
    let estimate = |part: &[Option<i128>]| -> Result<Option<Interval>> {
        let n = Interval::from_integer(part.len() as i128);
        let mut sum = Interval::point(0.0);
        for label in part {
            let value = match label {
                Some(atoms) => Interval::from_integer(*atoms).div_positive(Interval::point(1e18))?,
                None => support,
            };
            if value.lower < support.lower || value.upper > support.upper { return Ok(None); }
            sum = sum.add(value)?;
        }
        let family = Interval::from_integer(cells as i128).scale(4.0 * INVERSE_COVERAGE_MISSES)?;
        let radius = family.mul(n)?.mul(n.add(Interval::point(1.0))?)?.ln()?
            .div_positive(n.scale(2.0)?)?.sqrt()?;
        let width = Interval::point(support.upper).sub(Interval::point(support.lower))?;
        let error = width.mul(radius)?.upper;
        Ok(Some(sum.div_positive(n)?.add(Interval::new(-error, error)?)?.clamp(support.lower, support.upper)?))
    };
    let (Some(fit), Some(scored)) = (estimate(train)?, estimate(forward)?) else { return Ok(None); };
    Ok(fit.clamp(scored.lower, scored.upper).ok())
}
