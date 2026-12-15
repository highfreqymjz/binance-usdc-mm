//! The private report clock of own fills (final design §3: late reports
//! update by real time and generation).
use super::*;

/// The public aggregate's endpoints identify actual venue trades.
/// Interior IDs alone do not. Both maker and taker reports use the first
/// live booking, even if fee or generation attribution arrives later.
#[derive(Clone, Copy)]
struct Print {
    first: u64,
    last: u64,
    price: i64,
    aggressor: i8,
    received_ns: u64,
}

#[derive(Clone, Copy)]
struct Fill {
    received_ns: u64,
    id: u64,
    price: i64,
    side: i64,
    maker: Option<bool>,
}

impl Print {
    fn contains(self, fill: Fill) -> bool {
        (fill.id == self.first || fill.id == self.last)
            && fill.price == self.price
            && fill.maker.is_none_or(|maker|
                fill.side == if maker { -i64::from(self.aggressor) } else { i64::from(self.aggressor) })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReportDelayStatistics {
    probes: [u64; 2],
    mean_rtt_ns: [f64; 2],
    reports: u64,
    immediate: u64,
    delayed_seconds: f64,
    #[serde(skip)]
    prints: VecDeque<Print>,
    #[serde(skip)]
    fills: VecDeque<Fill>,
}

impl ReportDelayStatistics {
    pub(super) fn observe(&mut self, before: &State, after: &State, event: &Event) -> Result<()> {
        if let Event::StreamRoundTrip { private, ns } = event {
            if self.reports == 0 {
                let i = usize::from(*private);
                self.probes[i] = self.probes[i].checked_add(1).ok_or("stream probe count overflow")?;
                self.mean_rtt_ns[i] += (*ns as f64 - self.mean_rtt_ns[i]) / self.probes[i] as f64;
            }
            return Ok(());
        }
        let source = mm_core::input::PublicStream::AggregateTrade.source();
        let budget = after.calibration_index_budget_bytes() as usize;
        if budget < before.calibration_index_budget_bytes() as usize {
            while self.prints.len() > budget / size_of::<Print>() { self.prints.pop_front(); }
            while self.fills.len() > budget / size_of::<Fill>() { self.fills.pop_front(); }
            self.prints.shrink_to_fit();
            self.fills.shrink_to_fit();
        }
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns
            || after.public_sources.get(source).is_some_and(|cursor| cursor.identified_gap())
            || before.source_epochs.get(source) != after.source_epochs.get(source)
                && before.source_epochs.contains_key(source)
        {
            self.prints.clear();
            self.fills.clear();
            return Ok(());
        }
        let trade = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
                if frame.source == source && before.source_sequences.get(source) != after.source_sequences.get(source) =>
                    frame.joint_aggregate_trade()?,
            Event::PublicTrade(trade) => Some(trade),
            _ => None,
        };
        if let Some(trade) = trade && let Some((first, last)) = trade.trade_ids {
            let print = Print { first, last, price: trade.price, aggressor: trade.side, received_ns: trade.receive_ns };
            let mut paired = 0;
            let mut immediate = 0;
            let mut delayed_ns = 0u128;
            self.fills.retain(|fill| {
                if print.contains(*fill) {
                    let delay = fill.received_ns.saturating_sub(print.received_ns);
                    paired += 1;
                    immediate += u64::from(delay == 0);
                    delayed_ns += u128::from(delay);
                    false
                } else {
                    fill.id > last
                }
            });
            self.reports += paired;
            self.immediate += immediate;
            self.delayed_seconds += delayed_ns as f64 / 1e9;
            // A taker reduction need never rest. A terminal ACK may
            // precede the private fill, so keep an admitted print even
            // after the order leaves the resting index.
            if before.active_orders().len() != 0 || before.pending_commands().next().is_some()
                || before.unsettled_terminal_reports().next().is_some()
            {
                if self.prints.len() >= budget / size_of::<Print>() { self.prints.pop_front(); }
                push_observation(&mut self.prints, print, budget);
            }
        }
        // Both stream workers use one monotonic origin. Journal apply
        // times include unequal queueing and may coincide after a stall.
        // Only timestamped ingress supplies a report clock observation.
        let received_ns = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
                if matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE") => frame.receive_ns,
            _ => return Ok(()),
        };
        mm_core::learning::for_each_committed_fill(before, event, after, |_, prior, trade, historical| {
            if historical || prior.is_some() { return; }
            let Some(id) = trade.native_trade_id else { return };
            let fill = Fill { received_ns, id, price: trade.price, side: trade.side, maker: trade.maker };
            if let Some(print) = self.prints.iter().rev().find(|print| print.contains(fill)) {
                self.record(received_ns.saturating_sub(print.received_ns) as f64 / 1e9);
            } else if after.last_public_trade.as_ref().and_then(|t| t.trade_ids).is_none_or(|(_, last)| id > last) {
                if self.fills.len() >= budget / size_of::<Fill>() { self.fills.pop_front(); }
                push_observation(&mut self.fills, fill, budget);
            }
        })
    }

    fn record(&mut self, delay_seconds: f64) {
        self.reports += 1;
        if delay_seconds > 0.0 {
            self.delayed_seconds += delay_seconds;
        } else {
            self.immediate += 1;
        }
    }

    pub(super) fn published(&self) -> Result<Option<mm_core::control::model::ReportDelayLaw>> {
        use mm_core::control::model::ReportDelayLaw;
        let law = if self.reports > 0 {
            ReportDelayLaw::Paired {
                reports: self.reports, immediate: self.immediate, delayed_seconds: self.delayed_seconds,
            }
        } else {
            let [aggregate_probes, private_probes] = self.probes;
            if aggregate_probes == 0 || private_probes == 0 { return Ok(None); }
            let [aggregate_rtt_ns, private_rtt_ns] = self.mean_rtt_ns;
            ReportDelayLaw::StreamRace { aggregate_probes, private_probes, aggregate_rtt_ns, private_rtt_ns }
        };
        law.validate()?;
        Ok(Some(law))
    }

    pub(super) fn reports(&self) -> u64 { self.reports }

    pub(super) fn revision(&self) -> (u64, bool) {
        (self.reports, self.probes.iter().all(|&n| n > 0))
    }
}
