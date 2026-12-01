//! Time and resource cost to clear a joint passive portfolio. A sample
//! stays open across partial fills, missing results and late fee reports.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::{
        ClearanceScope, ContinuationLotBounds, HorizonFundingEvidence, OrderContinuationEvidence,
        RestingOrderBounds, RestingPortfolioBounds, RestingPortfolioOrderBounds,
        RestingPortfolioSubsetBounds,
    },
    terminal::TerminalExitRow,
};
use mm_core::facts::OfficialMark;

#[derive(Default, Serialize, Deserialize, Clone)]
pub(super) struct OrderLearning {
    open: Option<Clearance>,
    recent: VecDeque<Clearance>,
    evicted_ns: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Clearance {
    origin_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_sequence: Option<u64>,
    opening_bid_ticks: Option<i64>,
    started_ns: u64,
    end_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    market_scope_sha256: Option<String>,
    rule_version: u64,
    command_scope: Option<(CommandOperation, CommandGeometry, [u8; 32])>,
    authorization: Option<String>,
    gross_order_atoms: i64,
    opening_position_atoms: Option<i64>,
    final_position_atoms: Option<i64>,
    opening_wealth_18: Option<i128>,
    cash: Option<TerminalCashFlows>,
    resting: Option<RestingCut>,
    partial_resting: Option<RestingCut>,
    joint_resting: Option<JointRestingCut>,
    partial_joint_resting: Option<JointRestingCut>,
    net_execution_18: Option<i128>,
    realized_wealth_change_18: Option<i128>,
    managed_ids: Option<Vec<u64>>,
    requests: u64,
    mark_variation: f64,
    censored: bool,
}

/// One predictable sampling cut per clearance, taken before its subsequent
/// fills. An outstanding result and an accepted resting order have different laws.
#[derive(Serialize, Deserialize, Clone)]
struct RestingCut {
    order_total_lots: i64,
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

#[derive(Serialize, Deserialize, Clone)]
struct JointRestingOrderCut {
    id: u64,
    generation: u64,
    side: i8,
    price_ticks: i64,
    total_lots: i64,
    remaining_lots: i64,
    queue: Interval,
    age_ns: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct JointRestingCut {
    orders: Vec<JointRestingOrderCut>,
    spread: i64,
    position_lots: i64,
    opening_wealth_18: i128,
    funding_at_start: i128,
    other_cash_at_start: i128,
    cleared_profit_18: Option<i128>,
}

impl JointRestingCut {
    fn capture(state: &State, cash: TerminalCashFlows, mark: &OfficialMark) -> Option<Self> {
        if !state.position_confirmed || state.ledger.missing_fees() != 0
            || state.pending_commands().next().is_some() || state.unsettled_terminal_reports().next().is_some()
            || state.active_orders().count() == 0 || state.active_orders().count() != state.execution.orders.len() {
            return None;
        }
        let touch = state.external_touch().ok()?;
        let lot = state.config.contract.units().lot;
        let position = state.ledger.position;
        if lot <= 0 || position % lot != 0 { return None; }
        let mut orders = Vec::new();
        for (key, order) in state.execution.orders.iter() {
            if !order.resting || order.command_pending || order.reduce_only { return None; }
            let id = key.id;
            let managed = state.orders.get(&id)?;
            if managed.generation != key.generation { return None; }
            let queue = order.queue_ahead_lots?;
            queue.validate().ok()?;
            orders.push(JointRestingOrderCut {
                id,
                generation: managed.generation,
                side: order.side,
                price_ticks: order.price_ticks,
                total_lots: order.remaining_lots.checked_add(order.filled_lots)?,
                remaining_lots: order.remaining_lots,
                queue,
                age_ns: state.clock_ns.checked_sub(order.confirmed_resting_since_ns?)?,
            });
        }
        // Keep the published coordinate order independent of exchange order IDs
        // and generations, including portfolios with geometrically identical orders.
        orders.sort_by_key(|order| (
            order.side, order.price_ticks, order.total_lots, order.remaining_lots,
            order.queue.lower.to_bits(), order.queue.upper.to_bits(), order.age_ns,
        ));
        Some(Self {
            orders,
            spread: touch.spread_ticks(),
            position_lots: position / lot,
            opening_wealth_18: TerminalDisposalObservation::observed_wealth(state, true, Some(mark))?,
            funding_at_start: cash.funding_18,
            other_cash_at_start: cash.other_trading_cash_18,
            cleared_profit_18: None,
        })
    }

    fn structural_profile(&self) -> Vec<(i8, i64, i64)> {
        self.orders.iter().map(|order| (
            order.side, order.price_ticks, order.total_lots,
        )).collect()
    }
}

impl RestingCut {
    fn capture(state: &State, cash: TerminalCashFlows, mark: &OfficialMark) -> Option<Self> {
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
            order_total_lots: order.remaining_lots.checked_add(order.filled_lots)?,
            quote: CommandQuote::from_ticks(order.side, order.price_ticks, order.remaining_lots, &touch).ok()?,
            spread: touch.spread_ticks(), price_ticks: order.price_ticks, queue, age_ns, position_lots: q / lot,
            opening_wealth_18: TerminalDisposalObservation::observed_wealth(state, true, Some(mark))?,
            funding_at_start: cash.funding_18, other_cash_at_start: cash.other_trading_cash_18, cleared_profit_18: None,
        })
    }
}

#[derive(Clone, Copy)]
enum RestingObservation<'a> {
    Joint(&'a JointRestingCut),
    Single(&'a RestingCut),
}

impl RestingObservation<'_> {
    fn group(self) -> (i64, i64, Vec<(i8, i64, i64)>) {
        match self {
            Self::Joint(cut) => (cut.position_lots, cut.spread, cut.structural_profile()),
            Self::Single(cut) => (cut.position_lots, cut.spread,
                vec![(cut.quote.side, cut.price_ticks, cut.order_total_lots)]),
        }
    }

    fn member(self, index: usize) -> Option<(i64, Interval, u64)> {
        match self {
            Self::Joint(cut) => cut.orders.get(index).map(|order|
                (order.remaining_lots, order.queue, order.age_ns)),
            Self::Single(cut) if index == 0 => Some((cut.quote.remaining_lots, cut.queue, cut.age_ns)),
            Self::Single(_) => None,
        }
    }

    fn cleared_profit(self) -> Option<i128> {
        match self {
            Self::Joint(cut) => cut.cleared_profit_18,
            Self::Single(cut) => cut.cleared_profit_18,
        }
    }
}

fn clearance_mark(state: &State) -> Option<&OfficialMark> {
    let mark = state.official_mark.as_ref()?;
    let maximum_age = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
    let age = state.clock_ns.checked_sub(mark.receive_ns)?;
    (mark.price_atoms > 0 && age <= maximum_age).then_some(mark)
}

impl OrderLearning {
    pub(super) fn observe(&mut self, sequence: u64, before: &State, after: &State, event: &Event, origin: Option<&AttemptOrigin>) {
        let window_start = after.config.mandate.operating.as_ref()
            .map_or(0, |mandate| evidence_window_start(after.clock_ns, mandate));
        prune_evidence_window(&mut self.recent, &mut self.evicted_ns, window_start, |row| row.started_ns);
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
        if matches!(action, Some(Action::Post { .. })) && let Some(mut path) = self.open.take() {
            // The new order changes the set of cash and inventory obligations.
            // Censor the old path and measure the new portfolio from this Attempt.
            path.censored = true;
            path.end_ns = before.clock_ns;
            path.ended_sequence = Some(sequence);
            let started_ns = path.started_ns;
            retain_evidence(&mut self.recent, &mut self.evicted_ns, path, started_ns, window_start);
        }
        if self.open.is_none() && !passive {
            return;
        }
        let marks = clearance_mark(before).zip(clearance_mark(after));
        if self.open.is_none() && passive {
            let gross = after.executable_order_quantity().ok();
            self.open = Some(Clearance {
                opening_bid_ticks: origin.and_then(|o| o.external_touch.as_ref()).map(|t| t.bid_ticks),
                origin_sequence: origin.map(|o| o.through.sequence),
                started_sequence: Some(sequence),
                ended_sequence: None,
                started_ns: after.clock_ns,
                end_ns: after.clock_ns,
                market_scope_sha256: before.model.as_deref()
                    .and_then(|model| trajectory_market_scope(model).ok()),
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
                opening_position_atoms: before.position_confirmed.then_some(before.ledger.position),
                final_position_atoms: None,
                opening_wealth_18: TerminalDisposalObservation::observed_wealth(
                    before, before.position_confirmed, marks.map(|(mark, _)| mark)),
                cash: TerminalCashFlows::start(before),
                resting: None,
                partial_resting: None,
                joint_resting: None,
                partial_joint_resting: None,
                net_execution_18: None,
                realized_wealth_change_18: None,
                managed_ids: Some(after.active_orders().map(|(&id, _)| id).collect()),
                requests: 0,
                mark_variation: 0.0,
                censored: gross.is_none() || !before.position_confirmed,
            });
        } else if let Some(path) = self.open.as_mut() {
            if action.is_some() {
                path.requests = path.requests.saturating_add(1);
            }
            // A cancellation or same-order amendment can belong to the clearing policy.
            path.censored |= matches!(action, Some(Action::Reduce { .. }))
                || matches!(action, Some(Action::Amend { .. }))
                    && after
                        .executable_order_quantity()
                        .map_or(true, |gross| gross > path.gross_order_atoms);
        }
        let Some(path) = self.open.as_mut() else {
            return;
        };
        let mut unexpected_trade = false;
        path.cash = path.cash.and_then(|cash| cash.advance(before, after, |trade| {
            unexpected_trade |= trade.maker != Some(true)
                || !trade.managed_order_id.is_some_and(|id| {
                    path.managed_ids.as_ref().is_some_and(|ids| ids.binary_search(&id).is_ok())
                });
        }));
        path.censored |= path.cash.is_none()
            || unexpected_trade
            || (!Arc::ptr_eq(&before.config, &after.config)
                && fingerprint(&after.config.mandate).ok() != path.authorization)
            || trajectory_market_changed(before, after)
            || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.config.contract.identity.rules_version != path.rule_version;
        if let Some((a, b)) = marks {
            let ticks = (i128::from(a.price_atoms) - i128::from(b.price_atoms)) as f64
                / after.config.contract.units().tick as f64;
            path.mark_variation += ticks * ticks;
            if !path.censored && let Some(cash) = path.cash {
                if path.resting.is_none() {
                    path.resting = RestingCut::capture(after, cash, b);
                }
                if path.partial_resting.is_none()
                    && path.resting.as_ref().is_some_and(|r| r.order_total_lots == r.quote.remaining_lots)
                    && after.execution.orders.values().any(|o| o.filled_lots > 0 && o.remaining_lots > 0)
                {
                    path.partial_resting = RestingCut::capture(after, cash, b);
                }
                if path.joint_resting.is_none() {
                    path.joint_resting = JointRestingCut::capture(after, cash, b);
                }
                if path.partial_joint_resting.is_none()
                    && let Some(origin) = &path.joint_resting
                    && (after.active_orders().len() < origin.orders.len()
                        || origin.orders.iter().any(|order| {
                            after.execution.orders.get(&mm_core::joint::control::OrderKey { id: order.id, generation: order.generation })
                                .is_some_and(|current| current.remaining_lots < order.remaining_lots)
                        }))
                {
                    path.partial_joint_resting = JointRestingCut::capture(after, cash, b);
                }
            }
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
            path.ended_sequence = Some(sequence);
            path.final_position_atoms = after.position_confirmed.then_some(after.ledger.position);
            let accounting = (|| {
                let (_, mark) = marks?;
                let flows = path.cash?;
                let position = path.opening_position_atoms?;
                let (cash, _) = after.ledger.exact_trading_cash_ratio(after.config.contract.money_decimals).ok()?;
                if !flows.matches(cash, i128::from(after.ledger.position) - i128::from(position)) {
                    return None;
                }
                let wealth = TerminalDisposalObservation::observed_wealth(after, after.position_confirmed, Some(mark))?;
                let delta = wealth.checked_sub(path.opening_wealth_18?)?;
                let marked_fills = flows.net_fill_atoms.checked_mul(i128::from(mark.price_atoms))?
                    .checked_mul(AttemptAccountingBasis::capture(after)?.multiplier_18)?;
                let net = flows.gross_trade_cash_18.checked_add(marked_fills)?.checked_sub(flows.booked_fees_18)?;
                for resting in path.resting.iter_mut().chain(&mut path.partial_resting) {
                    resting.cleared_profit_18 = wealth.checked_sub(resting.opening_wealth_18)
                        .and_then(|v| v.checked_sub(flows.funding_18.checked_sub(resting.funding_at_start)?))
                        .and_then(|v| v.checked_sub(flows.other_trading_cash_18.checked_sub(resting.other_cash_at_start)?));
                }
                for resting in path.joint_resting.iter_mut().chain(&mut path.partial_joint_resting) {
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
            let started_ns = path.started_ns;
            retain_evidence(&mut self.recent, &mut self.evicted_ns, path, started_ns, window_start);
        }
    }

    pub(super) fn evidence(
        &self,
        state: &State,
        model: &Model,
        through: &Watermark,
        latest_sequence: u64,
        attempts: &AttemptPublicEvidence,
        funding: &HorizonFundingEvidence,
        rows: &[TerminalExitRow],
        mandate: &OperatingAuthorization,
        mark_variation: Option<f64>,
    ) -> Result<OrderContinuationEvidence> {
        let now = state.clock_ns;
        let start = evidence_window_start(now, mandate);
        let Some(proof) = model.execution.qualification.as_ref() else {
            return Self::structural_evidence(state, model, through, funding, rows, mandate, mark_variation);
        };
        let (lattice, gross) = state.funded_continuation_domain(now, model.support.maximum_inventory_lots)?;
        let contract = &state.config.contract;
        let units = contract.units();
        let mut maximum_duration = 0;
        let mut maximum_requests = 0.0_f64;
        let mut variation = 0.0_f64;
        let authorization = fingerprint(&state.config.mandate)?;
        let market_scope_sha256 = trajectory_market_scope(model)?;
        let latest_cut = through.sequence == latest_sequence;
        let matches = |path: &Clearance| {
            path.market_scope_sha256.as_ref() == Some(&market_scope_sha256)
                && path.authorization.as_ref() == Some(&authorization)
                && path.rule_version == contract.identity.rules_version
                && path.started_ns >= start
                && path.started_sequence.or(path.origin_sequence)
                    .is_none_or(|sequence| sequence <= through.sequence)
        };
        if self.evicted_ns.is_some_and(|at| at >= start) {
            return Err("joint clearance evidence window truncated".into());
        }
        let in_domain = |p: &Clearance| -> Result<bool> {
            let q = p.opening_position_atoms
                .filter(|q| units.lot > 0 && q % units.lot == 0)
                .ok_or("unknown initial inventory in joint clearance window")?;
            if p.gross_order_atoms <= 0 || p.gross_order_atoms % units.lot != 0 {
                return Err("joint clearance has unknown size".into());
            }
            let inventory = q / units.lot;
            let outstanding = (p.gross_order_atoms / units.lot) as u64;
            Ok(p.managed_ids.as_ref().is_some_and(|ids| !ids.is_empty())
                && lattice.contains(&inventory)
                && inventory.unsigned_abs().saturating_add(outstanding) <= u64::from(gross))
        };
        let mut joint_samples = Vec::new();
        for path in self.recent.iter().filter(|p| matches(p)) {
            if !in_domain(path)? { continue; }
            if !latest_cut && path.ended_sequence.is_none_or(|end| end > through.sequence) {
                return Err("unresolved joint clearance at valuation WAL record".into());
            }
            joint_samples.push(path);
        }
        let joint_open = match self.open.as_ref().filter(|p| matches(p)) {
            Some(path) if in_domain(path)? => {
                if !latest_cut {
                    return Err("unresolved joint clearance at valuation WAL record".into());
                }
                Some(path)
            }
            _ => None,
        };
        let single_order = |path: &Clearance| path.managed_ids.as_ref().is_some_and(|ids| ids.len() == 1);
        let samples = joint_samples.iter().copied().filter(|path| single_order(path)).collect::<Vec<_>>();
        let open = joint_open.filter(|path| single_order(path));
        let touch = state.external_touch()?;
        let sizes = direct_sizes(&samples, open, units.lot, mandate.minimum_window_fills)?;
        let observations: BTreeMap<_, _> = attempts.samples.iter()
            .filter(|a| a.regime == attempts.regime && through.covers(&a.retained_through))
            .map(|a| (a.origin.through.sequence, a)).collect();
        let empty_geometry = CommandQuote::concurrent_order_geometry(Vec::new());
        let mut by_command = BTreeMap::new();
        for &path in &joint_samples {
            let lots = path.gross_order_atoms / units.lot;
            let Some(q) = path.opening_position_atoms.filter(|q| q % units.lot == 0) else { continue; };
            let inventory_lots = q / units.lot;
            if !lattice.contains(&inventory_lots)
                || inventory_lots.unsigned_abs().saturating_add(lots as u64) > u64::from(gross) {
                continue;
            }
            if path.opening_bid_ticks == Some(touch.bid_ticks)
                && let Some((operation, geometry, concurrent_orders_sha256)) = path.command_scope {
                if concurrent_orders_sha256 == empty_geometry && !sizes.contains_key(&lots) {
                    continue;
                }
                let scope = ClearanceScope { bid_ticks: touch.bid_ticks, portfolio_lots: lots as u32, inventory_lots,
                    operation, geometry, concurrent_orders_sha256 };
                by_command.entry(scope).or_insert_with(Vec::new).push(path);
            }
        }
        let geometries: BTreeSet<_> = proof.command_effects.iter().map(|c|
            (c.key.operation, c.key.geometry, c.key.concurrent_orders_sha256)).collect();
        let price_at = |quote: &CommandQuote| if quote.side == 1 {
            touch.bid_ticks.checked_sub(quote.passive_offset_ticks)
        } else {
            touch.ask_ticks.checked_add(quote.passive_offset_ticks)
        }.filter(|p| *p > 0);
        let depth_at = |quote: &CommandQuote| mm_core::control::execution::covered_depth_lots(
            &state.book, quote.side, price_at(quote)?.checked_mul(units.tick)?, units.lot);
        let mut enclose = |(duration, requests, mark_variation): (u64, f64, f64)| {
            maximum_duration = maximum_duration.max(duration);
            maximum_requests = maximum_requests.max(requests);
            variation = variation.max(mark_variation);
        };
        let concurrent_quotes = |scope: &ClearanceScope, path: &Clearance| -> Option<Vec<CommandQuote>> {
            if scope.concurrent_orders_sha256 == empty_geometry {
                return Some(Vec::new());
            }
            let sample = observations.get(&path.origin_sequence?)?;
            let origin = &sample.origin;
            let portfolio = origin.portfolio.as_ref()?;
            if origin.command_geometry(&units)? != scope.geometry
                || portfolio.position_atoms != path.opening_position_atoms?
            {
                return None;
            }
            let target = match &origin.action {
                mm_core::joint::control::Action::Post { key, .. }
                | mm_core::joint::control::Action::Cancel { key }
                | mm_core::joint::control::Action::Amend { key, .. } => key.id,
                _ => return None,
            };
            let quotes = portfolio.orders.as_ref()?.iter().filter(|order| order.id != target)
                .map(|order| {
                    if order.price_atoms % units.tick != 0 || order.remaining_atoms % units.lot != 0 {
                        return None;
                    }
                    CommandQuote::from_ticks(i8::try_from(order.side).ok()?, order.price_atoms / units.tick,
                        order.remaining_atoms / units.lot, origin.external_touch.as_ref()?).ok()
                }).collect::<Option<Vec<_>>>()?;
            let concurrent_lots = quotes.iter().try_fold(0i64, |sum, quote| sum.checked_add(quote.remaining_lots))?;
            let target_lots = scope.geometry.previous.into_iter().chain(scope.geometry.requested)
                .map(|quote| quote.remaining_lots).max()?;
            (!quotes.is_empty()
                && origin.concurrent_orders_sha256 == scope.concurrent_orders_sha256
                && CommandQuote::concurrent_order_geometry(quotes.clone()) == scope.concurrent_orders_sha256
                && concurrent_lots.checked_add(target_lots)? == i64::from(scope.portfolio_lots))
                .then_some(quotes)
        };
        let mut concurrent_support = BTreeMap::new();
        by_command.retain(|scope, paths| {
            if !geometries.contains(&(scope.operation, scope.geometry, scope.concurrent_orders_sha256))
                || scope.geometry.spread_ticks != touch.spread_ticks()
                || scope.geometry.previous.iter().chain(&scope.geometry.requested).any(|quote| depth_at(quote).is_none())
                || !clearance_cash_scored(paths, mandate.minimum_window_fills) { return false; }
            let Some(upper) = clearance_upper(paths, mandate.minimum_window_fills) else { return false; };
            let Some(quotes) = paths.first().and_then(|path| concurrent_quotes(scope, path)) else { return false; };
            if quotes.iter().any(|quote| depth_at(quote).is_none())
                || paths.iter().any(|path| concurrent_quotes(scope, path).is_none())
            {
                return false;
            }
            enclose(upper);
            concurrent_support.insert(*scope, quotes);
            true
        });
        let capacity = by_command.keys().map(|scope| i64::from(scope.portfolio_lots)).max()
            .ok_or("no forward-scored direct clearance command at the current spread")?;
        // A missing join could be an adverse outcome of any review in this
        // scope. It prevents conditional publication but preserves direct data.
        let mut branches = BTreeSet::new();
        for (&scope, paths) in &by_command {
            let mut groups = BTreeMap::new();
            let complete = paths.iter().all(|&path| {
                let Some(sample) = path.origin_sequence.and_then(|seq| observations.get(&seq)) else { return false; };
                let Some(key) = sample.stratum(units) else { return false; };
                if (key.operation, key.geometry, key.concurrent_orders_sha256)
                    != (scope.operation, scope.geometry, scope.concurrent_orders_sha256) { return false; }
                let Ok(index) = proof.command_effects.binary_search_by_key(&key, |c| c.key) else { return true; };
                let cell = &proof.command_effects[index];
                let shape = contract.fee_schedule.as_ref().and_then(|fees|
                    sample.settled_fill(key, units, contract, fees, model.support.maximum_market_age_ns));
                let effect = match shape {
                    Some(shape) if cell.settled_fills.iter().any(|f| f.shape == shape) => return true,
                    Some(_) => 4,
                    None => sample.effect_without_settled_fill(),
                };
                if effect == 3 || effect == 4 {
                    groups.entry((key, effect == 3)).or_insert_with(Vec::new).push(path);
                }
                true
            });
            if complete {
                for ((key, outstanding), paths) in groups {
                    if let Some(upper) = clearance_upper(&paths, mandate.minimum_window_fills) {
                        enclose(upper);
                        branches.insert((scope, key, outstanding));
                    }
                }
            }
        }
        let mut cells = BTreeMap::new();
        for (path, cut) in samples.iter().copied().chain(open).flat_map(|p|
            p.resting.iter().chain(&p.partial_resting).map(move |cut| (p, cut))) {
            let total = cut.order_total_lots;
            if cut.spread != touch.spread_ticks() || !lattice.contains(&cut.position_lots)
                || cut.quote.remaining_lots > capacity {
                continue;
            }
            let price = if cut.quote.side == 1 { touch.bid_ticks.checked_sub(cut.quote.passive_offset_ticks) }
                else { touch.ask_ticks.checked_add(cut.quote.passive_offset_ticks) };
            if price != Some(cut.price_ticks) { continue; }
            let key = (total, cut.quote, cut.price_ticks, cut.queue.lower.to_bits(), cut.queue.upper.to_bits(), cut.age_ns);
            cells.entry(key).or_insert_with(BTreeMap::new)
                .entry(cut.position_lots).or_insert_with(Vec::new).push((path, cut));
        }
        for positions in cells.values() {
            for observations in positions.values() {
                let paths = observations.iter().map(|&(p, _)| p).collect::<Vec<_>>();
                if let Some(upper) = clearance_upper(&paths, mandate.minimum_window_fills) {
                    enclose(upper);
                }
            }
        }
        let mut prices = by_command.keys().flat_map(|scope| scope.geometry.previous.iter()
            .chain(&scope.geometry.requested).chain(concurrent_support[scope].iter())).filter_map(price_at);
        let concurrent_lots = concurrent_support.values().filter(|quotes| !quotes.is_empty())
            .map(|quotes| quotes.iter().map(|quote| quote.remaining_lots as u32).sum()).max();
        let WholePath { end, mark, low, high, terminal, funding_span, pre_funding_support, reference, residual, bounds } =
            whole_path_bounds(state, model, funding, rows, now, gross, capacity, maximum_duration, maximum_requests,
                variation, &mut prices, concurrent_lots, by_command.values().flatten().copied())?;
        let mut resting = Vec::new();
        // A fitted mean for one source inventory cannot price a different
        // inventory in the kernel. Require coverage of the whole feasible
        // lattice for this quote and hull its conditional means across lots.
        let cell_count = cells.values().map(|rows| rows.len()).sum::<usize>();
        for ((total, quote, price_ticks, lo, hi, age), positions) in cells {
            if !(low..=high).contains(&price_ticks) || depth_at(&quote).is_none() { continue; }
            let room = i64::from(gross) - quote.remaining_lots;
            let low = (*lattice.start()).max(-room);
            let high = (*lattice.end()).min(room);
            if low > high { continue; }
            let required = usize::try_from(i128::from(high) - i128::from(low) + 1)
                .map_err(|_| "conditional inventory lattice exceeds address space")?;
            if positions.len() < required { continue; }
            let mut mean = None::<Interval>;
            let mut fitted = 0usize;
            for (_, observations) in positions.range(low..=high) {
                let paths = observations.iter().map(|&(p, _)| p).collect::<Vec<_>>();
                // For this exact resting cut, whole-path nonnegative costs
                // dominate suffix costs. Fit their ranks on this cell itself.
                let Some((duration, requests, mark_variation)) = clearance_upper(&paths, mandate.minimum_window_fills)
                    else { break; };
                if duration > maximum_duration || requests > maximum_requests || mark_variation > variation { break; }
                let labels = observations.iter().map(|(_, cut)| cut.cleared_profit_18).collect::<Vec<_>>();
                let Some(value) = forward_cash_mean(&labels, pre_funding_support, cell_count, mandate.minimum_window_fills)? else {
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
                order_total_lots: total, side: quote.side, price_ticks, ahead_lots: Interval::new(f64::from_bits(lo), f64::from_bits(hi))?,
                exact_queue: true, minimum_observed_age_ns: age, maximum_observed_age_ns: age,
                minimum_remaining_lots: quote.remaining_lots, maximum_remaining_lots: quote.remaining_lots,
                per_second: ValueVector::zero(), before_end_jumps: ValueVector::zero(), disposal: value,
            });
        }
        let mut joint_groups = BTreeMap::<
            (i64, i64, Vec<(i8, i64, i64)>),
            Vec<(&Clearance, RestingObservation<'_>)>,
        >::new();
        for path in joint_samples.iter().copied() {
            let mut seen = BTreeSet::new();
            let cuts = path.joint_resting.iter().map(RestingObservation::Joint)
                .chain(path.resting.iter().chain(&path.partial_resting).map(RestingObservation::Single))
                .chain(path.partial_joint_resting.iter().map(RestingObservation::Joint));
            for cut in cuts {
                let key = cut.group();
                // The dedicated singleton cut is retained even when an earlier
                // partial fill already occupied the joint successor slot.
                if seen.insert(key.clone()) {
                    joint_groups.entry(key).or_default().push((path, cut));
                }
            }
        }
        let joint_cells = joint_groups.len().max(1);
        let describe = |source_index: usize, member_index: usize, profile: &[(i8, i64, i64)],
            observations: &[(&Clearance, RestingObservation<'_>)]| -> Result<RestingPortfolioOrderBounds> {
            let (side, price_ticks, total_lots) = *profile.get(member_index)
                .ok_or("joint resting descriptor index is outside its profile")?;
            let (lots, mut queue, age) = observations.first().and_then(|(_, cut)| cut.member(member_index))
                .ok_or("joint resting descriptor lacks direct observations")?;
            let (mut minimum_remaining, mut maximum_remaining) = (lots, lots);
            let (mut minimum_age, mut maximum_age) = (age, age);
            for (_, cut) in &observations[1..] {
                let (lots, ahead, age) = cut.member(member_index)
                    .ok_or("joint portfolio observations have different geometry")?;
                queue = queue.hull(ahead);
                minimum_remaining = minimum_remaining.min(lots);
                maximum_remaining = maximum_remaining.max(lots);
                minimum_age = minimum_age.min(age);
                maximum_age = maximum_age.max(age);
            }
            Ok(RestingPortfolioOrderBounds {
                source_order_index: u32::try_from(source_index).map_err(|_| "joint order index exceeds schema")?,
                side, price_ticks, total_lots, minimum_remaining_lots: minimum_remaining,
                maximum_remaining_lots: maximum_remaining, ahead_lots: queue,
                minimum_resting_age_ns: minimum_age, maximum_resting_age_ns: maximum_age,
            })
        };
        let direct_residual = |observations: &[(&Clearance, RestingObservation<'_>)], inventory_lots: i64|
            -> Result<Option<ValueVector>> {
            let paths = observations.iter().map(|(path, _)| *path).collect::<Vec<_>>();
            let Some((duration, requests, mark_variation)) = clearance_upper(&paths, mandate.minimum_window_fills)
                else { return Ok(None) };
            if duration > maximum_duration || requests > maximum_requests || mark_variation > variation
                || !clearance_cash_scored(&paths, mandate.minimum_window_fills) {
                return Ok(None);
            }
            let labels = observations.iter().map(|(_, cut)| cut.cleared_profit()).collect::<Vec<_>>();
            let Some(mean) = forward_cash_mean(&labels, pre_funding_support, joint_cells, mandate.minimum_window_fills)?
                else { return Ok(None) };
            let mut terminal_at_end = None::<Interval>;
            for (path, _) in observations {
                let Some(position_atoms) = path.final_position_atoms.filter(|position| *position % units.lot == 0)
                    else { return Ok(None) };
                let final_lots = position_atoms / units.lot;
                let Some(row) = rows.iter().find(|row| row.inventory_lots == final_lots)
                    else { return Ok(None) };
                let value = row.clearance_value_envelope(mark)?.profit;
                terminal_at_end = Some(terminal_at_end.map_or(value, |prior| prior.hull(value)));
            }
            if !lattice.contains(&inventory_lots) { return Ok(None); }
            let terminal_at_end = terminal_at_end.ok_or("joint path has no terminal labels")?;
            let mut whole_path = bounds.disposal.clone();
            whole_path.profit = mean.add(funding_span)?.add(terminal_at_end)?
                .clamp(bounds.disposal.profit.lower, bounds.disposal.profit.upper)?;
            Ok(Some(whole_path.sub(&reference)?))
        };
        let mut joint_resting_portfolios = Vec::new();
        for ((inventory_lots, spread_ticks, profile), observations) in &joint_groups {
            let Some(profile_total_lots) = profile.iter().try_fold(0i64, |total, (_, _, lots)| {
                total.checked_add(i64::from(*lots))
            }) else {
                continue;
            };
            if profile.len() < 2 || *spread_ticks != touch.spread_ticks()
                || !lattice.contains(inventory_lots)
                || profile_total_lots > capacity
                || inventory_lots.unsigned_abs().saturating_add(profile_total_lots as u64) > u64::from(gross)
            {
                continue;
            }
            let quotes_supported = profile.iter().all(|&(side, price, lots)| {
                CommandQuote::from_ticks(side, price, lots, &touch).ok()
                    .and_then(|quote| depth_at(&quote)).is_some()
            });
            if !quotes_supported || direct_residual(observations, *inventory_lots)?.is_none() {
                continue;
            }
            let mut orders = Vec::new();
            for index in 0..profile.len() {
                orders.push(describe(index, index, profile, observations)?);
            }
            let mut bid_lots = 0i64;
            let mut ask_lots = 0i64;
            for order in &orders {
                if order.side > 0 {
                    bid_lots = bid_lots.checked_add(order.maximum_remaining_lots)
                        .ok_or("joint bid successor inventory overflow")?;
                } else {
                    ask_lots = ask_lots.checked_add(order.maximum_remaining_lots)
                        .ok_or("joint ask successor inventory overflow")?;
                }
            }
            let minimum_inventory = inventory_lots.checked_sub(ask_lots).ok_or("joint successor inventory overflow")?;
            let maximum_inventory = inventory_lots.checked_add(bid_lots).ok_or("joint successor inventory overflow")?;
            if minimum_inventory < *lattice.start() || maximum_inventory > *lattice.end() {
                continue;
            }
            let mut inventories = BTreeSet::from([*inventory_lots]);
            let mut subsets = Vec::new();
            for ((successor, spread, subset_profile), subset_observations) in joint_groups.range(
                (minimum_inventory, i64::MIN, Vec::new())..=(maximum_inventory, i64::MAX, Vec::new()),
            ) {
                if spread != spread_ticks || subset_profile.len() > profile.len() {
                    continue;
                }
                let mut selected = Vec::new();
                for geometry in subset_profile {
                    let mut matches = profile.iter().enumerate().filter(|(_, source)| *source == geometry);
                    let Some((index, _)) = matches.next() else { break };
                    if matches.next().is_some() { break; }
                    selected.push(index);
                }
                if selected.len() != subset_profile.len()
                    || selected.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    continue;
                }
                let mut members = Vec::new();
                for (member_index, &source_index) in selected.iter().enumerate() {
                    members.push(describe(source_index, member_index, subset_profile, subset_observations)?);
                }
                let Some(residual) = direct_residual(subset_observations, *successor)? else { continue };
                let subset = RestingPortfolioSubsetBounds { inventory_lots: *successor, members, residual };
                if subset.validate_successor(*inventory_lots, &orders, gross).is_err() {
                    continue;
                }
                inventories.insert(*successor);
                subsets.push(subset);
            }
            if !subsets.is_empty() {
                subsets.sort_unstable_by_key(RestingPortfolioSubsetBounds::key);
                joint_resting_portfolios.push(RestingPortfolioBounds {
                    inventory_lots: *inventory_lots,
                    spread_ticks: *spread_ticks,
                    orders,
                    successor_inventory_lots: inventories.into_iter().collect(),
                    subsets,
                });
            }
        }
        joint_resting_portfolios.sort_by_key(|portfolio| (
            portfolio.inventory_lots,
            portfolio.spread_ticks,
            portfolio.orders.iter().map(|order| (order.side, order.price_ticks, order.total_lots,
                order.minimum_remaining_lots, order.maximum_remaining_lots,
                order.ahead_lots.lower.to_bits(), order.ahead_lots.upper.to_bits(),
                order.minimum_resting_age_ns, order.maximum_resting_age_ns)).collect::<Vec<_>>(),
        ));
        Ok(OrderContinuationEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            valuation_cut_sha256: state.working_transition_cut()?,
            joint_path_law_sha256: fingerprint(&(
                "local-joint-clearance-v4",
                through,
                by_command.iter().collect::<Vec<_>>(),
                &proof.scored_through,
                funding,
                rows,
                &bounds,
                &resting,
                &joint_resting_portfolios,
            ))?,
            operating_end_ns: end,
            valid_until_ns: end.min(proof.valid_until_ns),
            maximum_gross_lots: gross,
            maximum_order_portfolio_lots: capacity as u32,
            scored_order_lots: sizes.keys().filter_map(|&n| u32::try_from(n).ok()).filter(|&n| i64::from(n) <= capacity).collect(),
            clearance_scopes: by_command.into_keys().collect(),
            clearance_branches: branches.into_iter().collect(),
            structural_clearance: false,
            resting_orders: resting,
            joint_resting_portfolios,
            inventory_reference: reference,
            pending_command: bounds.clone(),
            uncovered_command: bounds,
        })
    }
}

/// Whole-path bounds from the action cut through disposal: worst-case
/// inventory, execution, fee, rounding, Funding, margin and Mark-variation
/// envelopes over the given prices and capacity. History, where supplied,
/// must lie inside the proposed support.
struct WholePath {
    end: u64,
    mark: Interval,
    low: i64,
    high: i64,
    terminal: ValueVector,
    funding_span: Interval,
    pre_funding_support: Interval,
    reference: ValueVector,
    residual: ValueVector,
    bounds: ContinuationLotBounds,
}

#[allow(clippy::too_many_arguments)]
fn whole_path_bounds<'a>(
    state: &State, model: &Model, funding: &HorizonFundingEvidence, rows: &[TerminalExitRow],
    now: u64, gross: u32, capacity: i64, maximum_duration: u64, maximum_requests: f64, variation: f64,
    mut prices: impl Iterator<Item = i64>, concurrent_lots: Option<u32>,
    observed: impl Iterator<Item = &'a Clearance>,
) -> Result<WholePath> {
    let contract = &state.config.contract;
    let units = contract.units();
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
        terminal = terminal.hull(&row.clearance_value_envelope(mark)?)?;
    }
    let first = prices.next().ok_or("missing joint price support")?;
    let (low, high) = prices.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p)));
    let max_price = high.checked_mul(units.tick).ok_or("joint price overflow")?;
    let execution_price = per_tick.mul(
        Interval::from_integer(i128::from(low)).hull(Interval::from_integer(i128::from(high))),
    )?;
    let notional = Interval::from_integer(contract.notional(max_price, units.lot)?)
        .div_positive(scale)?
        .mul(Interval::from_integer(i128::from(capacity)))?;
    let fees = contract
        .fee_schedule
        .as_ref()
        .ok_or("joint path lacks fee evidence")?;
    let fee_rate = Interval::from_integer(i128::from(fees.maker_fee_millibp).abs())
        .div_positive(Interval::from_integer(
            mm_core::contracts::FEE_RATE_DENOMINATOR,
        ))?;
    let rounding = Interval::from_integer(i128::from(capacity) * i128::from(units.lot))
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
        .add(Interval::from_integer(i128::from(capacity)).scale(fill_cost)?)?
        .add(notional.mul(fee_rate)?)?
        .add(rounding)?;
    // Forward outcomes must agree with the proposed self-financing support.
    // Check execution separately, so a favorable move on the initial
    // inventory cannot hide a fee, price or side attribution error.
    for path in observed {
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
    // Notional, running risk and resources are nonnegative by definition;
    // outward rounding near zero must not take their enclosures below it.
    let floor = Interval::point(0.0);
    path.maker_notional = path.maker_notional.max(floor);
    path.running_risk = path.running_risk.max(floor);
    for resource in &mut path.resources {
        *resource = resource.max(floor);
    }
    let reference = path.hull(&ValueVector::zero())?;
    let residual = path.sub(&reference)?.hull(&ValueVector::zero())?;
    let bounds = ContinuationLotBounds {
        maximum_concurrent_lots: concurrent_lots,
        remaining_seconds: time,
        per_second: ValueVector::zero(),
        before_end_jumps: ValueVector::zero(),
        disposal: path,
    };
    Ok(WholePath { end, mark, low, high, terminal, funding_span, pre_funding_support, reference, residual, bounds })
}

impl OrderLearning {
    /// Structural clearance at the current touch geometry, without scored
    /// private command paths: Post at the touch on each free side over every
    /// legal quantity within the funded capacity, and Cancel of each working
    /// order. Every outcome in a listed scope is enclosed by the worst-case
    /// whole-path bounds; clearance time is the authorized disposal window
    /// before the next excluded Funding, requests the authorized request rate
    /// over it, and Mark variation the Official Mark QR rate.
    fn structural_evidence(
        state: &State, model: &Model, through: &Watermark, funding: &HorizonFundingEvidence,
        rows: &[TerminalExitRow], mandate: &OperatingAuthorization, mark_variation: Option<f64>,
    ) -> Result<OrderContinuationEvidence> {
        use mm_core::control::model::{CommandGeometry, CommandOperation};
        let now = state.clock_ns;
        let rate = mark_variation.filter(|rate| rate.is_finite() && *rate >= 0.0)
            .ok_or("structural clearance lacks an Official Mark variation rate")?;
        let (lattice, gross) = state.funded_continuation_domain(now, model.support.maximum_inventory_lots)?;
        let contract = &state.config.contract;
        let units = contract.units();
        if units.lot <= 0 || state.ledger.position % units.lot != 0 {
            return Err("structural clearance inventory outside the lot lattice".into());
        }
        let inventory_lots = state.ledger.position / units.lot;
        if !lattice.contains(&inventory_lots) {
            return Err("structural clearance inventory outside the funded lattice".into());
        }
        let touch = state.external_touch()?;
        let end = funding.operating_end_ns;
        let last = state.config.mandate.disposal_cutoff_ns
            .ok_or("structural clearance lacks a disposal cutoff")?
            .min(funding.first_excluded_earliest_ns.saturating_sub(1));
        let maximum_duration = last.checked_sub(end).filter(|duration| *duration > 0)
            .ok_or("structural clearance has no disposal window before the next excluded Funding")?;
        let path_seconds = (last.saturating_sub(now)) as f64 / 1e9;
        let maximum_requests = mandate.request_rate_limit * path_seconds;
        // whole_path_bounds takes the path's accumulated Mark variation
        // (ticks², as the history path sums it), not a rate: integrate the
        // local rate over the whole path to disposal. The local rate is an
        // estimate, not a pathwise bound.
        let variation = rate * path_seconds;
        let capacity = i64::from(gross) - inventory_lots.abs();
        if capacity <= 0 {
            return Err("structural clearance has no funded order capacity".into());
        }
        let depth_at = |side: i8, price: i64| price.checked_mul(units.tick).and_then(|atoms|
            mm_core::control::execution::covered_depth_lots(&state.book, side, atoms, units.lot));
        let working: Vec<CommandQuote> = state.execution.orders.values()
            .filter(|order| order.remaining_lots > 0)
            .map(|order| CommandQuote::from_ticks(order.side, order.price_ticks, order.remaining_lots, &touch))
            .collect::<Result<_>>()?;
        let working_lots = working.iter().try_fold(0i64, |sum, quote| sum.checked_add(quote.remaining_lots))
            .ok_or("working order quantity overflow")?;
        let price_of = |quote: &CommandQuote| if quote.side > 0 {
            touch.bid_ticks.checked_sub(quote.passive_offset_ticks)
        } else {
            touch.ask_ticks.checked_add(quote.passive_offset_ticks)
        };
        let mut scopes = std::collections::BTreeSet::new();
        let mut scored = std::collections::BTreeSet::new();
        let mut prices: Vec<i64> = working.iter().filter_map(price_of).collect();
        let concurrent = CommandQuote::concurrent_order_geometry(working.clone());
        for side in [1i8, -1] {
            if working.iter().any(|quote| quote.side == side) { continue; }
            let price = if side > 0 { touch.bid_ticks } else { touch.ask_ticks };
            if depth_at(side, price).is_none() { continue; }
            let minimum = contract.minimum_post_lots(price.checked_mul(units.tick).ok_or("price overflow")?)?;
            let maximum = (capacity - working_lots).min(model.support.maximum_order_lots);
            for lots in minimum..=maximum {
                let requested = CommandQuote::from_ticks(side, price, lots, &touch)?;
                let portfolio_lots = u32::try_from(lots + working_lots).map_err(|_| "portfolio lots overflow")?;
                scopes.insert(ClearanceScope {
                    portfolio_lots, bid_ticks: touch.bid_ticks, inventory_lots, operation: CommandOperation::Post,
                    geometry: CommandGeometry { spread_ticks: touch.spread_ticks(), previous: None, requested: Some(requested) },
                    concurrent_orders_sha256: concurrent,
                });
                if working.is_empty() { scored.insert(portfolio_lots); }
                prices.push(price);
            }
        }
        for (index, quote) in working.iter().enumerate() {
            let others: Vec<_> = working.iter().enumerate().filter(|(other, _)| *other != index)
                .map(|(_, quote)| *quote).collect();
            let portfolio_lots = u32::try_from(working_lots).map_err(|_| "portfolio lots overflow")?;
            scopes.insert(ClearanceScope {
                portfolio_lots, bid_ticks: touch.bid_ticks, inventory_lots, operation: CommandOperation::Cancel,
                geometry: CommandGeometry { spread_ticks: touch.spread_ticks(), previous: Some(*quote), requested: None },
                concurrent_orders_sha256: CommandQuote::concurrent_order_geometry(others),
            });
        }
        if scopes.is_empty() {
            return Err("no structural clearance scope at the current touch".into());
        }
        let concurrent_lots = u32::try_from(working_lots).ok().filter(|lots| *lots > 0);
        let WholePath { end, reference, bounds, .. } = whole_path_bounds(
            state, model, funding, rows, now, gross, capacity, maximum_duration, maximum_requests,
            variation, prices.into_iter(), concurrent_lots, std::iter::empty(),
        )?;
        let clearance_scopes: Vec<_> = scopes.into_iter().collect();
        Ok(OrderContinuationEvidence {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            valuation_cut_sha256: state.working_transition_cut()?,
            joint_path_law_sha256: fingerprint(&(
                "structural-clearance-v1", through, &clearance_scopes, funding, rows, &bounds,
            ))?,
            operating_end_ns: end,
            valid_until_ns: end,
            maximum_gross_lots: gross,
            maximum_order_portfolio_lots: u32::try_from(capacity).map_err(|_| "capacity overflow")?,
            scored_order_lots: scored.into_iter().collect(),
            clearance_scopes,
            clearance_branches: Vec::new(),
            structural_clearance: true,
            resting_orders: Vec::new(),
            joint_resting_portfolios: Vec::new(),
            inventory_reference: reference,
            pending_command: bounds.clone(),
            uncovered_command: bounds,
        })
    }
}

/// Initial executable obligations only. A partial fill never opens another path.
fn direct_sizes(samples: &[&Clearance], open: Option<&Clearance>, lot: i64, minimum: u64)
    -> Result<BTreeMap<i64, (u64, f64, f64)>> {
    let mut groups = BTreeMap::<i64, Vec<&Clearance>>::new();
    for &p in samples {
        if lot <= 0 || p.gross_order_atoms <= 0 || p.gross_order_atoms % lot != 0 {
            return Err("unknown initial clearance size".into());
        }
        groups.entry(p.gross_order_atoms / lot).or_default().push(p);
    }
    Ok(groups.into_iter().filter_map(|(lots, paths)| {
        if open.is_some_and(|p| p.gross_order_atoms / lot == lots) { return None; }
        Some((lots, clearance_upper(&paths, minimum)?))
    }).collect())
}

/// Marginal one-sided prediction bounds. Censoring has no finite resource
/// bound under this contract. Keep the affected group unknown.
fn clearance_upper(paths: &[&Clearance], minimum: u64) -> Option<(u64, f64, f64)> {
    let (train, score) = paths.split_at(paths.len() / 2);
    let rank = ((score.len() + 1) * 95).div_ceil(100);
    if train.len() < usize::try_from(minimum).ok()?.max(2) || rank > score.len()
        || paths.iter().any(|p| p.censored || p.end_ns < p.started_ns || p.net_execution_18.is_none()
            || p.realized_wealth_change_18.is_none() || !p.mark_variation.is_finite()) { return None; }
    let upper = |get: fn(&Clearance) -> f64| {
        let fitted = train.iter().map(|p| get(p)).sum::<f64>() / train.len() as f64;
        let mut errors: Vec<_> = score.iter().map(|p| (get(p) - fitted).max(0.0)).collect();
        let (_, error, _) = errors.select_nth_unstable_by(rank - 1, f64::total_cmp);
        (fitted + *error).next_up()
    };
    Some((upper(|p| (p.end_ns - p.started_ns) as f64).ceil() as u64,
        upper(|p| p.requests as f64), upper(|p| p.mark_variation)))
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
    // An exchangeable rank prediction has one tail beyond each extreme.
    // Refuse a scope too small to give the training interval 95% coverage.
    if train.len() < 39 { return false; }
    let Some((lower, upper)) = train.iter().try_fold((i128::MAX, i128::MIN), |(low, high), path| {
        path.net_execution_18.map(|net| (low.min(net), high.max(net)))
    }) else { return false; };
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
