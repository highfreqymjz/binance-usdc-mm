use super::*;
use crate::control::quote::Eligibility;

impl State {
    pub(super) fn control_inputs_for_model(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        account: &ControlAccountCut,
        checked_memory: Option<Vec<Vec<f64>>>,
    ) -> Result<(ControlInputs<'_>, u64)> {
        let lattice = self.funded_inventory_lattice(account)?;
        self.control_inputs_at_lattice(model, market, now_ns, (account, &lattice), checked_memory)
    }

    pub(super) fn control_inputs_at_lattice(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        (account, lattice): (&ControlAccountCut, &std::ops::RangeInclusive<i64>),
        checked_memory: Option<Vec<Vec<f64>>>,
    ) -> Result<(ControlInputs<'_>, u64)> {
        if let Some(reason) = market.degraded.as_ref().or(self.model_unavailable.as_ref()) {
            return Err(format!("Unknown: market coordinates unavailable: {reason}"));
        }
        if now_ns < self.clock_ns {
            return Err("decision clock regression".into());
        }
        let contract = &self.config.contract;
        let units = contract.units();
        units.validate()?;
        let depth_until = self.current_depth_until_ns(now_ns)
            .ok_or("Unknown: canonical depth outside current coverage or transport freshness")?;
        let (mark, mark_until) = self.live_mark(now_ns)
            .ok_or("Unknown: canonical Mark outside source or receive freshness")?;
        // A background cut and the Trader may have different excitations
        // at the same nanosecond. Read only this cut's immutable memory.
        let memory = match checked_memory {
            Some(h) => h,
            None => Self::decayed_memory(model, market, now_ns)?,
        };
        let inventory_lots = self.ledger.position / units.lot;
        let (low, high) = account.reachable;
        // funded_inventory_lattice proved mandate completeness, positive
        // lot size and alignment. Keep the path back to flat on either side.
        if low > high || lattice.is_empty() {
            return Err("invalid authorized quote-domain inputs".into());
        }
        // Both directional limits use the same private balance. Invert
        // the monotone gross reserve once, without pricing any orders.
        let joint_extra_lots=if let Some((health,margin,price))=account.funded_account.as_ref() {
            let gross=i64::try_from(i128::from(high)-i128::from(low)+i128::from(self.ledger.position).abs())
                .map_err(|_|"joint gross overflow")?;
            let price=(*price).max(self.risk_marks(health)?[1]);
            let unit = contract.notional(price, units.lot)?;
            let (_, leverage) = contract.initial_margin_rate();
            let room = |cash| funded_principal(cash, leverage, &contract.maintenance)
                .map(|value| value / unit);
            let equity = room(margin.equity)?;
            let free = if margin.free_margin < 0 { 0 } else {
                room(margin.free_margin.checked_add(margin.prepaid).ok_or("margin credit overflow")?)?
                    .checked_add(i128::from(margin.held_atoms / units.lot)).ok_or("held capacity overflow")?
            };
            let limit = equity.min(free).min(i128::from(i64::MAX / units.lot)) as i64;
            limit.saturating_sub(gross/units.lot).max(0)
                .min(lattice.end().saturating_sub(high/units.lot).max(0)
                    .saturating_add((low/units.lot).saturating_sub(*lattice.start()).max(0)))
        } else {0};
        let (_, funding_clock, (earliest_funding_ns, _)) =
            self.current_inventory_funding(now_ns)?;
        let funding_review_limit_ns = earliest_funding_ns.min(funding_clock.valid_until_ns.unwrap_or(now_ns));
        let next_command_id = self.next_command_id()?;
        let economic_bbo = self.economic_bbo_at(now_ns)?;
        let scope = self.depth_evidence_at(now_ns, economic_bbo);
        let economic_wealth = account.funded_account.as_ref().map(|_| {
            self.economic_equity_at_account(economic_bbo)
                .and_then(crate::control::reward::positive_wealth)
        }).transpose()?;
        let mut locked = [false;2];
        let mut pending_clock = [None;2];
        let own = self.own_displayed_bounds()?;
        let certain = self.own_displayed_certain()?;
        let (touch, lower) = self.pricing_touch(scope)?;
        let uncertain_touch=lower.as_ref().is_some_and(|other|
            (other.bid_ticks,other.ask_ticks)!=(touch.bid_ticks,touch.ask_ticks));
        if uncertain_touch && !scope.book_matches(){return Err("uncertain external prices require a matched book".into())}
        // Re-anchor pricing to the newer native touch. A historical L2
        // quantity cannot be shifted to a different price or seed a rank.
        let newer = scope.usable() && !scope.book_matches();
        let (displayed_touch, features) = if newer {
            let top = economic_bbo.ok_or("missing native touch")?;
            let displayed = [top.bid_quantity, top.ask_quantity].map(|q| Some(q / units.lot));
            (displayed, Self::ticker_features(model, touch.depth_lots))
        } else {
            let displayed = [0,1].map(|s| crate::control::execution::covered_depth_lots(
                &self.book,if s==0 {1}else{-1},[touch.bid_ticks,touch.ask_ticks][s].checked_mul(units.tick)?,units.lot));
            (displayed, scope.book_matches().then(|| market.features.clone()).flatten())
        };
        let partial = scope.usable() && own != certain
            && (features.is_none() || uncertain_touch || (newer && lower.is_some()));
        let features = if partial {
            let mut z = crate::control::market::identified_features(&self.book,own,certain,&model.market)?;
            if newer {
                for (value, feature) in z.iter_mut().zip(&model.market.features) {
                    if matches!(feature, crate::control::model::MarketFeature::DepthImbalance { levels: 1 }) {
                        *value = if lower.is_some() { 0. } else { touch.imbalance() };
                    }
                }
            }
            Some(z)
        } else { features };
        let mid_bounds = if partial {
            let inner = lower.as_ref().unwrap_or(&touch);
            Some([(touch.bid_ticks as f64 + inner.ask_ticks as f64)*0.5,
                  (inner.bid_ticks as f64 + touch.ask_ticks as f64)*0.5])
        } else { None };
        self.check_touch_support(model, &touch, lower.as_ref())
            .map_err(|_| "market outside the model support")?;
        let external_ladder = (0..model.market.parameters.channels.len()/6).map(|d| {
            [0,1].map(|side| {
                if newer {
                    let exact = lower.as_ref().is_none_or(|other| other.depth_lots[side] == touch.depth_lots[side]);
                    return scope.fresh_post(side,d,touch.depth_lots[side],exact);
                }
                if lower.as_ref().is_some_and(|t| [t.bid_ticks,t.ask_ticks][side]
                    != [touch.bid_ticks,touch.ask_ticks][side]) { return None; }
                let price = if side == 0 { touch.bid_ticks.checked_sub(d as i64)? }
                    else { touch.ask_ticks.checked_add(d as i64)? };
                self.external_level(scope, side, price).ok()
            })
        }).collect();
        let open = self.exit_tier() != ExitTier::Reduce;
        let entry = [0, 1].map(|s| open && self.config.mandate.allows_side(if s == 0 { 1 } else { -1 }));
        let mut market_until = depth_until.min(mark_until);
        if let Some(top) = economic_bbo {
            let ttl = self.config.safety_policy.health_ttl_ms.checked_mul(1_000_000)
                .ok_or("public health TTL overflow")?;
            market_until = market_until.min(top.receive_ns.saturating_add(ttl));
        }
        Ok((ControlInputs {
            funding: QuoteFunding {
                state: self,
                depth: account.depth.clone(),
                obligations: account.obligations.clone(),
                health: account.funded_account.as_ref().map(|(health,_,_)| health.clone()),
            },
            displayed_touch,
            mid_bounds,
            external_ladder,
            calibration: market.calibration.clone(),
            joint_extra_lots,
            memory,features,
            lattice: [*lattice.start(),*lattice.end()],
            next_order_id: self.next_order_id()?,
            entry,
            exit_supported: entry,
            now_ns,
            economic_wealth,
            official_mark: mark,
            inventory_lots,
            spell: if own.is_empty() { self.spell } else { Default::default() },
            directional_age_ns: self.realized.directional_age(now_ns),
            touch,
            economic_bbo,
            depth: scope,
            contract,
            tick_atoms: units.tick,
            orders: self.execution.orders.values().cloned().collect(),
            pending_orders: self.pending_commands().filter_map(|(_, intent)| {
                let (key, side) = match &intent.command.action {
                    Action::Post { key, side, .. } => (key, Some(*side)),
                    Action::Cancel { key } | Action::Amend { key, .. } => (key, self.orders.get(&key.id)
                        .and_then(|order| i8::try_from(order.order.side).ok())),
                    Action::Reduce { .. } => return None,
                };
                if let Some(d) = side {
                    let s=usize::from(d<0);
                    let op=match &intent.command.action {
                        Action::Post{..}=>0, Action::Cancel{..}=>1,
                        Action::Amend{..}=>2, Action::Reduce{..}=>return None,
                    };
                    if locked[s] { return Some(Err("multiple pending commands on one side")); }
                    locked[s]=true;
                    pending_clock[s]=Some((op,now_ns.saturating_sub(intent.created_ns)));
                }
                Some(if matches!(side, Some(-1 | 1)) { Ok(key.id) }
                     else { Err("pending economic command has no Core order side") })
            }).collect::<std::result::Result<Vec<_>, _>>()?,
            locked, pending_clock,
            reduction_outstanding: {
                let mut ids: std::collections::BTreeSet<u64> = self.pending_commands()
                    .filter(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
                    .map(|(id, _)| id).collect();
                ids.extend(self.active_orders().filter(|(_, managed)| managed.reduce_only).map(|(id, _)| *id));
                for &command_id in &ids {
                    let intent = self.commands.get(&command_id)
                        .ok_or("a working reduce-only order has no Core Reduce command")?;
                    let Action::Reduce { .. } = intent.command.action else {
                        return Err("a reduce-only order's command is not a Reduce".into());
                    };
                    // Whole lots or an error, never a truncation.
                    let whole = |atoms: i64| if atoms % units.lot == 0 {
                        Ok(atoms / units.lot)
                    } else {
                        Err("a reduction's filled quantity is not whole lots")
                    };
                    let booked = self.orders.get(&command_id).map_or(0, |managed| managed.order.filled);
                    whole(booked)?;
                    self.unsettled_terminal_ids().contains(&command_id)
                        .then(|| self.terminal_reports.get(&command_id)).flatten()
                        .map(|report| whole(report.filled.checked_sub(booked)
                            .filter(|&qty| qty >= 0).ok_or("terminal reduction below booked fills")?)).transpose()?;
                }
                !ids.is_empty()
            },
            reachable_inventory_lots: [low / units.lot, high / units.lot],
            unallocated: self.unallocated_inventory_lots().map_err(|reason| reason.to_string()),
            cancel_allowed: contract.capabilities.cancel,
            request_headroom: self.pending_command_headroom().min(u32::MAX as usize) as u32,
            request_windows: {
                // The cost of one economic Post, Cancel and Amend in a
                // dimension (an economic cancel is a ws-fapi one); a
                // dimension none of them spends needs no baseline (it
                // constrains no economic command).
                let costs = |dimension: &str| ["place", "ws_cancel", "amend"].map(|kind| self.requests.command_costs.get(kind)
                    .and_then(|costs| costs.get(dimension)).copied().unwrap_or(0));
                self.requests.budget.window_states(|dimension| costs(dimension) != [0; 3])
                    .map(|states| states.into_iter().map(|state| {
                        crate::control::select::RequestWindow { costs: costs(&state.dimension), state }
                    }).collect()).map_err(|reason| reason.to_string())
            },
            earliest_funding_ns,
            funding_review_limit_ns,
            next_command_id,
        }, market_until))
    }
    /// Others' displayed lots at one price of the aligned book, not limited
    /// to the fitted levels. The error is the one evidence that is missing.
    fn external_level(&self, scope: DepthEvidence, side: usize, price_ticks: i64) -> LevelEvidence {
        if !scope.ladder(side) { return Err(Eligibility::DepthUnaligned); }
        let units = self.config.contract.units();
        let sign: i8 = if side == 0 { 1 } else { -1 };
        let price = price_ticks.checked_mul(units.tick).ok_or(Eligibility::OutsideDepth)?;
        let key = (i64::from(sign), price);
        let own = [self.own_displayed_bounds(), self.own_displayed_certain()].map(|index|
            index.ok().map(|x| x.get(&key).copied().unwrap_or(0)));
        let displayed = crate::control::execution::covered_depth_lots(&self.book, sign, price, units.lot);
        external_quantity(displayed, own, units.lot)
    }
    /// Incremental opening-margin ceiling for one signed side. Reducing
    /// orders consume no new capital until their fills cross through flat;
    /// candidate and combined-order legality are checked at their actual prices.
    pub fn occupied_margin_at(&self, price: i64) -> Result<Option<i128>> {
        if self.pending_commands().next().is_some() || !self.position_confirmed
            || self.unallocated_inventory_lots()? != [0, 0]
        {
            return Ok(None);
        }
        let contract = &self.config.contract;
        let position = self.ledger.position;
        let mut working = [None; 2];
        for (_, managed) in self.active_orders() {
            let order = &managed.order;
            if order.pending != Pending::None { return Ok(None); }
            if managed.reduce_only { continue; }
            let side = usize::from(order.side < 0);
            if working[side].is_some() { return Ok(None); }
            working[side] = Some((order.side as i8, order.total - order.filled, managed.price));
        }
        crate::control::reward::economic_margin_atoms(
            contract, position, price, working.into_iter().flatten().map(Ok),
        ).map(Some)
    }
    /// Whether the command spends the authorization's request rate: an
    /// economic Post, Amend or Cancel. A protective Reduce is sent under the
    /// independent protection authority and is not a priced request.
    pub fn is_economic_command(&self, command_id: u64) -> Result<bool> {
        let intent = self.commands.get(&command_id).ok_or("unknown command")?;
        Ok(!matches!(intent.command.action, Action::Reduce { .. }))
    }
    /// Actual order identities at the cut, including pending withdrawals.
    pub fn decision_exposures(
        &self,
        decision: &crate::control::select::Decision,
    ) -> Result<Vec<crate::control::select::OrderExposure>> {
        let CompatibleRelease { model, control, account, memory_h, .. } = self.compatible_release(decision.now_ns)?;
        if control.model_sha256 != decision.model_sha256 {
            return Err("the decision's model is not this cut's".into());
        }
        if control.sha256()? != decision.basis_sha256 {
            return Err("the decision's publication is not this cut's".into());
        }
        let market = self.market.as_deref().ok_or("no market state")?;
        let (inputs, _) = self.control_inputs_for_model(model, market, decision.now_ns, &account, memory_h)?;
        crate::control::select::fill_exposures_of_decision(&inputs,decision)
    }

    /// Resolve the current published action at this cut. Without a current
    /// economic control nothing is quoted.
    ///
    /// `core_cut` is the Core WAL record after which this state was formed
    /// (`Engine::shared_cut`): the decision's Core epoch.
    pub fn decide(
        &self, now_ns: u64, core_cut: crate::control::model::Watermark,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<DecisionRecord> {
        let started = std::time::Instant::now();
        // The one compatible Model+Value release, read once (§6.2).
        let release = self.compatible_release(now_ns)?;
        let model = release.model;
        self.check_model_contract(model)?;
        self.check_model_available()?;
        if !self.model_cuts_verified {
            return Err("Unknown: installed model requires WAL cut verification".into());
        }
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = release.account;
        let execution_signature = self.execution_signature()?;
        let pending_command_headroom = self.pending_command_headroom();
        let economic_observation = self.economic_observation_with_headroom(pending_command_headroom)?;
        if !self.control_cuts_verified {
            return Err("Unknown: installed control requires WAL cut verification".into());
        }
        let (inputs, market_until) = self.control_inputs_for_model(model, market, now_ns, &account, release.memory_h)?;
        let epochs = crate::control::snapshot::EpochTrace::of(
            core_cut.clone(), release.model_install.clone(), release.control.model_sha256.clone(), release.control,
        )?;
        let economic_until_ns = Self::economic_review_deadline(release.control, inputs.funding_review_limit_ns);
        let decision = {
            let control = release.control;
            // The decision holds while its cut applies: until the market
            // facts it read lapse or a calendar node (`deadline`); a new
            // relevant event supersedes it earlier. Certificate, send limit,
            // labels and compute budget all use this.
            let review_ns = market_until.min(economic_until_ns);
            // The legal domain's candidate-independent parts, once per
            // decision (`check_live_plan`).
            let risk = self.plan_risk_cut(now_ns, account.depth, account.funded_account.map(|(health, _, _)| health));
            // The input builder already proved both freshness deadlines.
            // Overlay-dependent support and individual prices remain local.
            let maker = MakerMarket {
                freshness: Ok(()),
                touch: inputs.economic_bbo.map(|t| ([t.bid, t.ask], inputs.depth))
                    .ok_or_else(|| "Unknown: missing current Maker BBO".into()),
                band: inputs.contract.price_band.as_ref().map(|b| b.quote_bounds(inputs.official_mark)),
            };
            let mut overlay = Vec::new();
            crate::control::select::continuous_decision(model,
                &inputs, control, &epochs, review_ns, economic_until_ns, started, check_solver_resources,
                |plan, review_ns, work| {
                    self.check_live_plan(
                        plan, now_ns, review_ns, model, &account.obligations, &risk, &maker, &mut overlay, Some(work),
                    )
                },
            )?
        };
        let review_ns = decision.review_ns;
        let mut plan = Plan::default();
        let mut certificate = None;
        if !matches!(decision.choice,Choice::Unknown(_)) {
            plan = decision.selected_plan(&inputs)?;
        }
        if !plan.commands.is_empty() {
            certificate = Some(DecisionCertificate {
                pricing: MakerPricing::of(&decision),
                model_sha256: decision.model_sha256.clone(),
                basis_sha256: decision.basis_sha256.clone(),
                decision_sha256: crate::joint::controller::fingerprint(&decision)?,
                checked_ns: now_ns,
                expires_ns: review_ns,
                risk_increasing: plan.commands.iter().any(|c| matches!(c.action,Action::Post{..}|Action::Amend{..})),
                core_cut: core_cut.clone(),
            });
        }
        let working_transition_cut = (!plan.commands.is_empty())
            .then(|| self.working_transition_cut_from(&execution_signature, &economic_observation))
            .transpose()?;
        // Start a fresh review while there is still measured time to cancel.
        let mut reevaluate_ns = Self::next_window_reset_ns(&inputs, now_ns)
            .map_or(review_ns, |reset| reset.min(review_ns));
        if let Some(target)=decision.target.as_ref()
            && matches!(decision.choice,Choice::Quote{..}) {
            let cancel=target.fair.timing.iter().find(|t|t.operation==1)
                .ok_or("quote without measured cancellation time")?;
            let expiry=super::maker_cutoff(review_ns,economic_until_ns,cancel.last_ns);
            if expiry<=now_ns && certificate.as_ref().is_some_and(|c|c.risk_increasing) {
                return Err("insufficient review time for measured withdrawal".into());
            }
            // Reprice at the prediction boundary even when the last independently
            // certified resting exposure remains legal beyond this window.
            let forecast_end = now_ns.saturating_add(target.fair.horizon_ns);
            reevaluate_ns = reevaluate_ns.min(expiry.min(forecast_end).max(now_ns.saturating_add(1)));
        }
        Ok(DecisionRecord {
            reevaluate_ns,
            sequence: self.sequence,
            epochs,
            decision,
            plan,
            certificate,
            review_ns,
            execution_signature,
            economic_observation,
            working_transition_cut,
            service_identity_sequence: self.service_identity.as_ref().map(|identity| identity.sequence),
        })
    }
}

type LevelEvidence = std::result::Result<i64, Eligibility>;

// Coverage first. Inside it only our own share can be ambiguous.
fn external_quantity(displayed: Option<i64>, own: [Option<i128>; 2], lot: i64) -> LevelEvidence {
    let displayed = displayed.ok_or(Eligibility::OutsideDepth)?;
    let [Some(most), Some(least)] = own else { return Err(Eligibility::DisplayUncertain) };
    if most != least || most % i128::from(lot) != 0 { return Err(Eligibility::DisplayUncertain); }
    i64::try_from(i128::from(displayed) - most / i128::from(lot)).ok()
        .filter(|v| *v >= 0).ok_or(Eligibility::DisplayUncertain)
}

#[test]
fn an_ambiguous_own_order_is_not_a_depth_gap() {
    let own = |most, least| [Some(most), Some(least)];
    assert_eq!(external_quantity(Some(9), own(4, 4), 2), Ok(7));
    assert_eq!(external_quantity(None, own(0, 0), 2), Err(Eligibility::OutsideDepth));
    assert_eq!(external_quantity(None, own(4, 0), 2), Err(Eligibility::OutsideDepth));
    for own in [own(4, 0), own(3, 3), own(20, 20), [None; 2]] {
        assert_eq!(external_quantity(Some(9), own, 2), Err(Eligibility::DisplayUncertain));
    }
}

impl QuoteFunding<'_> {
    /// Only a fresh side with no possible own display can invert raw volume.
    /// The tree stores atoms, while projected ordinary flow is in lots.
    pub(crate) fn capacity_price(
        &self, scope: DepthEvidence, side: usize, flow: f64,
    ) -> Option<i64> {
        if side > 1 || !scope.ladder(side) || !flow.is_finite() || flow <= 0.
            || flow.ceil() >= i64::MAX as f64
        {
            return None;
        }
        let sign = if side == 0 { 1 } else { -1 };
        if self.state.own_displayed_bounds().ok()?.iter()
            .any(|(&(s, _), &n)| s == sign && n != 0)
        {
            return None;
        }
        let book = &self.state.book;
        let levels = if side == 0 { &book.bids } else { &book.asks };
        let atoms = i128::from(flow.ceil() as i64) * i128::from(book.units.lot);
        let price = levels.price_at_volume(atoms, side == 0)?;
        let covered = book.coverage.as_ref()?;
        if price < covered.bid_floor || price > covered.ask_ceiling
            || book.units.tick <= 0 || price % book.units.tick != 0
        {
            return None;
        }
        Some(price / book.units.tick)
    }


    /// The external queue at an order's own price on this cut's book.
    pub(crate) fn external_lots(&self, scope: DepthEvidence, side: usize, price_ticks: i64) -> LevelEvidence {
        self.state.external_level(scope, side, price_ticks)
    }
}

// Invert ceil(N / leverage) and ceil(N r) - cumulative together.
// This is the gross principal envelope only. Directional sweep liabilities
// remain in the funded lattice and the final plan checks every prefix.
fn funded_principal(cash: i128, leverage: i128, brackets: &[crate::risk::Bracket]) -> Result<i128> {
    if cash < 0 { return Ok(0); }
    let initial = cash.checked_mul(leverage).ok_or("principal capacity overflow")?;
    let mut limit = 0;
    for b in brackets {
        if b.floor != limit || b.cap <= b.floor || b.rate_denominator <= 0
            || b.rate_numerator < 0 || b.cumulative < 0 || leverage <= 0 {
            return Err("invalid principal schedule".into());
        }
        let mut end = initial.min(b.cap - 1);
        if b.rate_numerator > 0 {
            let budget = cash.checked_add(b.cumulative)
                .and_then(|x| x.checked_mul(b.rate_denominator)).ok_or("maintenance capacity overflow")?;
            end = end.min(budget / b.rate_numerator);
        }
        if end < b.cap - 1 || initial < b.cap {
            return Ok(end.max(b.floor.saturating_sub(1)).max(0));
        }
        limit = b.cap;
    }
    if limit == 0 { return Err("missing principal schedule".into()); }
    Ok(limit - 1)
}

#[test]
fn direct_principal_matches_rounded_tier_boundaries() {
    use crate::risk::{Bracket, maintenance};
    let tiers = [
        Bracket { floor:0, cap:100, rate_numerator:1, rate_denominator:10, cumulative:0 },
        Bracket { floor:100, cap:300, rate_numerator:3, rate_denominator:10, cumulative:20 },
    ];
    for leverage in [2,5,10,20] {
        for cash in 0..=150 {
            let n = funded_principal(cash, leverage, &tiers).unwrap();
            let funded = |v| v <= cash * leverage && maintenance(v,&tiers).is_ok_and(|m| m<=cash);
            assert!(funded(n) && !funded(n+1));
        }
    }
}
