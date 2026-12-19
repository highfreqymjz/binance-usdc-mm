use super::*;

impl State {
    /// Upper bound on our visible size at each price. An unresolved amend
    /// can be visible at either price until the exchange confirms its effect.
    pub fn own_displayed_bounds(&self) -> Result<&BTreeMap<(i64, i64), i128>> {
        Ok(self.own_displayed_index()?.totals.as_ref())
    }

    /// Lower bound on our visible size at each price: what certainly shows
    /// on the venue's book (`OwnDisplayedIndex`). Where it differs from
    /// `own_displayed_bounds` the level is ambiguous: an observation of it
    /// cannot tell own from external quantity and is censored.
    pub fn own_displayed_certain(&self) -> Result<&BTreeMap<(i64, i64), i128>> {
        Ok(self.own_displayed_index()?.certain.as_ref())
    }

    /// Whether the public level (side, price atoms) mixes own and external
    /// quantity ambiguously (the two bounds differ there).
    pub fn own_display_ambiguous(&self, side: i64, price: i64) -> Result<bool> {
        let index = self.own_displayed_index()?;
        Ok(index.totals.get(&(side, price)) != index.certain.get(&(side, price)))
    }

    pub(super) fn own_displayed_index(&self) -> Result<&OwnDisplayedIndex> {
        self.own_displayed
            .get_or_init(|| {
                let mut index = OwnDisplayedIndex::default();
                for (&id, managed) in self.active_orders() {
                    let (upper, lower) = self.display_bounds_for_order(id, managed)?;
                    index.replace(id, upper, lower)?;
                }
                Ok(index)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The obligation an own order holds: its remaining bound at its price
    /// and, while an amendment is unresolved, also at the amendment's new
    /// and previous prices (`amend`, atoms). None when nothing of it can
    /// execute. The one rule of the Core's index and of a prepared plan's
    /// orders (`check_live_plan`).
    pub(super) fn display_of(managed: &ManagedOrder, amend: Option<(i64, i64)>) -> Result<Option<OwnDisplay>> {
        let order = &managed.order;
        let size = i128::from(order.remaining_bound());
        if order.terminal || size == 0 {
            return Ok(None);
        }
        let mut prices = OwnPrices::one(managed.price);
        if let Some((new, previous)) = amend {
            prices.insert(new)?;
            prices.insert(previous)?;
        }
        Ok(Some(OwnDisplay { side: order.side, prices, size }))
    }

    pub(super) fn own_displayed_contribution(&self, id: u64, managed: &ManagedOrder) -> Result<Option<OwnDisplay>> {
        let order = &managed.order;
        if order.remaining_bound() == 0 {
            return Ok(None);
        }
        let amend = self.pending_amend_prices(id, managed)?.map(|(_, new, old)| (new, old));
        Self::display_of(managed, amend)
    }

    /// What of an own order certainly shows on the venue's book (the lower
    /// bound of `OwnDisplayedIndex`), with its unresolved amendment `amend`
    /// (new price, previous price; atoms):
    /// - confirmed, no command pending: in full at its price;
    /// - an amendment pending that changes the price: nothing (the venue may
    ///   already have moved it, the old price no longer holding it);
    /// - one that keeps the price: min(total, new total) − filled there;
    /// - a placement unconfirmed or a cancel pending: nothing.
    pub(super) fn certain_display(managed: &ManagedOrder, amend: Option<(i64, i64)>) -> Result<Option<OwnDisplay>> {
        let order = &managed.order;
        if order.terminal {
            return Ok(None);
        }
        match order.pending {
            Pending::None => Self::display_of(managed, None),
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total } => {
                let (new, previous) = amend.ok_or("unresolved amend lacks price evidence")?;
                if new != previous {
                    return Ok(None);
                }
                let size = i128::from(order.total.min(new_total).checked_sub(order.filled).ok_or("own remaining quantity overflow")?);
                Ok((size > 0).then_some(OwnDisplay { side: order.side, prices: OwnPrices::one(previous), size }))
            }
            Pending::Place | Pending::UnknownPlace | Pending::Cancel | Pending::UnknownCancel => Ok(None),
        }
    }

    fn before_attempt(managed: &ManagedOrder, previous_price: Option<i64>) -> Result<Option<OwnDisplay>> {
        let mut prior = managed.clone();
        prior.order.reject_command()?;
        if matches!(managed.order.pending, Pending::Amend { .. }) {
            prior.price = previous_price.ok_or("reserved amend lacks prior price")?;
        }
        Self::display_of(&prior, None)
    }

    /// Visibility changes at durable Attempt. Until then a reservation
    /// affects execution_obligations only. Project the last venue generation
    /// using the same inverse as an unsent withdrawal, retaining actual fills.
    pub(super) fn display_bounds_for_order(
        &self,
        id: u64,
        managed: &ManagedOrder,
    ) -> Result<(Option<OwnDisplay>, Option<OwnDisplay>)> {
        if managed.order.terminal {
            return Ok((None, None));
        }
        if !matches!(managed.order.pending, Pending::None)
            && let Some((_, local)) = self.pending_commands_for_order(id).find(|(_, intent)| {
                matches!(intent.status, CommandStatus::Prepared | CommandStatus::Waiting)
                    && intent.attempted_ns.is_none() && intent.sent_ns.is_none()
                    && match (&managed.order.pending, &intent.command.action) {
                        (Pending::Place, Action::Post { key, .. })
                        | (Pending::Cancel, Action::Cancel { key })
                        | (Pending::Amend { .. }, Action::Amend { key, .. }) =>
                            key.generation == managed.generation,
                        (Pending::Place, Action::Reduce { .. }) => managed.reduce_only,
                        _ => false,
                    }
            })
        {
            let visible = Self::before_attempt(managed, local.previous_price)?;
            return Ok((visible, visible));
        }
        let amend = self.pending_amend_prices(id, managed)?.map(|(_, new, old)| (new, old));
        let upper = Self::display_of(managed, amend)?;
        let lower = if matches!(managed.order.pending, Pending::None) {
            upper
        } else {
            Self::certain_display(managed, amend)?
        };
        Ok((upper, lower))
    }

    /// Pending replacement generation, new price and previous confirmed
    /// price in atoms. No reservation is interpreted as a venue update.
    pub(super) fn pending_amend_prices(&self, id: u64, managed: &ManagedOrder) -> Result<Option<(u64, i64, i64)>> {
        let mut amend = None;
        if matches!(managed.order.pending, Pending::Amend { .. } | Pending::UnknownAmend { .. }) {
            let (_, intent) = self
                .pending_commands_for_order(id)
                .find(|(_, intent)| {
                    matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown
                    ) && intent.previous_price.is_some()
                      && matches!(&intent.command.action, Action::Amend { key, .. }
                        if key.id == id && key.generation == managed.generation)
                })
                .ok_or("unresolved amend lacks price evidence")?;
            if let Action::Amend { new_generation, price, .. } = &intent.command.action {
                amend = Some((
                    *new_generation,
                    price
                        .checked_mul(self.config.contract.units().tick)
                        .ok_or("amend price overflow")?,
                    intent.previous_price.ok_or("unresolved amend lacks previous price")?,
                ));
            }
        }
        Ok(amend)
    }
}

#[test]
fn local_reservation_preserves_venue_generation_and_fill_balance() {
    let mut managed = ManagedOrder {
        order: Order::new(1, 20).unwrap(), price: 100, generation: 0, reduce_only: false,
    };
    assert!(State::before_attempt(&managed, None).unwrap().is_none());
    assert_eq!(managed.order.remaining_bound(), 20);
    managed.order.pending = Pending::None;
    managed.order.filled = 7;
    managed.order.begin(Pending::Cancel).unwrap();
    let cancel = State::before_attempt(&managed, None).unwrap().unwrap();
    assert_eq!(cancel.size, 13);
    managed.order.reject_command().unwrap();
    managed.order.begin(Pending::Amend { new_total: 30 }).unwrap();
    managed.price = 105;
    let amend = State::before_attempt(&managed, Some(100)).unwrap().unwrap();
    assert_eq!(amend.size, 13);
    assert_eq!(amend.prices.iter().collect::<Vec<_>>(), vec![100]);
    assert_eq!(managed.order.remaining_bound(), 23);
}
