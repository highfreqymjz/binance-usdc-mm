//! Stable per-command physical effects and explicit transport across catalogs.
use super::super::parametric::{CatalogCommandAction, CatalogOrderRef};
use super::*;
use std::collections::BTreeSet;

pub(super) fn command_slot(
    law: &JointLaw,
    mode: usize,
    order: &CatalogOrderRef,
) -> Result<Option<usize>> {
    execution_slot(&law.catalog.get(mode).ok_or("command source absent")?.sides, order)
}

fn execution_slot(
    sides: &[(i8, super::super::parametric::SideState)],
    order: &CatalogOrderRef,
) -> Result<Option<usize>> {
    match order {
        CatalogOrderRef::Absent { .. } => Ok(None),
        CatalogOrderRef::Active { side, index } => sides
            .iter()
            .enumerate()
            .filter(|(_, (s, state))| {
                s == side && matches!(state, super::super::parametric::SideState::Order { .. })
            })
            .nth(*index)
            .map(|(i, _)| Some(i))
            .ok_or_else(|| "command target slot absent".into()),
    }
}
fn order_ref(action: &CatalogCommandAction) -> &CatalogOrderRef {
    match action {
        CatalogCommandAction::Post { order, .. }
        | CatalogCommandAction::Cancel { order, .. }
        | CatalogCommandAction::Amend { order, .. }
        | CatalogCommandAction::Reduce { order, .. } => order,
    }
}

impl JointLaw {
    pub(super) fn validate_price_guards(
        &self,
        model: &Model,
        mode: usize,
        guards: &[JointPriceGuard],
    ) -> Result<()> {
        for guard in guards {
            let (command, best_bid_axis, best_ask_axis) = match guard {
                JointPriceGuard::CommandCrossesBook {
                    command,
                    best_bid_axis,
                    best_ask_axis,
                    ..
                } => (command, best_bid_axis, best_ask_axis),
                JointPriceGuard::OrderBehindTouch {
                    price_axis,
                    best_axis,
                    side,
                    lower_ticks,
                    upper_ticks,
                } => {
                    if !matches!(*side, -1 | 1)
                        || price_axis == best_axis
                        || *lower_ticks < 0
                        || upper_ticks.is_some_and(|upper| upper < *lower_ticks)
                        || [*price_axis, *best_axis].iter().any(|axis| {
                            *axis < model.hidden_states.saturating_sub(1)
                                || *axis >= model.dimension
                        })
                    {
                        return Err("invalid physical order-distance guard".into());
                    }
                    continue;
                }
            };
            let descriptor = self
                .catalog
                .get(mode)
                .and_then(|m| m.commands.get(*command))
                .ok_or("price guard command absent")?;
            if !matches!(descriptor.action, CatalogCommandAction::Amend { .. })
                || self.command_price_fields[mode][*command].is_none()
                || *best_bid_axis == *best_ask_axis
                || [*best_bid_axis, *best_ask_axis].iter().any(|axis| {
                    *axis < model.hidden_states.saturating_sub(1) || *axis >= model.dimension
                })
            {
                return Err("invalid physical amend book guard".into());
            }
        }
        Ok(())
    }
    pub fn price_guards_match(
        &self,
        mode: usize,
        coordinates: &[f64],
        guards: &[JointPriceGuard],
    ) -> Result<bool> {
        for guard in guards {
            let (command, best_bid_axis, best_ask_axis, crosses) = match guard {
                JointPriceGuard::CommandCrossesBook {
                    command,
                    best_bid_axis,
                    best_ask_axis,
                    crosses,
                } => (command, best_bid_axis, best_ask_axis, crosses),
                JointPriceGuard::OrderBehindTouch {
                    price_axis,
                    best_axis,
                    side,
                    lower_ticks,
                    upper_ticks,
                } => {
                    let price = *coordinates
                        .get(*price_axis)
                        .ok_or("physical order price absent")?;
                    let best = *coordinates
                        .get(*best_axis)
                        .ok_or("physical best price absent")?;
                    if !price.is_finite() || !best.is_finite() {
                        return Err("physical order distance invalid".into());
                    }
                    // Price coordinates are in ticks. A buy order rests below
                    // its best bid, a sell order above its best ask.
                    let behind = if *side > 0 { best - price } else { price - best };
                    let levels = behind.round().max(0.0);
                    if levels < *lower_ticks as f64
                        || upper_ticks.is_some_and(|upper| levels > upper as f64)
                    {
                        return Ok(false);
                    }
                    continue;
                }
            };
            let descriptor = self
                .catalog
                .get(mode)
                .and_then(|m| m.commands.get(*command))
                .ok_or("price guard command absent")?;
            let CatalogCommandAction::Amend { side, .. } = descriptor.action else {
                return Err("price guard requires amend".into());
            };
            let bid = *coordinates
                .get(*best_bid_axis)
                .ok_or("physical best bid absent")?;
            let ask = *coordinates
                .get(*best_ask_axis)
                .ok_or("physical best ask absent")?;
            if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask <= bid {
                return Err("physical best prices invalid".into());
            }
            let price = self.command_price_fields[mode][*command]
                .as_ref()
                .ok_or("amend frozen price absent")?
                .at(coordinates)?;
            let actual = if side > 0 { price >= ask } else { price <= bid };
            if actual != *crosses {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(super) fn command_intervention(&self, mode: usize, id: &str) -> bool {
        self.intervention_binding(mode, id)
            .is_some_and(|b| b.destination_commands.iter().any(Option::is_none))
    }
    pub(super) fn validate_commands(
        &self,
        model: &Model,
        scope: Option<&std::collections::BTreeSet<usize>>,
    ) -> Result<()> {
        let skip = |mode: usize| scope.is_some_and(|s| !s.contains(&mode));
        if self.order_price_fields.len() != self.catalog.len()
            || self.command_price_fields.len() != self.catalog.len()
        {
            return Err("joint physical price field modes differ".into());
        }
        for (mode, catalog) in self.catalog.iter().enumerate().filter(|(mode, _)| !skip(*mode)) {
            if self.order_price_fields[mode].len() != catalog.sides.len()
                || self.command_price_fields[mode].len() != catalog.commands.len()
            {
                return Err("joint physical price field dimensions differ".into());
            }
            for field in self.order_price_fields[mode]
                .iter()
                .chain(self.command_price_fields[mode].iter().flatten())
            {
                if !field.intercept.is_finite()
                    || field.coefficients.len() != model.dimension
                    || field.coefficients.iter().any(|v| !v.is_finite())
                {
                    return Err("invalid joint physical price field".into());
                }
            }
        }
        let mut seen = BTreeSet::new();
        for activation in (0..self.catalog.len()).filter(|&mode| !skip(mode)).flat_map(|mode| self.activations_of(mode)) {
            self.validate_price_guards(model, activation.mode, &activation.price_guard)?;
            let command = self
                .catalog
                .get(activation.mode)
                .and_then(|m| m.commands.get(activation.command))
                .ok_or("command activation target absent")?;
            if activation.rates_per_theta.iter().any(|rate| *rate > 0.0) {
                if let CatalogCommandAction::Amend { total_lots, .. } = command.action {
                    let slot = command_slot(self, activation.mode, command.action.order())?
                        .ok_or("absent amend cannot become effective as a replacement")?;
                    let super::super::parametric::SideState::Order { filled_lots, .. } =
                        self.catalog[activation.mode].sides[slot].1
                    else {
                        return Err("amend activation source is not an order".into());
                    };
                    if total_lots <= filled_lots || !activation.price_guard.iter().any(|guard| matches!(guard,
                        JointPriceGuard::CommandCrossesBook { command: index, crosses: false, .. } if *index == activation.command)) {
                        return Err("successful amend activation lacks its quantity and post-only guard".into());
                    }
                }
            }
            if !matches!(
                command.status,
                crate::engine::CommandStatus::Attempted | crate::engine::CommandStatus::Unknown
            ) || activation.rates_per_theta.len() != model.hidden_states
                || activation
                    .rates_per_theta
                    .iter()
                    .any(|r| !r.is_finite() || *r < 0.0)
                || !seen.insert((activation.mode, activation.command))
            {
                return Err("invalid command activation law".into());
            }
        }
        for (mode, catalog) in self.catalog.iter().enumerate().filter(|(mode, _)| !skip(*mode)) {
            // A frontier state has no modeled transition, activation included.
            if self.is_frontier(mode) {
                continue;
            }
            for (index, command) in catalog.commands.iter().enumerate() {
                if matches!(
                    command.status,
                    crate::engine::CommandStatus::Attempted | crate::engine::CommandStatus::Unknown
                ) && !seen.contains(&(mode, index))
                {
                    return Err("attempted command lacks physical activation law".into());
                }
            }
        }
        let mut local_keys = BTreeSet::new();
        for binding in &self.local_execution {
            use crate::engine::CommandStatus;
            let command = self
                .catalog
                .get(binding.mode)
                .and_then(|m| m.commands.get(binding.command))
                .ok_or("local execution command absent")?;
            if !matches!(
                (command.status, binding.status),
                (CommandStatus::Waiting, CommandStatus::Prepared)
                    | (CommandStatus::Prepared, CommandStatus::Attempted)
                    | (CommandStatus::Attempted, CommandStatus::Unknown)
                    | (
                        CommandStatus::Waiting | CommandStatus::Prepared,
                        CommandStatus::Abandoned
                    )
            ) || binding.status == CommandStatus::Prepared && !command.after_ack.is_empty()
                || !local_keys.insert((
                    binding.mode,
                    binding.command,
                    format!("{:?}", binding.status),
                ))
            {
                return Err("invalid deterministic local execution transition".into());
            }
            let mut expected =
                super::super::parametric::CatalogTransport::from_mode(&self.catalog[binding.mode]);
            expected.local_phase(binding.command, binding.status)?;
            let destination = self
                .catalog
                .get(binding.reset.mode)
                .ok_or("local execution destination absent")?;
            let reset =
                expected.price_reset(self, binding.mode, binding.reset.mode, model.dimension)?;
            if expected.state.inventory_lots != destination.inventory_lots
                || expected.state.sides != destination.sides
                || expected.state.commands != destination.commands
                || expected.destination_slots != binding.destination_slots
                || expected.destination_commands != binding.destination_commands
                || reset.mode != binding.reset.mode
                || reset.scale != binding.reset.scale
                || reset.shift != binding.reset.shift
                || reset.couplings != binding.reset.couplings
            {
                return Err(
                    "local command binding differs from deterministic catalog transport".into(),
                );
            }
            self.command_transport(
                binding.mode,
                binding.reset.mode,
                &binding.destination_commands,
            )?;
            let target = self
                .catalog
                .get(binding.reset.mode)
                .ok_or("local execution destination absent")?;
            if binding.destination_slots.len() != target.sides.len()
                || binding
                    .destination_slots
                    .iter()
                    .flatten()
                    .any(|i| *i >= self.catalog[binding.mode].sides.len())
                || target.inventory_lots != self.catalog[binding.mode].inventory_lots
            {
                return Err("invalid local execution order transport".into());
            }
        }
        Ok(())
    }
    pub(super) fn command_transport(
        &self,
        source: usize,
        destination: usize,
        map: &[Option<usize>],
    ) -> Result<()> {
        let from = self
            .catalog
            .get(source)
            .ok_or("command transport source absent")?;
        let to = self
            .catalog
            .get(destination)
            .ok_or("command transport destination absent")?;
        let mut used = BTreeSet::new();
        if map.len() != to.commands.len()
            || map
                .iter()
                .flatten()
                .any(|i| *i >= from.commands.len() || !used.insert(*i))
        {
            return Err("invalid joint command transport".into());
        }
        Ok(())
    }
    pub(super) fn validate_effect_guard(
        &self,
        mode: usize,
        guard: &[(usize, CommandEffect)],
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        if guard
            .iter()
            .any(|(i, _)| *i >= self.catalog[mode].commands.len() || !seen.insert(*i))
        {
            return Err("invalid joint command effect guard".into());
        }
        Ok(())
    }
}

impl JointBranch {
    pub(super) fn initialize_intervention_commands(
        &mut self,
        law: &JointLaw,
        source: &JointBranch,
        map: &[Option<usize>],
        action: &str,
        sequence: u64,
        canonical_new_indices: &[usize],
    ) -> Result<()> {
        let mut commands = Vec::new();
        let mut effects = Vec::new();
        let mut ordinal = 0;
        for (index, from) in map.iter().enumerate() {
            if let Some(from) = from {
                commands.push(
                    source
                        .commands
                        .get(*from)
                        .ok_or("intervention command transport absent")?
                        .clone(),
                );
                effects.push(
                    *source
                        .command_effects
                        .get(*from)
                        .ok_or("intervention effect transport absent")?,
                );
                continue;
            }
            let descriptor = &law.catalog[self.state.mode].commands[index].action;
            let canonical_index = *canonical_new_indices
                .get(ordinal)
                .ok_or("common intervention command cardinality differs")?;
            let order = if let Some(slot) =
                command_slot(law, self.state.mode, order_ref(descriptor))?
            {
                self.order_keys
                    .get(slot)
                    .and_then(Clone::clone)
                    .ok_or("new intervention command order binding absent")?
            } else {
                match descriptor {
                    CatalogCommandAction::Post { side, .. }
                    | CatalogCommandAction::Reduce { side, .. } => JointOrderBinding {
                        key: JointOrderIdentity::Planned {
                            action: action.into(),
                            slot: law.catalog[self.state.mode]
                                .sides
                                .len()
                                .checked_add(canonical_index)
                                .ok_or("planned command order index overflow")?,
                            sequence,
                            generation: 0,
                        },
                        side: *side,
                        price_atoms: None,
                    },
                    _ => commands
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(prior_index, c): (usize, &JointCommandBinding)| {
                            (order_ref(&law.catalog[self.state.mode].commands[prior_index].action)
                                == order_ref(descriptor))
                            .then(|| c.result.clone().or_else(|| c.target.clone()))
                            .flatten()
                        })
                        .ok_or("waiting command target has no stable predecessor binding")?,
                }
            };
            let reference_offset =
                if command_slot(law, self.state.mode, order_ref(descriptor))?.is_some() {
                    0
                } else {
                    commands
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(i, c): (usize, &JointCommandBinding)| {
                            if c.result.as_ref() == Some(&order) {
                                Some(match law.catalog[self.state.mode].commands[i].action {
                                    CatalogCommandAction::Amend {
                                        new_generation_offset,
                                        ..
                                    } => new_generation_offset,
                                    _ => 0,
                                })
                            } else if c.target.as_ref() == Some(&order) {
                                Some(match law.catalog[self.state.mode].commands[i].action {
                                    CatalogCommandAction::Cancel {
                                        generation_offset, ..
                                    }
                                    | CatalogCommandAction::Amend {
                                        generation_offset, ..
                                    } => generation_offset,
                                    _ => 0,
                                })
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0)
                };
            let base = i128::from(order_generation(&order.key)) - i128::from(reference_offset);
            let at_generation = |offset: i64| -> Result<JointOrderBinding> {
                let generation = u64::try_from(base + i128::from(offset))
                    .map_err(|_| "planned order generation outside range")?;
                let mut result = order.clone();
                if generation != order_generation(&result.key) {
                    result.price_atoms = None;
                }
                match &mut result.key {
                    JointOrderIdentity::Canonical(key) => key.generation = generation,
                    JointOrderIdentity::Planned {
                        generation: old, ..
                    } => *old = generation,
                }
                Ok(result)
            };
            let (target, result) = match descriptor {
                CatalogCommandAction::Post { .. } | CatalogCommandAction::Reduce { .. } => {
                    (None, Some(order))
                }
                CatalogCommandAction::Cancel {
                    generation_offset, ..
                } => (Some(at_generation(*generation_offset)?), None),
                CatalogCommandAction::Amend {
                    generation_offset,
                    new_generation_offset,
                    ..
                } => {
                    if new_generation_offset <= generation_offset {
                        return Err("amend generation does not advance".into());
                    }
                    let mut result = at_generation(*new_generation_offset)?;
                    result.price_atoms = None;
                    (Some(at_generation(*generation_offset)?), Some(result))
                }
            };
            let canonical_index = *canonical_new_indices
                .get(ordinal)
                .ok_or("common intervention command cardinality differs")?;
            commands.push(JointCommandBinding {
                identity: JointCommandIdentity::Planned {
                    action: action.into(),
                    index: canonical_index,
                    sequence,
                },
                target,
                result,
            });
            effects.push(CommandEffect::NotEffective);
            ordinal += 1;
        }
        if ordinal != canonical_new_indices.len() {
            return Err("common intervention command cardinality differs".into());
        }
        self.commands = commands;
        self.command_effects = effects;
        Ok(())
    }
    pub(super) fn slot_price(&self, law: &JointLaw, slot: usize) -> Result<f64> {
        if let Some(params) = &law.fifo
            && let Some(binding) = self.order_keys.get(slot).and_then(Option::as_ref)
            && let Some(ticks) = params.order_ticks(binding.price_atoms)?
        {
            return Ok(ticks);
        }
        let mut field = law
            .order_price_fields
            .get(self.state.mode)
            .and_then(|row| row.get(slot))
            .ok_or("physical order price field absent")?;
        for (index, command) in self.commands.iter().enumerate() {
            if self.command_effects[index] == CommandEffect::Effective
                && command.result.as_ref().is_some_and(|result| {
                    self.order_keys.get(slot).and_then(Option::as_ref) == Some(result)
                })
            {
                if let Some(price) = law.command_price_fields[self.state.mode]
                    .get(index)
                    .and_then(Option::as_ref)
                {
                    field = price;
                }
            }
        }
        let price = field.at(&self.state.coordinates)?;
        if price <= 0.0 {
            return Err("physical order price outside positive support".into());
        }
        Ok(price)
    }
    fn ordered_prices(&self, law: &JointLaw, side: i8) -> Result<Vec<(usize, f64, u64)>> {
        let (_, commands) = self.orders_and_commands(law)?;
        let mut orders = Vec::new();
        for (slot, binding) in self.order_keys.iter().enumerate() {
            let Some(binding) = binding else { continue };
            if binding.side != side { continue; }
            if let Some(priority) = self.order_priority.get(slot).ok_or("FIFO priority slot absent")? {
                // Reduce IOC has a separate terminal-outcome law and never rests.
                if self.commands.iter().enumerate().any(|(i, command)| {
                    command.result.as_ref() == Some(binding)
                        && matches!(commands[i].action, CatalogCommandAction::Reduce { .. })
                }) {
                    continue;
                }
                orders.push((slot, self.slot_price(law, slot)?, *priority));
            }
        }
        orders.sort_unstable_by(|a, b| {
            let price = if side > 0 { b.1.total_cmp(&a.1) } else { a.1.total_cmp(&b.1) };
            price.then_with(|| a.2.cmp(&b.2))
        });
        Ok(orders)
    }

    fn fifo_order(&self, law: &JointLaw, side: i8) -> Result<Vec<usize>> {
        Ok(self.ordered_prices(law, side)?.into_iter().map(|(slot, _, _)| slot).collect())
    }

    pub(super) fn resting_positions(
        &self, law: &JointLaw, params: &super::super::market::FifoParameters,
        side: i8, theta: usize,
    ) -> Result<Vec<SweepPosition>> {
        use super::super::{market::RestingSweepOrder, parametric::{SideState, physical_quantity}};
        let (sides, _) = self.orders_and_commands(law)?;
        let touch = self.state.coordinates[params.touch_axes[usize::from(side > 0)]];
        let mut orders = Vec::new();
        let mut keys = Vec::new();
        for (slot, price, _) in self.ordered_prices(law, side)? {
            let state = sides.get(slot).ok_or("FIFO order terms absent")?.1;
            let SideState::Order { reduce_only, .. } = state else {
                return Err("FIFO order has no physical quantity".into());
            };
            let effective = self.commands.iter().enumerate().position(|(index, command)| {
                self.command_effects[index] == CommandEffect::Effective
                    && command.result.is_some() && command.result == self.order_keys[slot]
            });
            let (remaining, command) = physical_quantity(state, effective, effective.is_some());
            if remaining == 0 { continue; }
            let distance = (f64::from(side) * (touch - price)).round().clamp(0.0, params.depth_ahead.len() as f64) as usize;
            orders.push(RestingSweepOrder { distance, remaining, reduce_only });
            keys.push((slot, command));
        }
        let positions = params.positions(side, self.inventory_lots(law)?, &orders, theta)?;
        Ok(keys.into_iter().zip(positions).map(|((slot, command), (ahead, remaining))|
            SweepPosition { slot, command, ahead, remaining }
        ).collect())
    }

    /// The FIFO positions an observed public aggregate trade can serve
    /// (final design §4, §5.2). A Binance aggregate trade executes at one
    /// price, so it is served only by this side's orders resting exactly at
    /// that price; orders at any other price take nothing from it. Ahead of
    /// them is that price level's own external queue (the released queue
    /// hypothesis at the order's distance), not the depth of better levels:
    /// better prices were consumed by earlier aggregate messages or are not
    /// part of this one. Own orders at the price share the service in their
    /// time priority.
    pub(super) fn observed_trade_positions(
        &self, law: &JointLaw, params: &super::super::market::FifoParameters,
        side: i8, theta: usize, price_ticks: i64,
    ) -> Result<Vec<SweepPosition>> {
        use super::super::parametric::{SideState, physical_quantity};
        let (sides, _) = self.orders_and_commands(law)?;
        let touch = self.state.coordinates[params.touch_axes[usize::from(side > 0)]];
        let queue = params.queues.get(theta).ok_or("FIFO queue hypothesis absent")?;
        let mut orders = Vec::new();
        let mut keys = Vec::new();
        for (slot, price, _) in self.ordered_prices(law, side)? {
            if price.round() as i64 != price_ticks {
                continue;
            }
            let state = sides.get(slot).ok_or("FIFO order terms absent")?.1;
            let SideState::Order { reduce_only, .. } = state else {
                return Err("FIFO order has no physical quantity".into());
            };
            let effective = self.commands.iter().enumerate().position(|(index, command)| {
                self.command_effects[index] == CommandEffect::Effective
                    && command.result.is_some() && command.result == self.order_keys[slot]
            });
            let (remaining, command) = physical_quantity(state, effective, effective.is_some());
            if remaining == 0 { continue; }
            let distance = (f64::from(side) * (touch - price)).round().clamp(0.0, params.depth_ahead.len() as f64) as usize;
            let external = *queue.get(distance).ok_or("FIFO queue hypothesis absent")?;
            orders.push(Ok((external, remaining, reduce_only)));
            keys.push((slot, command));
        }
        let positions = super::super::market::fifo_positions(side, self.inventory_lots(law)?, orders)?;
        Ok(keys.into_iter().zip(positions).map(|((slot, command), (ahead, remaining))|
            SweepPosition { slot, command, ahead, remaining }
        ).collect())
    }

    fn matches_fifo(&self, law: &JointLaw, guard: &[usize], ordered: &mut [Option<Vec<usize>>; 2]) -> Result<bool> {
        let Some(first) = guard.first() else { return Ok(true) };
        let Some(order) = self.order_keys.get(*first).and_then(Option::as_ref) else { return Ok(false) };
        let index = usize::from(order.side > 0);
        if ordered[index].is_none() {
            ordered[index] = Some(self.fifo_order(law, order.side)?);
        }
        Ok(ordered[index].as_deref() == Some(guard))
    }
    pub(super) fn validate_commands(&self, law: &JointLaw) -> Result<()> {
        let (_, descriptors) = self.orders_and_commands(law)?;
        if self.commands.len() != descriptors.len()
            || self.command_effects.len() != self.commands.len()
            || self.order_priority.len() != self.order_keys.len()
        {
            return Err("joint command or priority dimensions differ".into());
        }
        if self
            .order_priority
            .iter()
            .zip(&self.order_keys)
            .any(|(priority, key)| priority.is_some() && key.is_none())
        {
            return Err("physical priority has no order identity".into());
        }
        let mut priorities = BTreeSet::new();
        for priority in self.order_priority.iter().flatten() {
            if *priority >= self.next_priority || !priorities.insert(*priority) {
                return Err("invalid physical order priority".into());
            }
        }
        let mut identities = BTreeSet::new();
        for (index, command) in self.commands.iter().enumerate() {
            let descriptor = &descriptors[index];
            if self.command_effects[index] == CommandEffect::Effective
                && !matches!(
                    descriptor.status,
                    crate::engine::CommandStatus::Attempted | crate::engine::CommandStatus::Unknown
                )
            {
                return Err("unsent command cannot already be effective".into());
            }
            let valid = match &descriptor.action {
                CatalogCommandAction::Post { side, .. }
                | CatalogCommandAction::Reduce { side, .. } => {
                    command.target.is_none()
                        && command.result.as_ref().is_some_and(|r| r.side == *side)
                }
                CatalogCommandAction::Cancel { side, .. } => {
                    command.result.is_none()
                        && command.target.as_ref().is_some_and(|t| t.side == *side)
                }
                CatalogCommandAction::Amend { side, .. } => command
                    .target
                    .as_ref()
                    .zip(command.result.as_ref())
                    .is_some_and(|(t, r)| t.side == *side && r.side == *side && t.key != r.key),
            };
            if !valid {
                return Err("command binding differs from its typed target/result".into());
            }
            let key = serde_json::to_string(&command.identity).map_err(|e| e.to_string())?;
            if !identities.insert(key) {
                return Err("duplicate joint command identity".into());
            }
        }
        Ok(())
    }
    pub(super) fn effect_matches(&self, guard: &[(usize, CommandEffect)]) -> Result<bool> {
        for (index, effect) in guard {
            if self
                .command_effects
                .get(*index)
                .ok_or("command effect guard outside branch")?
                != effect
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(super) fn activate_command(&mut self, law: &JointLaw, command: usize) -> Result<()> {
        if self.command_effects.get(command) != Some(&CommandEffect::NotEffective) {
            return Err("command activation is not a fresh physical effect".into());
        }
        let (sides, commands) = self.orders_and_commands(law)?;
        let action = &commands.get(command).ok_or("activated command absent")?.action;
        if let Some(slot) = execution_slot(sides, action.order())? {
            match action {
                CatalogCommandAction::Post { .. }
                | CatalogCommandAction::Amend { .. }
                | CatalogCommandAction::Reduce { .. } => {
                    self.order_priority[slot] = Some(self.next_priority);
                    self.next_priority = self
                        .next_priority
                        .checked_add(1)
                        .ok_or("physical order priority overflow")?;
                    self.order_keys[slot] = self.commands[command].result.clone();
                }
                CatalogCommandAction::Cancel { .. } => self.order_priority[slot] = None,
            }
        }
        self.command_effects[command] = CommandEffect::Effective;
        if let (Some(contract), Some(risk)) = (&law.path_risk, &mut self.path_risk) {
            risk.apply_physical_jump(
                contract,
                risk.quantity_atoms,
                crate::risk::PathInterval::point(0.0),
                None,
            )?;
        }
        Ok(())
    }
    pub(super) fn install_command_orders(&mut self, law: &JointLaw) -> Result<()> {
        if let Some(state) = &self.execution {
            return install_orders(&state.sides, &state.commands, &mut self.order_keys, &self.commands);
        }
        install_command_orders(law, self.state.mode, &mut self.order_keys, &self.commands)
    }
    pub(super) fn transport_commands(
        &mut self,
        source: &JointBranch,
        map: &[Option<usize>],
    ) -> Result<()> {
        let mut commands = Vec::with_capacity(map.len());
        let mut effects = Vec::with_capacity(map.len());
        for from in map {
            let index = from.ok_or("new command requires explicit intervention initialization")?;
            commands.push(
                source
                    .commands
                    .get(index)
                    .ok_or("command transport index absent")?
                    .clone(),
            );
            effects.push(
                *source
                    .command_effects
                    .get(index)
                    .ok_or("command effect transport index absent")?,
            );
        }
        self.commands = commands;
        self.command_effects = effects;
        Ok(())
    }
    pub(super) fn transport_priority(
        &mut self,
        source: &JointBranch,
        map: &[Option<usize>],
    ) -> Result<()> {
        self.order_priority = map
            .iter()
            .map(|from| match from {
                None => Ok(None),
                Some(index) => source
                    .order_priority
                    .get(*index)
                    .copied()
                    .ok_or_else(|| "priority transport index absent".into()),
            })
            .collect::<Result<_>>()?;
        self.next_priority = source.next_priority;
        Ok(())
    }
}

pub(super) struct SweepPosition {
    pub(super) slot: usize,
    pub(super) command: Option<usize>,
    pub(super) ahead: i64,
    pub(super) remaining: i64,
}

/// Sparse lookup for point propagation. The branch determines the price/time
/// ordering. Rows of all other orderings are unreachable at this point.
#[derive(Debug, Default)]
pub(super) struct FifoRows {
    universal: Vec<usize>,
    sides: [std::collections::HashMap<Vec<usize>, Vec<usize>>; 2],
}

impl FifoRows {
    fn new(law: &JointLaw, mode: usize, flow: &FlowSpec) -> Self {
        let mut rows = Self::default();
        for (index, mark) in flow.observations.iter().enumerate() {
            let physical = law.physical_event(mode, &flow.id, &mark.label);
            if law.fifo.as_ref().is_some_and(|p| p.flow == flow.id) && physical.is_some_and(|(_, row)| row.sweep.is_some()) { continue; }
            if let Some((_, binding)) = physical
                && let Some(&first) = binding.priority_guard.first()
            {
                let side = law.catalog[mode].sides[first].0;
                rows.sides[usize::from(side > 0)].entry(binding.priority_guard.clone())
                    .or_default().push(index);
            } else {
                rows.universal.push(index);
            }
        }
        rows
    }
}

impl Model {
    pub(super) fn point_mark_indices(&self, law: &JointLaw, branch: &JointBranch, flow: &FlowSpec) -> Result<Vec<usize>> {
        let mode = branch.state.mode;
        if law.cache.validated.get() != Some(&(self as *const Model as usize)) {
            let mut fifo = [None, None];
            let mut indices = Vec::new();
            for (index, mark) in flow.observations.iter().enumerate() {
                if law.fifo.as_ref().is_some_and(|p| p.flow == flow.id) && law.physical_event(mode, &flow.id, &mark.label).is_some_and(|(_, row)| row.sweep.is_some()) { continue; }
                if self.mark_enabled_with_fifo(law, branch, &flow.id, &mark.label, &mut fifo)? {
                    indices.push(index);
                }
            }
            return Ok(indices);
        }

        let groups = {
            let mut cache = law.cache.point_rows.lock().unwrap_or_else(|e| e.into_inner());
            cache.entry((mode, flow.id.clone()))
                .or_insert_with(|| std::sync::Arc::new(FifoRows::new(law, mode, flow))).clone()
        };
        let mut candidates = groups.universal.clone();
        for (side, indexed) in [-1, 1].into_iter().zip(&groups.sides) {
            if !indexed.is_empty() {
                let order = branch.fifo_order(law, side)?;
                if let Some(indices) = indexed.get(&order) {
                    candidates.extend_from_slice(indices);
                }
            }
        }
        candidates.sort_unstable();
        let mut enabled = Vec::with_capacity(candidates.len());
        for index in candidates {
            let label = &flow.observations[index].label;
            let active = match law.physical_event(mode, &flow.id, label) {
                Some((_, row)) => branch.effect_matches(&row.effect_guard)?
                    && law.price_guards_match(mode, &branch.state.coordinates, &row.price_guard)?,
                None => self.joint_mark_enabled(law, branch, &flow.id, label)?,
            };
            if active { enabled.push(index); }
        }
        Ok(enabled)
    }
}

impl Model {
    pub(super) fn joint_mark_enabled(
        &self,
        law: &JointLaw,
        branch: &JointBranch,
        flow: &str,
        label: &str,
    ) -> Result<bool> {
        self.mark_enabled_with_fifo(law, branch, flow, label, &mut [None, None])
    }

    pub(super) fn mark_enabled_with_fifo(&self, law: &JointLaw, branch: &JointBranch,
        flow: &str, label: &str, ordered: &mut [Option<Vec<usize>>; 2]) -> Result<bool> {
        if let Some((_, event)) = law.physical_event(branch.state.mode, flow, label)
        {
            return Ok(branch.effect_matches(&event.effect_guard)?
                && branch.matches_fifo(law, &event.priority_guard, ordered)?
                && law.price_guards_match(
                    branch.state.mode,
                    &branch.state.coordinates,
                    &event.price_guard,
                )?);
        }
        if let Some(event) = law.receipts_of(branch.state.mode).find(|e| e.flow == flow && e.label == label)
        {
            if !branch.effect_matches(&event.effect_guard)? {
                return Ok(false);
            }
            // A physical terminal event owns its receipt. A generic ACK/reject
            // cannot remove that command while its completion remains pending.
            for (index, command) in branch.commands.iter().enumerate() {
                if !event.destination_commands.contains(&Some(index))
                    && branch.pending.iter().any(|pending| {
                        pending.completion.as_ref().is_some_and(|completion| {
                            !completion.queried
                                && (command.target.as_ref() == Some(&completion.order)
                                    || command.result.as_ref() == Some(&completion.order))
                        })
                    })
                {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        Err("joint mark has no command effect contract".into())
    }
}

impl Model {
    /// Apply an authoritative local command phase change without a stochastic
    /// clock, likelihood, physical activation, or wealth increment.
    pub fn joint_local_execution(
        &self,
        law: &JointLaw,
        prior: &JointPosterior,
        identity: &JointCommandIdentity,
        status: crate::engine::CommandStatus,
    ) -> Result<JointPosterior> {
        self.validate_joint(law, prior)?;
        let mut next = prior.clone();
        for branch in &mut next.branches {
            let source = branch.clone();
            let index = source
                .commands
                .iter()
                .position(|c| &c.identity == identity)
                .ok_or("local command absent from physical branch")?;
            let mut transport = source.execution_transport(law)?;
            transport.local_phase(index, status)?;
            let mode = law.transport_destinations(&transport.state).next()
                .ok_or("local command transition outside released support")?;
            let reset = transport.price_reset(law, source.state.mode, mode, self.dimension)?;
            branch.state = reset.apply(&source.state)?;
            branch.transform_covariance(&reset)?;
            branch.execution = Some(std::sync::Arc::new(transport.state));
            branch.transport_commands(&source, &transport.destination_commands)?;
            branch.transport_priority(&source, &transport.destination_slots)?;
            branch.order_keys = transport.destination_slots.iter()
                .map(|from| from.and_then(|i| source.order_keys.get(i).cloned().flatten()))
                .collect();
            branch.install_command_orders(law)?;
            if branch.accrued_wealth != source.accrued_wealth
                || path_risk::quantity(law, branch.state.mode)?
                    != path_risk::quantity(law, source.state.mode)?
            {
                return Err("local command phase changed physical economics".into());
            }
        }
        let index = prior
            .known_commands
            .iter()
            .position(|c| &c.identity == identity)
            .ok_or("local command absent from known state")?;
        let (mode, binding) = law.local_transport(prior.known_mode, index, status)?;
        let reset = binding.price_reset(law, prior.known_mode, mode, self.dimension)?;
        let known = reset.apply(&State {
            mode: prior.known_mode,
            coordinates: prior.known_coordinates.clone(),
        })?;
        next.known_mode = known.mode;
        next.known_coordinates = known.coordinates;
        next.known_commands = binding
            .destination_commands
            .iter()
            .map(|from| {
                prior
                    .known_commands
                    .get(from.ok_or("local phase creates unbound command")?)
                    .cloned()
                    .ok_or_else(|| "local command transport absent".to_string())
            })
            .collect::<Result<_>>()?;
        next.known_order_keys = binding
            .destination_slots
            .iter()
            .map(|from| from.and_then(|i| prior.known_order_keys.get(i).cloned().flatten()))
            .collect();
        install_command_orders(
            law,
            next.known_mode,
            &mut next.known_order_keys,
            &next.known_commands,
        )?;
        self.validate_joint(law, &next)?;
        Ok(next)
    }
}

impl JointBranch {
    pub(super) fn confirm_completion_command(
        &mut self,
        law: &JointLaw,
        contract: &CommandCompletionBinding,
        order: &JointOrderBinding,
    ) -> Result<()> {
        self.confirm_completion_command_with_reset(law, contract, order, false)
    }

    pub(super) fn confirm_completion_command_with_reset(
        &mut self,
        law: &JointLaw,
        contract: &CommandCompletionBinding,
        order: &JointOrderBinding,
        require_exact: bool,
    ) -> Result<()> {
        if contract.source_command.is_none() {
            return Ok(());
        }
        let index = self
            .commands
            .iter()
            .position(|c| {
                match contract.kind {
                    CommandCompletionKind::Reduce => c.result.as_ref(),
                    CommandCompletionKind::AmendCancelled => c.target.as_ref(),
                }
                .is_some_and(|r| r.key == order.key)
            })
            .ok_or("terminal receipt command absent from physical branch")?;
        let valid_action = match contract.kind {
            CommandCompletionKind::Reduce => matches!(
                law.catalog[self.state.mode].commands[index].action,
                CatalogCommandAction::Reduce { .. }
            ),
            CommandCompletionKind::AmendCancelled => matches!(
                law.catalog[self.state.mode].commands[index].action,
                CatalogCommandAction::Amend { .. }
            ),
        };
        if !valid_action || self.command_effects[index] != CommandEffect::Effective {
            return Err("terminal receipt lacks its effective physical command".into());
        }
        let source = self.clone();
        let mut transport = source.execution_transport(law)?;
        transport.confirm(index)?;
        let mode = law.transport_destinations(&transport.state).next()
            .ok_or("physical completion lifecycle leaves released catalog")?;
        let reset =
            transport.price_reset(law, source.state.mode, mode, source.state.coordinates.len())?;
        let state = reset.apply(&source.state)?;
        if require_exact {
            use qvi::cell_enclosure::Interval;
            let point: Vec<_> = source.state.coordinates.iter().copied().map(Interval::point).collect();
            let image = reset.enclose(&point)?;
            if image.coordinates.iter().zip(&state.coordinates)
                .any(|(a, &b)| *a != Interval::point(b))
            {
                return Err("terminal query reset has no exact point image".into());
            }
            if let Some(covariance) = &source.covariance {
                // The random part must be preserved on every output axis.
                for axis in 0..reset.scale.len() {
                    for &input in &covariance.axes {
                        let coupling = reset.couplings.get(axis).map_or(0.0, |r| r[input]);
                        if coupling != 0.0 || axis == input && reset.scale[axis] != 1.0 {
                            return Err("terminal query reset lacks an exact Gaussian covariance image".into());
                        }
                    }
                }
            }
        } else {
            self.transform_covariance(&reset)?;
        }
        self.state = state;
        self.execution = Some(std::sync::Arc::new(transport.state));
        self.transport_commands(&source, &transport.destination_commands)?;
        self.transport_priority(&source, &transport.destination_slots)?;
        self.order_keys = transport
            .destination_slots
            .iter()
            .map(|from| from.and_then(|i| source.order_keys.get(i).cloned().flatten()))
            .collect();
        self.install_command_orders(law)?;
        Ok(())
    }
}

fn same_order_family(a: &JointOrderIdentity, b: &JointOrderIdentity) -> bool {
    match (a, b) {
        (JointOrderIdentity::Canonical(a), JointOrderIdentity::Canonical(b)) => a.id == b.id,
        (
            JointOrderIdentity::Planned {
                action: a,
                slot: i,
                sequence: s,
                ..
            },
            JointOrderIdentity::Planned {
                action: b,
                slot: j,
                sequence: t,
                ..
            },
        ) => a == b && i == j && s == t,
        _ => false,
    }
}
fn order_generation(key: &JointOrderIdentity) -> u64 {
    match key {
        JointOrderIdentity::Canonical(key) => key.generation,
        JointOrderIdentity::Planned { generation, .. } => *generation,
    }
}
fn command_reference_mut(action: &mut CatalogCommandAction) -> &mut CatalogOrderRef {
    match action {
        CatalogCommandAction::Post { order, .. }
        | CatalogCommandAction::Cancel { order, .. }
        | CatalogCommandAction::Amend { order, .. }
        | CatalogCommandAction::Reduce { order, .. } => order,
    }
}
impl JointBranch {
    pub(super) fn apply_common_command_bundle(
        &mut self,
        model: &Model,
        law: &JointLaw,
        known_before: &JointPosterior,
        known_binding: &JointInterventionBinding,
        known_action: &InterventionSpec,
        known_commands: &[JointCommandBinding],
        known_coordinates: &[f64],
        new_indices: &[usize],
    ) -> Result<()> {
        let source = self.clone();
        let (transport, reset) = common_command_transport(
            model,
            law,
            source.state.mode,
            source.execution_transport(law)?,
            &source.order_keys,
            &source.commands,
            known_before,
            known_binding,
            known_action,
            known_commands,
            known_coordinates,
            new_indices,
        )?;
        self.state = reset.apply(&source.state)?;
        self.execution = Some(std::sync::Arc::new(transport.state));
        self.transform_covariance(&reset)?;
        self.transport_priority(&source, &transport.destination_slots)?;
        self.order_keys = transport
            .destination_slots
            .iter()
            .map(|from| from.and_then(|i| source.order_keys.get(i).cloned().flatten()))
            .collect();
        self.commands = source.commands.clone();
        self.command_effects = source.command_effects.clone();
        for index in new_indices {
            self.commands.push(known_commands[*index].clone());
            self.command_effects.push(CommandEffect::NotEffective);
        }
        self.install_command_orders(law)?;
        project_theta(&mut self.state, &self.theta)?;
        self.validate_commands(law)?;
        Ok(())
    }
}

/// Compute the common command bundle's discrete image and affine reset.
/// The image depends on stable identities and catalog state. It is shared by
/// actual branches and the complete execution support, including omitted paths.
#[allow(clippy::too_many_arguments)]
pub(super) fn common_command_transport(
    model: &Model,
    law: &JointLaw,
    source_mode: usize,
    mut transport: super::super::parametric::CatalogTransport,
    source_orders: &[Option<JointOrderBinding>],
    source_commands: &[JointCommandBinding],
    known_before: &JointPosterior,
    known_binding: &JointInterventionBinding,
    known_action: &InterventionSpec,
    known_commands: &[JointCommandBinding],
    known_coordinates: &[f64],
    new_indices: &[usize],
) -> Result<(super::super::parametric::CatalogTransport, Reset)> {
    use super::super::parametric::{CatalogCommand, SideState};
    use crate::engine::CommandStatus;
    let source_catalog = &transport.state;
    if source_catalog.sides.len() != source_orders.len() || source_catalog.commands.len() != source_commands.len() {
        return Err("common command source dimensions differ".into());
    }
    let known_destination = known_action.reset.mode;
    if known_action.wealth.intercept != 0.0
        || known_action.wealth.coefficients.iter().any(|v| *v != 0.0)
        || !known_action.wealth.nonlinear.is_empty()
    {
        return Err("command submission requires zero instantaneous wealth".into());
    }
    let mut price_axes = BTreeSet::new();
    for mode in [known_before.known_mode, known_destination] {
        for field in law.order_price_fields[mode]
            .iter()
            .chain(law.command_price_fields[mode].iter().flatten())
        {
            if field.intercept != 0.0 || !field.nonlinear.is_empty() {
                return Err("common command prices require explicit coordinate fields".into());
            }
            let axes = field
                .coefficients
                .iter()
                .enumerate()
                .filter(|(_, v)| **v != 0.0)
                .collect::<Vec<_>>();
            if axes.len() > 1 || axes.first().is_some_and(|(_, v)| **v != 1.0) {
                return Err("common command price field is not a single coordinate".into());
            }
            if let Some((axis, _)) = axes.first() {
                price_axes.insert(*axis);
            }
        }
    }
    let count = u64::try_from(new_indices.len()).map_err(|_| "command count overflow")?;
    for axis in 0..model.dimension {
        let row = known_action.reset.couplings.get(axis);
        let coupled = row.is_some_and(|row| row.iter().any(|v| *v != 0.0));
        if law.request_headroom_axis == Some(axis) {
            if price_axes.contains(&axis)
                || known_action.reset.scale[axis] != 1.0
                || known_action.reset.shift[axis] != -(count as f64)
                || coupled
            {
                return Err(
                    "common command reset must debit exactly one request unit per command".into(),
                );
            }
        } else if !price_axes.contains(&axis)
            && (known_action.reset.scale[axis] != 1.0
                || known_action.reset.shift[axis] != 0.0
                || coupled)
        {
            return Err("command submission changes an undeclared economic coordinate".into());
        }
    }
    if law.catalog[known_destination].inventory_lots
        != law.catalog[known_before.known_mode].inventory_lots
    {
        return Err("command submission changes known inventory".into());
    }
    if model.modes[known_before.known_mode]
        .resource_rank
        .checked_sub(model.modes[known_destination].resource_rank)
        != Some(count)
    {
        return Err("known command bundle resource consumption differs from its length".into());
    }
    let rank = model.modes[source_mode]
        .resource_rank
        .checked_sub(count)
        .ok_or("physical command bundle exhausts resource rank")?;
    // Each physical branch resolves the same stable identity independently.
    // The stored generation is a signed reference base, not slot rank.
    let mut references: Vec<(JointOrderIdentity, CatalogOrderRef, i128)> = Vec::new();
    for (slot, order) in source_orders.iter().enumerate() {
        let Some(order) = order else { continue };
        if !matches!(source_catalog.sides[slot].1, SideState::Order { .. }) {
            continue;
        }
        let side = source_catalog.sides[slot].0;
        let index = source_catalog.sides[..slot]
            .iter()
            .filter(|(s, state)| *s == side && matches!(state, SideState::Order { .. }))
            .count();
        references.push((
            order.key.clone(),
            CatalogOrderRef::Active { side, index },
            i128::from(order_generation(&order.key)),
        ));
    }
    for (index, command) in source_commands.iter().enumerate() {
        let descriptor = &source_catalog.commands[index].action;
        let order = command
            .target
            .as_ref()
            .or(command.result.as_ref())
            .ok_or("physical command has no order family")?;
        let offset = match descriptor {
            CatalogCommandAction::Cancel {
                generation_offset, ..
            }
            | CatalogCommandAction::Amend {
                generation_offset, ..
            } => *generation_offset,
            _ => 0,
        };
        let base = i128::from(order_generation(&order.key)) - i128::from(offset);
        if let Some((_, _, old_base)) = references
            .iter_mut()
            .find(|(key, _, _)| same_order_family(key, &order.key))
        {
            *old_base = base;
        } else {
            references.push((order.key.clone(), descriptor.order().clone(), base));
        }
    }
    let mut absent = references
        .iter()
        .filter_map(|(_, r, _)| match r {
            CatalogOrderRef::Absent { index } => Some(index + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let mut appended: Vec<CatalogCommand> = Vec::new();
    let mut new_prices = Vec::new();
    for (ordinal, index) in new_indices.iter().enumerate() {
        let mut descriptor = law.catalog[known_destination].commands[*index].clone();
        let binding = known_commands
            .get(*index)
            .ok_or("known new command binding absent")?;
        let order = binding
            .target
            .as_ref()
            .or(binding.result.as_ref())
            .ok_or("new command has no stable order family")?;
        let existing = references
            .iter()
            .find(|(key, _, _)| same_order_family(key, &order.key))
            .cloned();
        let (_, reference, base) = if let Some(existing) = existing {
            existing
        } else {
            let side = descriptor.action.side();
            let reference = if matches!(
                descriptor.action,
                CatalogCommandAction::Post { .. } | CatalogCommandAction::Reduce { .. }
            ) && descriptor.status == CommandStatus::Prepared
            {
                let rank = source_catalog
                    .sides
                    .iter()
                    .filter(|(s, state)| *s == side && matches!(state, SideState::Order { .. }))
                    .count()
                    + appended
                        .iter()
                        .filter(|c| {
                            c.status == CommandStatus::Prepared
                                && c.action.side() == side
                                && matches!(
                                    c.action,
                                    CatalogCommandAction::Post { .. }
                                        | CatalogCommandAction::Reduce { .. }
                                )
                        })
                        .count();
                CatalogOrderRef::Active { side, index: rank }
            } else {
                let index = absent;
                absent = absent.checked_add(1).ok_or("absent order index overflow")?;
                CatalogOrderRef::Absent { index }
            };
            let entry = (
                order.key.clone(),
                reference,
                i128::from(order_generation(&order.key)),
            );
            references.push(entry.clone());
            entry
        };
        *command_reference_mut(&mut descriptor.action) = reference;
        match &mut descriptor.action {
            CatalogCommandAction::Cancel {
                generation_offset, ..
            } => {
                *generation_offset = i64::try_from(
                    i128::from(order_generation(
                        &binding.target.as_ref().ok_or("cancel target absent")?.key,
                    )) - base,
                )
                .map_err(|_| "cancel generation offset overflow")?
            }
            CatalogCommandAction::Amend {
                generation_offset,
                new_generation_offset,
                ..
            } => {
                *generation_offset = i64::try_from(
                    i128::from(order_generation(
                        &binding.target.as_ref().ok_or("amend target absent")?.key,
                    )) - base,
                )
                .map_err(|_| "amend generation offset overflow")?;
                *new_generation_offset = i64::try_from(
                    i128::from(order_generation(
                        &binding.result.as_ref().ok_or("amend result absent")?.key,
                    )) - base,
                )
                .map_err(|_| "amend generation offset overflow")?;
            }
            _ => {}
        }
        let mut dependencies = Vec::new();
        for dependency in &descriptor.after_ack {
            if let Some(old) = known_binding
                .destination_commands
                .get(*dependency)
                .copied()
                .flatten()
            {
                let identity = &known_before
                    .known_commands
                    .get(old)
                    .ok_or("known dependency identity absent")?
                    .identity;
                if let Some(index) = source_commands.iter().position(|c| &c.identity == identity) {
                    dependencies.push(index);
                }
            } else {
                let index = new_indices
                    .iter()
                    .position(|i| i == dependency)
                    .filter(|i| *i < ordinal)
                    .ok_or("new dependency is not a preceding common command")?;
                dependencies.push(source_commands.len() + index);
            }
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        descriptor.after_ack = dependencies;
        appended.push(descriptor);
        let value = law.command_price_fields[known_destination][*index]
            .as_ref()
            .map(|field| field.at(known_coordinates))
            .transpose()?
            .unwrap_or(0.0);
        if !value.is_finite()
            || law.command_price_fields[known_destination][*index].is_some() && value <= 0.0
        {
            return Err("common command price outside positive support".into());
        }
        new_prices.push(Affine {
            intercept: value,
            coefficients: vec![0.0; model.dimension],
            nonlinear: vec![],
        });
    }
    transport.append_commands(&appended)?;
    let destination = {
        let mut modes = law.transport_destinations(&transport.state)
            .filter(|&index| model.modes[index].resource_rank == rank);
        let unique = modes.next().filter(|_| modes.next().is_none());
        unique.ok_or("common command bundle lacks a unique released physical catalog destination")?
    };
    let mut reset = transport.price_reset_with_new(
        law,
        source_mode,
        destination,
        model.dimension,
        &new_prices,
    )?;
    if let Some(axis) = law.request_headroom_axis {
        // This is an observed account resource, not a random variable.
        // Use exactly the known debit in every branch, not the transport's
        // default identity row or a branch-local request count.
        reset.scale[axis] = 0.0;
        reset.shift[axis] = known_coordinates[axis];
        if let Some(row) = reset.couplings.get_mut(axis) {
            row.fill(0.0);
        }
    }
    Ok((transport, reset))
}

/// Install identities only for catalog operations whose concrete map does so.
/// Physical jumps and activation deliberately use their own identity maps.
pub(super) fn install_command_orders(
    law: &JointLaw,
    mode: usize,
    orders: &mut [Option<JointOrderBinding>],
    commands: &[JointCommandBinding],
) -> Result<()> {
    let source = law.catalog.get(mode).ok_or("command source absent")?;
    install_orders(&source.sides, &source.commands, orders, commands)
}

fn install_orders(
    sides: &[(i8, super::super::parametric::SideState)],
    descriptors: &[super::super::parametric::CatalogCommand],
    orders: &mut [Option<JointOrderBinding>],
    commands: &[JointCommandBinding],
) -> Result<()> {
    if descriptors.len() != commands.len() || sides.len() != orders.len() {
        return Err("command order binding dimensions differ".into());
    }
    for (descriptor, command) in descriptors.iter().zip(commands) {
        if let Some(slot) = execution_slot(sides, descriptor.action.order())? {
            if orders[slot].is_none() {
                orders[slot] = command
                    .result
                    .clone()
                    .or_else(|| command.target.clone());
            }
        }
    }
    Ok(())
}
