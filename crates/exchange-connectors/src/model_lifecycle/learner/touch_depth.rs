//! The public law of the external displayed lots at a new best level
//! (final design §3–§4: the visible same-price queue is a state coordinate;
//! after the touch moves, the new level's lots come from this law).
use super::*;

/// Equal-weight trailing observations per side and direction. Keep the
/// exact chronological observations, including repeated sizes. The
/// histogram is derived, never trusted from a second checkpoint field.
/// Both trees share unchanged paths with in-flight learner snapshots.
#[derive(Clone, Default, Serialize)]
#[serde(transparent)]
struct DepthWindow {
    observations: imbl::Vector<u64>,
    #[serde(skip)]
    histogram: imbl::OrdMap<u64, u64>,
}

impl<'de> Deserialize<'de> for DepthWindow {
    fn deserialize<D: serde::Deserializer<'de>>(reader: D) -> std::result::Result<Self, D::Error> {
        struct WindowReader;
        impl<'de> serde::de::Visitor<'de> for WindowReader {
            type Value = DepthWindow;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bounded chronological positive best-level lots")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A)
                -> std::result::Result<DepthWindow, A::Error>
            {
                let limit = DepthWindow::capacity(State::MAX_CALIBRATION_INDEX_BYTES as usize);
                let mut window = DepthWindow::default();
                while let Some(lots) = seq.next_element::<u64>()? {
                    if lots == 0 || window.observations.len() >= limit {
                        return Err(serde::de::Error::custom("invalid or oversized touch depth window"));
                    }
                    window.push(lots, limit);
                }
                Ok(window)
            }
        }
        reader.deserialize_seq(WindowReader)
    }
}

impl DepthWindow {
    fn capacity(budget: usize) -> usize {
        // Four windows. Charge distinct size, count and publication atom
        // for every observation even when sizes repeat.
        let bytes = size_of::<u64>() + size_of::<(u64,u64)>() + size_of::<(u64,f64)>();
        budget / (4 * bytes)
    }

    fn trim(&mut self, limit: usize) -> usize {
        let removed = self.observations.len().saturating_sub(limit);
        if limit == 0 {
            *self = Self::default();
            return removed;
        }
        for _ in 0..removed {
            let lots = self.observations.pop_front().expect("counted observation");
            let count = self.histogram.get(&lots).copied().expect("indexed observation");
            if count == 1 { self.histogram.remove(&lots); }
            else { self.histogram.insert(lots, count - 1); }
        }
        removed
    }

    fn push(&mut self, lots: u64, limit: usize) -> usize {
        let removed = self.trim(limit - 1);
        let count = self.histogram.get(&lots).copied().unwrap_or(0);
        self.histogram.insert(lots, count + 1);
        self.observations.push_back(lots);
        removed
    }
}

/// Counts, per side (0 bid, 1 ask) and direction (0 the best improved,
/// 1 it worsened), of the external whole lots displayed at the new best
/// price on the first committed record after a market move of the best.
/// A move is a market move only when no own quantity is displayed at the
/// old or the new best (an own order that sets or leaves the best is an own
/// action, valued by the model itself), and neither level is ambiguous
/// between own and external quantity (`State::own_display_ambiguous`: an
/// order in flight or an unresolved amendment may or may not show there;
/// such a level is censored, its lots are no external depth). External lots are the level less
/// the own displayed quantity there, in exact contract lots. Every eligible move enters
/// the window once, regardless of its size or frequency.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TouchDepthStatistics {
    revision: u64,
    lot_atoms: Option<i64>,
    windows: [[DepthWindow; 2]; 2],
    expired: u64,
    budget_refusals: u64,
    /// Moves of the best, per side, censored because the old or the new
    /// level was ambiguous between own and external quantity (and not
    /// certainly own: those are own actions).
    censored: [u64; 2],
    /// The best prices, whether own quantity was certainly displayed there,
    /// and whether the level was ambiguous, at the last covered record (not
    /// saved: a resumed statistic starts at the next record).
    #[serde(skip)]
    last: Option<[(i64, bool, bool); 2]>,
}

impl TouchDepthStatistics {
    pub(super) fn interrupt(&mut self) { self.last = None; }

    pub(super) fn trim(&mut self, budget: usize) {
        let limit = DepthWindow::capacity(budget);
        for window in self.windows.iter_mut().flatten() {
            if window.observations.len() <= limit { continue; }
            self.expired = self.expired.saturating_add(window.trim(limit) as u64);
            self.revision = self.revision.saturating_add(1);
        }
    }

    pub(super) fn retained(&self) -> [[usize; 2]; 2] {
        self.windows.each_ref().map(|pair| pair.each_ref().map(|w| w.observations.len()))
    }

    pub(super) fn expired(&self) -> u64 { self.expired }
    pub(super) fn budget_refusals(&self) -> u64 { self.budget_refusals }

    pub(super) fn observe(&mut self, after: &State) {
        let lot = after.config.contract.units().lot;
        if lot <= 0 {
            self.last = None;
            return;
        }
        if self.lot_atoms != Some(lot) {
            let revision = self.revision.saturating_add(1);
            *self = Self { lot_atoms: Some(lot), revision, ..Self::default() };
        }
        let book = &after.book;
        let (Some(range), None, Ok(own), Ok(certain)) =
            (book.coverage.as_ref(), book.invalid.as_ref(), after.own_displayed_bounds(), after.own_displayed_certain())
        else {
            self.last = None;
            return;
        };
        let best = [book.bids.iter().next_back(), book.asks.iter().next()];
        let (Some(bid), Some(ask)) = (best[0], best[1]) else {
            self.last = None;
            return;
        };
        if *bid.0 < range.bid_floor || *ask.0 > range.ask_ceiling || *bid.0 >= *ask.0 {
            self.interrupt();
            return;
        }
        let level = |owner: i64, (&price, &quantity): (&i64, &i64)| -> mm_core::Result<(i64, bool, bool, u64)> {
            let own_atoms = own.get(&(owner, price)).copied().unwrap_or(0);
            let external = (i128::from(quantity) - own_atoms).max(0);
            if external % i128::from(lot) != 0 { return Err("off-grid touch quantity".into()); }
            let external = external / i128::from(lot);
            let certainly_own = certain.get(&(owner, price)).copied().unwrap_or(0) > 0;
            let ambiguous = after.own_display_ambiguous(owner, price)?;
            Ok((price, certainly_own, ambiguous, u64::try_from(external).unwrap_or(u64::MAX)))
        };
        let (Ok(bid), Ok(ask)) = (level(1, bid), level(-1, ask)) else {
            self.last = None;
            return;
        };
        let now = [bid, ask];
        if let Some(last) = self.last {
            for side in 0..2 {
                let (price, own_now, ambiguous_now, lots) = now[side];
                let (old_price, own_before, ambiguous_before) = last[side];
                if price == old_price || own_now || own_before {
                    continue;
                }
                if ambiguous_now || ambiguous_before {
                    self.censored[side] = self.censored[side].saturating_add(1);
                    continue;
                }
                let improved = if side == 0 { price > old_price } else { price < old_price };
                if lots == 0 { continue; }
                let capacity = DepthWindow::capacity(after.calibration_index_budget_bytes() as usize);
                if capacity == 0 {
                    self.budget_refusals = self.budget_refusals.saturating_add(1);
                    continue;
                }
                let window = &mut self.windows[side][usize::from(!improved)];
                self.expired = self.expired.saturating_add(window.push(lots, capacity) as u64);
                self.revision = self.revision.saturating_add(1);
            }
        }
        self.last = Some(now.map(|(price, own, ambiguous, _)| (price, own, ambiguous)));
    }

    pub(super) fn published(&self) -> Option<mm_core::control::model::TouchDepthLaw> {
        let lot_atoms = self.lot_atoms?;
        let after_shift = std::array::from_fn(|side| std::array::from_fn(|direction| {
            let window = &self.windows[side][direction];
            let counts = &window.histogram;
            let total = window.observations.len();
            counts.iter().map(|(&lots, &count)| (lots, count as f64 / total as f64)).collect()
        }));
        let observations = std::array::from_fn(|side| std::array::from_fn(|direction| {
            self.windows[side][direction].observations.len() as u64
        }));
        let law = mm_core::control::model::TouchDepthLaw { lot_atoms, after_shift, observations };
        law.validate().ok().map(|()| law)
    }

    pub(super) fn revision(&self) -> u64 { self.revision }

    /// Censored moves of the best per side [bid, ask].
    pub(super) fn censored(&self) -> [u64; 2] { self.censored }
}
