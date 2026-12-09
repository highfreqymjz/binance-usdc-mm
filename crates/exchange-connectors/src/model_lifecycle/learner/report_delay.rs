//! The private report clock of own fills (final design §3: late reports
//! update by real time and generation).
use super::*;

/// Pairs each own fill with the committed public print that holds its
/// venue trade id (the aggregate's first..=last ids) and measures, on the
/// Core clock, the delay from the print's commit to the fill's commit. A
/// fill committed at or before its print is immediate. Prints are kept
/// only while an own order rests at their price on their resting side,
/// and fills only until a later print passes their id unpaired: the
/// retained set follows the own orders, not a fixed window.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReportDelayStatistics {
    reports: u64,
    immediate: u64,
    delayed_seconds: f64,
    /// (first id, last id, resting side +1 bid −1 ask, price atoms, commit ns).
    #[serde(skip)]
    prints: std::collections::VecDeque<(u64, u64, i8, i64, u64)>,
    /// Venue trade ids of fills whose print is not yet seen.
    #[serde(skip)]
    fills: Vec<u64>,
}

impl ReportDelayStatistics {
    pub(super) fn observe(&mut self, after: &State, event: &Event) {
        let facts: &[mm_core::input::Fact] = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => &frame.facts,
            Event::Restart | Event::ClockDiscontinuity { .. } => {
                self.prints.clear();
                self.fills.clear();
                return;
            }
            _ => return,
        };
        let now = after.clock_ns;
        let tick = after.config.contract.units().tick;
        let resting = |side: i8, price: i64| after.execution.orders.values().any(|order| {
            order.resting && order.side == side && order.price_ticks.checked_mul(tick) == Some(price)
        });
        for fact in facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => {
                    let Some((first, last)) = trade.trade_ids else { continue };
                    // A buyer aggressor takes the resting ask.
                    let side = if trade.side > 0 { -1 } else { 1 };
                    // Fills committed before their print are immediate; a
                    // fill whose id this print passes lost its own print.
                    let mut paired = 0;
                    self.fills.retain(|&id| {
                        if (first..=last).contains(&id) {
                            paired += 1;
                            false
                        } else {
                            id > last
                        }
                    });
                    for _ in 0..paired {
                        self.record(0.0);
                    }
                    if resting(side, trade.price) {
                        self.prints.push_back((first, last, side, trade.price, now));
                    }
                }
                mm_core::input::Fact::Fill { trade, .. } => {
                    let Some(id) = trade.native_trade_id else { continue };
                    match self.prints.iter().find(|(first, last, ..)| (*first..=*last).contains(&id)) {
                        Some(&(.., committed)) => self.record(now.saturating_sub(committed) as f64 / 1e9),
                        None => self.fills.push(id),
                    }
                }
                _ => {}
            }
        }
        self.prints.retain(|&(_, _, side, price, _)| resting(side, price));
    }

    fn record(&mut self, delay_seconds: f64) {
        self.reports += 1;
        if delay_seconds > 0.0 {
            self.delayed_seconds += delay_seconds;
        } else {
            self.immediate += 1;
        }
    }

    pub(super) fn published(&self) -> Option<mm_core::control::model::ReportDelayLaw> {
        let law = mm_core::control::model::ReportDelayLaw {
            reports: self.reports, immediate: self.immediate, delayed_seconds: self.delayed_seconds,
        };
        law.validate().ok().map(|()| law)
    }

    pub(super) fn revision(&self) -> u64 { self.reports }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_split_immediate_and_delayed_reports() {
        let mut statistics = ReportDelayStatistics::default();
        statistics.record(0.0);
        statistics.record(0.5);
        statistics.record(1.5);
        let law = statistics.published().unwrap();
        assert_eq!((law.reports, law.immediate), (3, 1));
        assert!((law.immediate_share() - 1.0 / 3.0).abs() < 1e-15);
        assert_eq!(law.rate(), Some(1.0));
        assert!(ReportDelayStatistics::default().published().is_none());
    }
}
