//! The public law of the external displayed lots at a new best level
//! (final design §3–§4: the visible same-price queue is a state coordinate;
//! after the touch moves, the new level's lots come from this law).
use super::*;

/// Counts, per side (0 bid, 1 ask) and direction (0 the best improved,
/// 1 it worsened), of the external whole lots displayed at the new best
/// price on the first committed record after a market move of the best.
/// A move is a market move only when no own quantity is displayed at the
/// old or the new best (an own order that sets or leaves the best is an own
/// action, valued by the model itself), and neither level is ambiguous
/// between own and external quantity (`State::own_display_ambiguous`: an
/// order in flight or an unresolved amendment may or may not show there;
/// such a level is censored, its lots are no external depth). External lots are the level less
/// the own displayed quantity there, in whole lots rounded up (a displayed
/// remainder below one lot still holds the level and is ahead of a joiner). Counts are plain
/// (declared stationary law, no forgetting): every move observed under
/// covered depth is one observation.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TouchDepthStatistics {
    revision: u64,
    lot_atoms: Option<i64>,
    counts: [[std::collections::BTreeMap<u64, u64>; 2]; 2],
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
        let (Some(_), None, Ok(own), Ok(certain)) =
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
        let level = |owner: i64, (&price, &quantity): (&i64, &i64)| -> mm_core::Result<(i64, bool, bool, u64)> {
            let own_atoms = own.get(&(owner, price)).copied().unwrap_or(0);
            let external = ((i128::from(quantity) - own_atoms).max(0) + i128::from(lot) - 1) / i128::from(lot);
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
                *self.counts[side][usize::from(!improved)].entry(lots).or_default() += 1;
                self.revision = self.revision.saturating_add(1);
            }
        }
        self.last = Some(now.map(|(price, own, ambiguous, _)| (price, own, ambiguous)));
    }

    pub(super) fn published(&self) -> Option<mm_core::control::model::TouchDepthLaw> {
        let lot_atoms = self.lot_atoms?;
        let after_shift = std::array::from_fn(|side| std::array::from_fn(|direction| {
            let counts = &self.counts[side][direction];
            let total: u64 = counts.values().sum();
            counts.iter().map(|(&lots, &count)| (lots, count as f64 / total as f64)).collect()
        }));
        let observations = std::array::from_fn(|side| std::array::from_fn(|direction| {
            self.counts[side][direction].values().sum()
        }));
        let law = mm_core::control::model::TouchDepthLaw { lot_atoms, after_shift, observations };
        law.validate().ok().map(|()| law)
    }

    pub(super) fn revision(&self) -> u64 { self.revision }

    /// Censored moves of the best per side [bid, ask].
    pub(super) fn censored(&self) -> [u64; 2] { self.censored }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published law normalizes each side and direction's counts; a
    /// kind never observed is empty and reads Unknown.
    #[test]
    fn published_law_normalizes_the_observed_new_levels() {
        let mut statistics = TouchDepthStatistics { lot_atoms: Some(10), ..TouchDepthStatistics::default() };
        statistics.counts[0][0].insert(1, 3);
        statistics.counts[0][0].insert(4, 1);
        statistics.counts[1][1].insert(2, 2);
        let law = statistics.published().unwrap();
        assert_eq!(law.after_shift[0][0], vec![(1, 0.75), (4, 0.25)]);
        assert_eq!(law.observations, [[4, 0], [0, 2]]);
        assert_eq!(law.after(0, true, 2).unwrap(), vec![(4, 1.0)]);
        assert!(law.after(0, false, 0).unwrap_err().to_string().starts_with("Unknown"));
    }
}
