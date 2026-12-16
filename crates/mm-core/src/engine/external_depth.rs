use super::*;

impl State {
    /// Ordinary decisions require snapshot coverage and a gap-free native
    /// depth source. A connected socket alone does not prove either.
    pub fn has_current_depth_coverage(&self) -> bool {
        self.book.invalid.is_none()
            && self.book.coverage.is_some()
            && self.public_sources.get(crate::input::PublicStream::DepthDelta.source())
                .is_some_and(|cursor| !cursor.identified_gap())
    }

    pub(super) fn matching_sides(&self, ticker: &crate::facts::Ticker) -> [bool; 2] {
        [
            self.book.bids.last_key_value() == Some((&ticker.bid, &ticker.bid_quantity)),
            self.book.asks.first_key_value() == Some((&ticker.ask, &ticker.ask_quantity)),
        ]
    }

    /// Exclusive depth deadline from the connection carrying the book.
    pub fn current_depth_until_ns(&self, now_ns: u64) -> Option<u64> {
        if !self.has_current_depth_coverage() { return None; }
        self.depth_transport_until_ns(now_ns)
    }

    pub(super) fn depth_transport_until_ns(&self, now_ns: u64) -> Option<u64> {
        if self.book.receive_ns > now_ns { return None; }
        let health = &self.system_health.as_ref()?.book;
        if !health.is_healthy(now_ns) || health.last_receive_ns.is_none_or(|at| at > now_ns) {
            return None;
        }
        health.valid_until_ns
    }

    /// The external touch of the canonical book at the latest official mark,
    /// with every own order that may show removed (the upper bound of
    /// `OwnDisplayedIndex`).
    pub fn external_touch(&self) -> Result<Touch> {
        let own = self.own_displayed_index()?;
        self.project_touch::<OwnDisplay>(&own.totals, &own.orders, &[])
    }

    /// Replace only orders affected by this candidate. The upper projection
    /// includes every executable price. The lower projection allows None
    /// for unconfirmed posts, cancels and price-changing amendments.
    fn project_touch<T: Copy + Into<Option<OwnDisplay>>>(
        &self, totals: &BTreeMap<(i64, i64), i128>,
        orders: &imbl::OrdMap<u64, OwnDisplay>, overlay: &[(u64, T)],
    ) -> Result<Touch> {
        let units = self.config.contract.units();
        let mark = self.official_mark.as_ref().ok_or("official mark evidence missing")?;
        Touch::of_book_with(&self.book, |side, price| {
            let at = |display: OwnDisplay| {
                if display.side == side && display.prices.iter().any(|p| p == price) {
                    display.size
                } else {
                    0
                }
            };
            let mut own = totals.get(&(side, price)).copied().unwrap_or(0);
            for &(id, next) in overlay {
                own -= orders.get(&id).copied().map_or(0, at);
                own += next.into().map_or(0, at);
            }
            own
        }, mark, units.tick, units.lot)
    }

    /// A prepared overlay can separate the bounds even on an empty book
    /// of own orders. Only share the touch for identical displayed totals.
    pub(super) fn external_touch_bounds(
        &self, overlay: &[(u64, OwnDisplay)], certain: &[(u64, Option<OwnDisplay>)],
    ) -> Result<(Touch, Option<Touch>)> {
        let index = self.own_displayed_index()?;
        let upper = self.project_touch(&index.totals, &index.orders, overlay)?;
        if overlay.is_empty() && certain.is_empty() && index.totals == index.certain {
            return Ok((upper, None));
        }
        let lower = self.project_touch(&index.certain, &index.certain_orders, certain)?;
        Ok((upper, Some(lower)))
    }

    pub(super) fn cut_features(
        &self, model: &Model, market: &MarketState,
        economic_bbo: Option<&crate::facts::Ticker>, scope: DepthEvidence,
    ) -> Result<Option<Vec<f64>>> {
        // Each feature runs on its own observation clock. A multi-level
        // imbalance stays at its measured L2 cut. It cannot supply any
        // current rank, executable size or exit coverage.
        let features = if scope.book_matches() {
            market.features.clone()
        } else {
            let own = self.own_displayed_index()?;
            model.market.features.iter().enumerate().map(|(i, feature)| match feature {
                crate::control::model::MarketFeature::Intercept => Some(1.0),
                crate::control::model::MarketFeature::DepthImbalance { levels: 1 } => {
                    let ticker = economic_bbo?;
                    let external = |side, price, quantity: i64| {
                        let key = (side, price);
                        let upper = own.totals.get(&key).copied().unwrap_or(0);
                        let lower = own.certain.get(&key).copied().unwrap_or(0);
                        let lots = i128::from(quantity) - upper;
                        (upper == lower && lots > 0).then_some(lots)
                    };
                    let bid = external(1, ticker.bid, ticker.bid_quantity)?;
                    let ask = external(-1, ticker.ask, ticker.ask_quantity)?;
                    Some((bid - ask) as f64 / (bid + ask) as f64)
                }
                crate::control::model::MarketFeature::DepthImbalance { levels }
                    if *levels > 1 && scope.usable() => market.features.as_ref()?.get(i).copied(),
                _ => None,
            }).collect::<Option<Vec<_>>>()
        };
        Ok(features)
    }
}
