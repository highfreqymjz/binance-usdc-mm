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
    gross_order_atoms: i64,
    opening_position_atoms: Option<i64>,
    opening_wealth_18: Option<i128>,
    cash: Option<TerminalCashFlows>,
    net_execution_18: Option<i128>,
    realized_wealth_change_18: Option<i128>,
    managed_ids: Option<Vec<u64>>,
    requests: u64,
    mark_variation: f64,
    censored: bool,
}

impl OrderLearning {
    pub(super) fn observe(&mut self, before: &State, after: &State, event: &Event) {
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
                gross_order_atoms: gross.unwrap_or(0),
                opening_position_atoms: Some(before.ledger.position),
                opening_wealth_18: TerminalDisposalObservation::observed_wealth(
                    before, before.position_confirmed, before.official_mark.as_ref()),
                cash: TerminalCashFlows::start(before),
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
        let (_, gross) = state.funded_continuation_domain(now, model.support.maximum_inventory_lots)?;
        let contract = &state.config.contract;
        let units = contract.units();
        let mut maximum_duration = 0;
        let mut maximum_requests = 0.0_f64;
        let mut variation = 0.0_f64;
        let matches = |path: &Clearance| {
            path.market.as_ref() == Some(&model.market.parameters_sha256)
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
        let samples: Vec<_> = self.recent.iter().filter(|p| matches(p)).collect();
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
        let mut geometries = BTreeMap::new();
        for cell in &proof.command_effects {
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
        let mut prices = geometries.keys().map(|(_, price, _)| *price);
        let first = prices
            .next()
            .ok_or("no qualified joint order prices at the current spread")?;
        let (low, high) = prices.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p)));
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
        for settlement in &funding.settlements {
            let r = settlement.rate.lower.abs().max(settlement.rate.upper.abs());
            wealth = wealth.add(mark.mul(exposure)?.scale(r)?)?;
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
        let resting = geometries
            .into_iter()
            .map(|((side, price_ticks, remaining), depth)| {
                Ok(RestingOrderBounds {
                    side,
                    price_ticks,
                    ahead_lots: Interval::new(0.0, depth as f64)?,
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
        Ok(OrderContinuationEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            valuation_cut_sha256: state.working_transition_cut()?,
            joint_path_law_sha256: fingerprint(&(
                "local-joint-clearance-v1",
                through,
                &samples,
                &proof.scored_through,
                funding,
                rows,
                &bounds,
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
