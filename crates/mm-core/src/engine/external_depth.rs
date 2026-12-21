use super::*;

impl State {
    /// Ordinary decisions require snapshot coverage and a gap-free native
    /// depth source. A connected socket alone does not prove either.
    pub fn has_current_depth_coverage(&self) -> bool {
        self.current_coverage().is_some()
    }

    pub(super) fn current_coverage(&self) -> Option<&crate::facts::Coverage> {
        self.book.coverage.as_ref().filter(|_| self.book.invalid.is_none()
            && self.public_sources.get(crate::input::PublicStream::DepthDelta.source())
                .is_some_and(|cursor| !cursor.identified_gap()))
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
        let units = self.config.contract.units();
        Touch::of_book(&self.book, &own.totals,
            self.official_mark.as_ref().ok_or("official mark evidence missing")?,
            units.tick, units.lot)
    }

    /// Only possible venue displays belong in the external book.
    /// The funding and self-cross gates keep their separate plan overlay.
    pub(super) fn external_touch_bounds(&self) -> Result<(Touch, Option<Touch>)> {
        let index = self.own_displayed_index()?;
        let upper = self.external_touch()?;
        if index.totals == index.certain { return Ok((upper, None)); }
        let units = self.config.contract.units();
        let lower = Touch::of_book(&self.book, &index.certain,
            self.official_mark.as_ref().ok_or("official mark evidence missing")?,
            units.tick, units.lot)?;
        Ok((upper, Some(lower)))
    }

    pub(super) fn pricing_touch(&self, scope: DepthEvidence) -> Result<(Touch, Option<Touch>)> {
        if !scope.usable() || scope.book_matches() { return self.external_touch_bounds(); }
        let top = self.last_ticker.as_ref().ok_or("missing native touch")?;
        let [least,most] = self.ticker_lot_bounds(top)?.ok_or("unidentified external ticker price")?;
        let mark = self.official_mark.as_ref().ok_or("official mark evidence missing")?;
        let touch = |lots| Touch::from_top(top.bid, top.ask, lots, mark, self.config.contract.units().tick);
        Ok((touch(least)?, (least != most).then(|| touch(most)).transpose()?))
    }

    /// Native L1 can replace a stale price and size, never a FIFO rank.
    fn ticker_lot_bounds(&self, t: &crate::facts::Ticker) -> Result<Option<[[i64; 2];2]>> {
        let own = self.own_displayed_index()?;
        let lot = i128::from(self.config.contract.units().lot);
        if lot <= 0 { return Err("invalid lot".into()); }
        let mut pair = [[0;2];2];
        for (s, (side, price, qty)) in [(1,t.bid,t.bid_quantity), (-1,t.ask,t.ask_quantity)]
            .into_iter().enumerate()
        {
            let key = (side, price);
            let upper = own.totals.get(&key).copied().unwrap_or(0);
            let lower = own.certain.get(&key).copied().unwrap_or(0);
            if lower < 0 || upper < lower || upper > i128::from(qty) { return Ok(None); }
            for (bound, removed) in pair.iter_mut().zip([upper,lower]) {
                let depth = i128::from(qty) - removed;
                if removed % lot != 0 || depth % lot != 0 || depth < lot { return Ok(None); }
                bound[s] = i64::try_from(depth / lot).map_err(|_| "ticker size overflow")?;
            }
        }
        Ok(Some(pair))
    }

    /// Public training requires no installed model. The latest identified
    /// update owns the touch; a leading ticker never supplies ladder ranks.
    pub fn observed_touch(&self, now: u64) -> Result<Touch> {
        self.current_depth_until_ns(now).ok_or("external depth expired")?;
        let top = self.public_sources.get(crate::input::PublicStream::BookTicker.source());
        let (touch, other) = if top.and_then(|t| t.native_sequence).is_some_and(|id| id >= self.book.sequence) {
            let scope = self.depth_evidence(now);
            if !scope.usable() { return Err(scope.reason().into()); }
            self.pricing_touch(scope)?
        } else {
            self.external_touch_bounds()?
        };
        if other.is_some_and(|t| (t.bid_ticks,t.ask_ticks,t.depth_lots) !=
            (touch.bid_ticks,touch.ask_ticks,touch.depth_lots)) {
            return Err("ambiguous external touch".into());
        }
        Ok(touch)
    }

    pub fn observed_features(&self, now: u64) -> Result<Vec<f64>> {
        Ok(self.observed_touch(now)?.public_features())
    }

    pub(super) fn cut_features<'a>(
        &self, model: &Model, market: &'a MarketState,
        economic_bbo: Option<&crate::facts::Ticker>, scope: DepthEvidence,
    ) -> Result<Option<std::borrow::Cow<'a, [f64]>>> {
        if scope.book_matches() {
            return Ok(market.features.as_deref().map(std::borrow::Cow::Borrowed));
        }
        if !scope.usable() { return Ok(None); }
        let Some(t) = economic_bbo else { return Ok(None) };
        let Some([pair,other]) = self.ticker_lot_bounds(t)? else { return Ok(None) };
        if pair != other { return Ok(None); }
        Ok(Self::ticker_features(model, pair).map(std::borrow::Cow::Owned))
    }

    pub(super) fn ticker_features(
        model: &Model, pair: [i64; 2],
    ) -> Option<Vec<f64>> {
        use crate::control::model::MarketFeature;
        match model.market.features.as_slice() {
            [MarketFeature::Intercept, MarketFeature::DepthImbalance { levels: 1 }] =>
                Some(vec![1.,Touch::imbalance_of(pair)]),
            _ => None,
        }
    }
}
