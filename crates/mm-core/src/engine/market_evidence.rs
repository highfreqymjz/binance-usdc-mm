//! Exchange update IDs order the book feeds. Aggregate trades have a
//! different ID space and invalidate only the side they could have served.
use super::State;
use crate::control::execution::PostAnchor;
use crate::input::PublicStream;

#[derive(Clone, Copy, Debug)]
pub struct DepthEvidence {
    reason: &'static str,
    coverage: Option<[i64; 2]>,
    book_matches: bool,
    touch: [bool; 2],
    pending: [bool; 2],
    sweep_touch: [bool; 2],
    // Strictly newer observation at the exact prospective Post price. Usable
    // only to seed a fresh Post, never as an incumbent FIFO rank.
    post_anchor: [Option<PostAnchor>;2],
}

impl DepthEvidence {
    pub fn reason(self) -> &'static str { self.reason }
    pub fn usable(self) -> bool { self.coverage.is_some() }
    pub fn book_matches(self) -> bool { self.book_matches }
    pub fn touch(self) -> [bool; 2] { self.touch }
    pub fn ladder(self, s: usize) -> bool { self.book_matches && self.pending.get(s) == Some(&false) }
    pub(crate) fn sweep_touch(self, s: usize) -> bool { self.sweep_touch[s] }
    // A native ticker carries one price per side. No extrapolation to
    // deeper levels or to orders whose original generation is live.
    pub(crate) fn fresh_post(self, side:usize, distance:usize, lots:i64, exact:bool)->Option<i64>{
        (side<2 && self.usable() && distance==0 && exact && lots>0 &&
            self.sweep_touch[side]).then_some(lots)
    }
    pub(crate) fn post_anchor(self, s: usize) -> Option<PostAnchor> { self.post_anchor[s] }
    pub fn full(self) -> bool { self.book_matches && self.pending == [false; 2] }
    pub fn class(self) -> usize {
        if !self.usable() { return 0; }
        1 + usize::from(!self.book_matches) + 2 * usize::from(self.pending != [false; 2])
    }
    /// Price support, not rank evidence. A native BBO newer than L2
    /// establishes a passive boundary even when this level changed. Never
    /// use that fact to fill missing ladder quantities or infer priority.
    pub(crate) fn permits(self, side: usize, price: i64, top: [i64; 2]) -> bool {
        let Some([floor, ceiling]) = self.coverage else { return false };
        side < 2 && self.sweep_touch[side] && price > 0
            && (floor..=ceiling).contains(&price) && top[0] > 0 && top[1] > top[0]
            && if side == 0 { price < top[1] } else { price > top[0] }
    }

    fn resolve(
        (depth_id, depth_ms): (u64, u64), (id, top_ms): (u64, u64),
        service: [Option<u64>; 2], same: [bool; 2], coverage: [i64; 2],
    ) -> Result<Self, &'static str> {
        let ahead = id > depth_id;
        if ahead && top_ms < depth_ms { return Err("Unknown: depth ticker time regression"); }
        if !ahead && top_ms > depth_ms { return Err("Unknown: depth behind ticker time"); }
        if !ahead && same != [true; 2] { return Err("Unknown: depth touch mismatch"); }
        let pending = service.map(|ms| ms.is_some_and(|ms| ms > depth_ms));
        let touch = std::array::from_fn(|s| same[s] && !pending[s]);
        let reason = match (ahead, pending != [false; 2]) {
            (false, false) => "aligned",
            (true, false) => "Unknown: depth behind ticker sequence",
            (false, true) => "Unknown: depth behind print",
            (true, true) => "Unknown: depth behind ticker and print",
        };
        // A newer native price and size identify a single liquidation level.
        // They never establish the historical rank or levels behind that price.
        let sweep_touch = std::array::from_fn(|s| touch[s]
            || (ahead && service[s].is_none_or(|ms| ms < top_ms)));
        Ok(Self { reason, coverage: Some(coverage), book_matches: !ahead, touch, pending, sweep_touch, post_anchor: [None;2] })
    }
}

impl State {
    pub fn depth_evidence(&self, now: u64) -> DepthEvidence {
        self.depth_evidence_at(now, self.economic_bbo_at(now).ok().flatten())
    }

    pub(super) fn depth_evidence_at(&self, now: u64, ticker: Option<&crate::facts::Ticker>) -> DepthEvidence {
        self.checked_depth_evidence(now, ticker).unwrap_or_else(|reason| DepthEvidence {
            reason, coverage: None, book_matches: false, touch: [false; 2], pending: [false; 2], sweep_touch: [false; 2], post_anchor: [None;2],
        })
    }

    fn checked_depth_evidence(&self, now: u64, ticker: Option<&crate::facts::Ticker>) -> Result<DepthEvidence, &'static str> {
        let depth = self.public_sources.get(PublicStream::DepthDelta.source())
            .ok_or("Unknown: depth source absent")?;
        let top = self.public_sources.get(PublicStream::BookTicker.source())
            .ok_or("Unknown: depth ticker source absent")?;
        let depth_ms = depth.last.as_ref().and_then(|o| o.transaction_ms)
            .ok_or("Unknown: depth transaction time absent")?;
        let top_ms = top.last.as_ref().and_then(|o| o.transaction_ms)
            .ok_or("Unknown: depth ticker time absent")?;
        let id = top.native_sequence.ok_or("Unknown: depth ticker sequence absent")?;
        let coverage = self.current_coverage()
            .ok_or("Unknown: depth coverage incomplete")?;
        if self.depth_transport_until_ns(now).is_none() { return Err("Unknown: depth transport unavailable"); }
        if top.identified_gap() { return Err("Unknown: depth ticker gap"); }
        if top.epoch != depth.epoch { return Err("Unknown: depth epoch mismatch"); }
        if depth.native_sequence != Some(self.book.sequence) { return Err("Unknown: depth sequence mismatch"); }
        let ticker = ticker
            .ok_or("Unknown: depth has no current consistent ticker")?;
        let tick = self.config.contract.units().tick;
        if tick <= 0 || ticker.bid % tick != 0 || ticker.ask % tick != 0
            || (ticker.ask - ticker.bid) / tick > self.config.contract.limits.quote_spread_ceiling_ticks()
        {
            return Err("Unknown: depth ticker outside contract support");
        }
        if top.last_receive_ns != ticker.receive_ns { return Err("Unknown: depth ticker cut mismatch"); }
        match self.public_sources.get(PublicStream::AggregateTrade.source()) {
            Some(prints) if prints.prints_continuous() && self.execution.print_ms.is_some()
                && prints.native_sequence == self.last_public_trade.as_ref().map(|trade| trade.trade_id) => {}
            None if self.last_public_trade.is_none() => {}
            _ => return Err("Unknown: depth print continuity missing"),
        }
        let mut proof = DepthEvidence::resolve((self.book.sequence, depth_ms), (id, top_ms),
            self.service_through_ms, self.matching_sides(ticker), [coverage.bid_floor, coverage.ask_ceiling])?;
        let lot = self.config.contract.units().lot;
        if id > self.book.sequence && top_ms > depth_ms && lot > 0
            && self.execution.depth_ms == Some(depth_ms)
        {
            let own = self.own_displayed_bounds().ok();
            for (s,(px,size)) in [(ticker.bid,ticker.bid_quantity),(ticker.ask,ticker.ask_quantity)]
                .into_iter().enumerate()
            {
                if proof.sweep_touch[s] && !proof.touch[s] && size > 0 && size % lot == 0
                    && (coverage.bid_floor..=coverage.ask_ceiling).contains(&px)
                    && own.is_some_and(|levels| !levels.contains_key(&(if s==0 {1} else {-1},px)))
                {
                    proof.post_anchor[s] = Some(PostAnchor { sequence: id, transaction_ms: top_ms, lots: size / lot });
                }
            }
        }
        Ok(proof)
    }

    pub fn depth_diagnostics(&self, now: u64) -> serde_json::Value {
        let evidence = self.depth_evidence(now);
        let cursor = |stream: PublicStream| self.public_sources.get(stream.source()).map(|c| {
            (c.epoch, c.native_sequence, c.last.as_ref().and_then(|o| o.transaction_ms), c.last_receive_ns)
        });
        let depth = cursor(PublicStream::DepthDelta);
        let ticker = cursor(PublicStream::BookTicker);
        let lead = ticker.zip(depth).filter(|(a,b)| a.0 == b.0)
            .and_then(|(a,b)| Some((a.1? > b.1?, i128::from(a.2?) - i128::from(b.2?))));
        serde_json::json!({
            "ticker_ahead": lead.map(|p| p.0),
            "ticker_minus_depth_ms": lead.map(|p| p.1),
            "cursor_fields": ["epoch", "native_id", "transaction_ms", "receive_ns"],
            "ticker": ticker, "depth": depth,
            "trade": cursor(PublicStream::AggregateTrade), "live_trade_ms": self.execution.print_ms,
            "service_ms_bid_ask": self.service_through_ms, "queue_bid_ask": evidence.touch(),
            "post_touch": evidence.sweep_touch,
            "post_anchor": evidence.post_anchor.map(|a|a.is_some()),
            "ranked_ladder":[evidence.ladder(0),evidence.ladder(1)],
            "inside": evidence.usable(), "full": evidence.full(), "reason": evidence.reason()
        })
    }
}

#[cfg(test)]
#[test]
fn rank_requires_matching_side_and_unserved_cut() {
    let resolve = |a,b,c,d| DepthEvidence::resolve(a,b,c,d,[9,14]);
    let both = [true; 2];
    assert!(resolve((8, 20), (7, 19), [None, Some(20)], both).unwrap().full());
    assert!(resolve((8, 20), (9, 19), [None; 2], both).is_err());
    assert!(resolve((8, 20), (8, 20), [None; 2], [true, false]).is_err());
    let partial = resolve((8, 20), (9, 21), [None, Some(22)], both).unwrap();
    assert!(!partial.permits(0, 13, [10, 13]));
    assert!(!partial.permits(1, 10, [10, 13]));
    assert!(partial.permits(0, 10, [10, 13]));
    assert!(!partial.permits(1, 13, [10, 13]));
    assert!(partial.permits(0, 9, [10, 13]));
    assert!(!partial.permits(0, 8, [10, 13]));
    assert!(!partial.ladder(0));
    assert!(!partial.permits(1, 12, [10, 13]));
    let full = resolve((8,20),(8,20),[None;2],both).unwrap();
    assert!(full.permits(0,11,[10,13]) && full.permits(1,12,[10,13]));
    assert!(full.permits(0,10,[10,13]) && full.permits(1,13,[10,13]));
    assert_eq!(resolve((8, 20), (8, 20), [Some(21), Some(22)], both).unwrap().touch(), [false; 2]);
}

#[cfg(test)]
#[test]
fn liquidation_capacity_is_side_specific_and_does_not_prove_rank() {
    let d = DepthEvidence::resolve((8,20),(8,20),[Some(21),None],[true;2],[9,14]).unwrap();
    assert!(!d.ladder(0) && d.ladder(1));
    let d = DepthEvidence::resolve((8,20),(9,22),[Some(21),Some(22)],[false;2],[9,14]).unwrap();
    assert!(d.sweep_touch(0) && !d.sweep_touch(1));
    assert!(!d.ladder(0) && !d.ladder(1));
    assert!(d.permits(0,10,[10,13]));
    assert!(!d.permits(1,13,[10,13]));
    assert!(!d.touch()[0]);
}

#[test]
fn leading_native_post_never_implies_deep_or_incumbent_rank() {
    let d=DepthEvidence::resolve((10,100),(11,102),[Some(101),Some(102)],[false;2],[90,110]).unwrap();
    assert_eq!(d.fresh_post(0,0,7,true),Some(7));
    assert_eq!(d.fresh_post(0,1,7,true),None);
    assert_eq!(d.fresh_post(1,0,7,true),None);
    assert_eq!(d.fresh_post(0,0,7,false),None);
    assert_eq!(d.fresh_post(0,0,0,true),None);
    assert!(!d.ladder(0) && !d.touch()[0]);
}
