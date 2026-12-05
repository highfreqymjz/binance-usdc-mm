use super::{Event, State};
use mm_core::control::execution::covered_depth_lots;
use mm_core::engine::{CommandStatus, ReceiptOutcome};
use mm_core::joint::control::{Action, OrderKey};
use serde::{Deserialize, Serialize};

/// One decision and its actual generation. Local nanoseconds and venue
/// milliseconds are kept separately. First depth bounds A at that depth cut.
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    command_id: u64,
    key: OrderKey,
    side: i8,
    price: i64,
    decision_ns: u64,
    decision_depth: Option<i64>,
    raw_decision_depth: Option<i64>,
    offset: Option<i64>,
    amend: bool,
    counted: bool,
    bridge: Option<mm_core::control::execution::QueueBelief>,
    attempted_ns: Option<u64>,
    sent_ns: Option<u64>,
    answer_ns: Option<u64>,
    direct_answer_ns: Option<u64>,
    effect_ms: Option<u64>,
    effect_delay_ns: Option<[u64; 2]>,
    first_depth: Option<(u64, i64)>,
    booked_fill_lots: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct EntryFeedback {
    pub(super) cohorts: Vec<mm_core::control::model::EntryCohort>,
    pub(super) revision: u64,
    open: Vec<Entry>,
    // An unresolved terminal report or superseding amendment may precede
    // a ledger fill. Keep the censored identity until its first correction.
    #[serde(with = "censored_generations")]
    censored_keys: std::collections::BTreeMap<OrderKey, Option<CohortKey>>,
    /// Last joined record for inspection, with cumulative cohort counts.
    last: Option<(Entry, String)>,
    reached: u64,
    censored: u64,
    refused: u64,
    interrupted: u64,
    #[serde(default)]
    fill_outcome_unidentified: u64,
}

type CohortKey = (i8, i64, i64, bool);

// Keep the checkpoint index bounded even when repeated Amend operations
// produce no fills and the private stream provides no final coverage floor.
const MAX_PENDING_CENSOR_CORRECTIONS: usize = 4096;

impl Entry {
    fn cohort_key(&self) -> Option<CohortKey> {
        self.counted.then_some((self.side, self.decision_depth?, self.offset?, self.amend))
    }
}

impl EntryFeedback {
    pub(super) fn interrupt(&mut self) {
        self.interrupted = self.interrupted.saturating_add(self.open.len() as u64);
        if let Some(entry) = self.open.pop() {
            self.last = Some((entry, "interrupted".into()));
        }
        self.open.clear();
    }

    fn trim_recovered_censor_corrections(&mut self) {
        // Checkpoints written before the budget may contain more entries.
        // Preserve their accepted samples and remove only the uncertain labels.
        while self.censored_keys.len() > MAX_PENDING_CENSOR_CORRECTIONS {
            let Some((key, cohort)) = self.censored_keys.pop_last() else { break };
            if let Some(index) = cohort.and_then(|key| self.cohorts.binary_search_by_key(&key,
                |c| (c.side, c.depth, c.offset_from_touch, c.amend)).ok()) {
                self.cohorts[index].censored = self.cohorts[index].censored.saturating_sub(1);
                self.revision = self.revision.saturating_add(1);
            }
            if let Some((_, outcome)) = self.last.as_mut().filter(|(entry, _)| entry.key == key) {
                *outcome = "unidentified_fill_outcome".into();
            }
            self.censored = self.censored.saturating_sub(1);
            self.fill_outcome_unidentified = self.fill_outcome_unidentified.saturating_add(1);
        }
    }

    fn retain_censor_correction(&mut self, key: OrderKey, cohort: Option<CohortKey>) -> bool {
        if self.censored_keys.len() >= MAX_PENDING_CENSOR_CORRECTIONS {
            self.fill_outcome_unidentified = self.fill_outcome_unidentified.saturating_add(1);
            return false;
        }
        self.censored_keys.insert(key, cohort);
        true
    }

    fn reclassify_censored_fills(&mut self, fills: &std::collections::BTreeMap<OrderKey, i64>) {
        for (key, &lots) in fills {
            if let Some(context) = self.censored_keys.remove(key) {
                if let Some(i) = context.and_then(|key| self.cohorts.binary_search_by_key(&key,
                    |c| (c.side, c.depth, c.offset_from_touch, c.amend)).ok()) {
                    self.cohorts[i].censored = self.cohorts[i].censored.saturating_sub(1);
                    self.cohorts[i].reached += 1;
                    self.revision += 1;
                }
                self.censored -= 1;
                self.reached += 1;
                if let Some((entry, outcome)) = self.last.as_mut().filter(|(e, _)| &e.key == key) {
                    entry.booked_fill_lots += lots;
                    *outcome = "filled".into();
                }
            }
        }
    }

    pub(super) fn observe(&mut self, before: &State, event: &Event, after: &State, decision_cut: Option<&State>) {
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) || after.clock_ns < before.clock_ns {
            self.interrupt();
            return;
        }
        let units = before.config.contract.units();
        if let Event::Decision { record, .. } = event {
            for command in &record.plan.commands {
                let (key, side, price) = match &command.action {
                    Action::Post { key, side, price, .. } => (key.clone(), *side, *price),
                    Action::Amend { key, new_generation, price, .. } => {
                        let Some(old) = before.execution.orders.get(key) else { continue };
                        (OrderKey { id: key.id, generation: *new_generation }, old.side, *price)
                    }
                    _ => continue,
                };
                let raw_depth = decision_cut.and_then(|cut| price.checked_mul(units.tick)
                    .and_then(|p| covered_depth_lots(&cut.book, side, p, units.lot)));
                let own_lots: i64 = decision_cut.into_iter().flat_map(|cut| cut.execution.orders.values())
                    .filter(|o| o.resting && o.side == side && o.price_ticks == price)
                    .map(|o| o.remaining_lots).sum();
                let depth = raw_depth.map(|lots| (lots - own_lots).max(0));
                let offset = decision_cut.and_then(|cut| cut.external_touch().ok())
                    .and_then(|t| price.checked_sub(if side > 0 { t.bid_ticks } else { t.ask_ticks }))
                    .and_then(|delta| delta.checked_mul(i64::from(side)));
                self.open.push(Entry {
                    amend: matches!(command.action, Action::Amend { .. }), offset, counted: false, bridge: None,
                    command_id: command.id, key, side, price, decision_ns: record.decision.now_ns,
                    decision_depth: depth, raw_decision_depth: raw_depth, attempted_ns: None, sent_ns: None, answer_ns: None,
                    direct_answer_ns: None, effect_ms: None, effect_delay_ns: None, first_depth: None, booked_fill_lots: 0,
                });
            }
        }
        let fills = booked_fills(before, event, after);
        self.reclassify_censored_fills(&fills);
        self.trim_recovered_censor_corrections();
        let mut index = 0;
        while index < self.open.len() {
            let entry = &mut self.open[index];
            let Some(intent) = after.commands.get(&entry.command_id) else {
                self.interrupted = self.interrupted.saturating_add(1);
                self.last = Some((self.open.swap_remove(index), "untracked_command".into()));
                continue;
            };
            entry.attempted_ns = intent.attempted_ns;
            entry.sent_ns = intent.sent_ns;
            let effect = intent.receipt.as_ref().and_then(|r| r.effective_ms.or(r.placed_ms));
            let revised = entry.effect_ms != effect;
            if revised {
                entry.first_depth = None;
                entry.effect_ms = effect;
                entry.effect_delay_ns = None;
            }
            let received = mm_core::learning::command_result_receive_ns(event, entry.command_id);
            if let Some(received) = received {
                entry.answer_ns.get_or_insert(received);
                if matches!(event, Event::ReceiptObserved { .. }) {
                    entry.direct_answer_ns.get_or_insert(received);
                }
            }
            if (received.is_some() || revised)
                && let Some(receipt) = intent.receipt.as_ref().filter(|r| r.outcome == ReceiptOutcome::Accepted)
                && let Some((attempt, answer)) = intent.attempted_ns.zip(entry.answer_ns)
                && let Some(elapsed) = answer.checked_sub(attempt) {
                let [lo, hi] = mm_core::learning::command_effect_delay_ns(after, receipt, attempt,
                    received.unwrap_or(after.clock_ns)).unwrap_or([0, elapsed]);
                let previous = entry.effect_delay_ns.unwrap_or([0, elapsed]);
                let bounds = [lo.max(previous[0]), hi.min(elapsed).min(previous[1])];
                entry.effect_delay_ns = (bounds[0] <= bounds[1]).then_some(bounds);
            }
            if entry.first_depth.is_none() {
                entry.first_depth = after.execution.orders.get(&entry.key)
                    .and_then(|o| o.queue_track.as_ref()?.first_depth_after_effect)
                    .filter(|(ms, _)| effect.is_some_and(|e| *ms > e));
            }
            if entry.first_depth.is_none() && let Some((ms, _)) = after.execution.depth_ms.zip(entry.effect_ms)
                .filter(|(ms, effect)| ms > effect)
                && let Some(raw) = entry.price.checked_mul(units.tick)
                    .and_then(|p| covered_depth_lots(&after.book, entry.side, p, units.lot)) {
                entry.first_depth = Some((ms, raw));
            }
            let order = after.orders.get(&entry.key.id);
            let superseded = order.is_some_and(|o| o.generation > entry.key.generation);
            // Publish the structural L2 bridge after the private effect and
            // a later print have both been observed. Terminal generations
            // without both observations stay in the accepted denominator.
            let mature = intent.receipt.as_ref().is_some_and(|r| r.effective_ms.is_some());
            let active = after.execution.orders.get(&entry.key);
            let bridge = active.and_then(|o| o.queue_track.as_ref())
                .filter(|t| mature && t.effective_ms == effect && t.entry_covered(after.execution.continuous_prints)).and_then(|t| t.entry_belief.as_ref());
            // Coverage certifies a closed historical window. Later gaps in the
            // live book cannot rescind that observation.
            let bridge_changed = bridge.is_some() && entry.bridge.as_ref() != bridge;
            if (!entry.counted || revised || bridge_changed) && intent.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::Accepted)
                && let (Some(depth), Some(offset)) = (entry.decision_depth, entry.offset) {
                let key = (entry.side, depth, offset, entry.amend);
                let i = self.cohorts.binary_search_by_key(&key, |c| (c.side, c.depth, c.offset_from_touch, c.amend))
                    .unwrap_or_else(|i| {
                        self.cohorts.insert(i, mm_core::control::model::EntryCohort {
                            side: entry.side, depth, offset_from_touch: offset, amend: entry.amend,
                            accepted: 0, observed: 0, reached: 0, censored: 0, bridge_mass: Default::default(),
                        });
                        i
                    });
                let cohort = &mut self.cohorts[i];
                if !entry.counted {
                    cohort.accepted += 1;
                    self.revision += 1;
                    entry.counted = true;
                }
                if let Some(prior) = entry.bridge.take() {
                    for &(ahead, mass) in prior.atoms() {
                        if let Some(total) = cohort.bridge_mass.get_mut(&ahead) {
                            *total = (*total - mass).max(0.0);
                        }
                    }
                    cohort.bridge_mass.retain(|_, p| *p > 0.0);
                    cohort.observed -= 1;
                    self.revision += 1;
                }
                if let Some(law) = bridge {
                    for &(ahead, mass) in law.atoms() {
                        *cohort.bridge_mass.entry(ahead).or_default() += mass;
                    }
                    cohort.observed += 1;
                    self.revision += 1;
                    entry.bridge = Some(law.clone());
                }
            }
            entry.booked_fill_lots += fills.get(&entry.key).copied().unwrap_or(0);
            let accepted = intent.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::Accepted);
            let mut censor_correction = None;
            let mut outcome = if !accepted && intent.status == CommandStatus::Abandoned {
                self.interrupted += 1;
                "interrupted"
            } else if !accepted && (intent.status == CommandStatus::Rejected || intent.receipt.as_ref()
                .is_some_and(|r| r.outcome == ReceiptOutcome::AmendCancelled)) {
                self.refused += 1;
                "rejected"
            } else if accepted && (superseded || order.is_some_and(|o|
                o.generation == entry.key.generation && o.order.terminal)) {
                if entry.booked_fill_lots > 0 { self.reached += 1; "filled" }
                else {
                    // A terminal zero-cumulative report closes all fills of
                    // this generation. Only an unresolved total needs a
                    // tombstone for a later generation-tagged ledger trade.
                    // An Amend is not a terminal report for the old generation.
                    // Its generation-tagged executions can still arrive later.
                    if superseded || after.unsettled_terminal_reports().any(|(_, report)|
                        report.order == entry.key && report.filled / units.lot > entry.booked_fill_lots) {
                        censor_correction = Some((entry.key.clone(), entry.cohort_key()));
                    }
                    "censored"
                }
            } else {
                index += 1;
                continue;
            };
            let entry = self.open.swap_remove(index);
            if let Some((key, cohort)) = censor_correction
                && !self.retain_censor_correction(key, cohort)
            {
                outcome = "unidentified_fill_outcome";
            }
            if outcome == "censored" {
                self.censored += 1;
            }
            if let Some(key) = entry.cohort_key()
                && let Ok(i) = self.cohorts.binary_search_by_key(&key,
                    |c| (c.side, c.depth, c.offset_from_touch, c.amend)) {
                match outcome {
                    "filled" => self.cohorts[i].reached += 1,
                    "censored" => self.cohorts[i].censored += 1,
                    _ => {}
                }
                self.revision += 1;
            }
            self.last = Some((entry, outcome.into()));
        }
    }
}

/// Only trades newly recorded in this frame, grouped by the generation on the
/// private fact. A receipt's cumulative quantity can span several amendments.
pub(super) fn booked_fills(before: &State, event: &Event, after: &State) -> std::collections::BTreeMap<OrderKey, i64> {
    use mm_core::input::Fact;
    let mut fills = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut add = |id: u64, generation: Option<u64>, trade: &mm_core::ledger::Trade| {
        if let Some(generation) = generation
            && seen.insert(trade.id) && matches!(before.ledger.lookup_trade(trade.id), Ok(None))
            && let Some(booked) = after.ledger.recorded_trade(trade.id)
            && booked.managed_order_id == Some(id) {
            *fills.entry(OrderKey { id, generation }).or_default() += booked.quantity / after.config.contract.units().lot;
        }
    };
    match event {
        Event::Fill { order_id, generation, trade } => add(*order_id, *generation, trade),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => {
            for fact in &frame.facts {
                if let Fact::Fill { order_id, generation, trade } = fact {
                    add(*order_id, *generation, trade);
                }
            }
        }
        _ => {}
    }
    fills
}

mod censored_generations {
    use super::{CohortKey, OrderKey};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub(super) fn serialize<S: Serializer>(map: &BTreeMap<OrderKey, Option<CohortKey>>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(map.iter())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<OrderKey, Option<CohortKey>>, D::Error> {
        Ok(Vec::<(OrderKey, Option<CohortKey>)>::deserialize(d)?.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::control::model::EntryCohort;

    #[test]
    fn correction_budget_leaves_overflow_labels_unidentified() {
        let mut feedback = EntryFeedback::default();
        for id in 0..MAX_PENDING_CENSOR_CORRECTIONS as u64 {
            assert!(feedback.retain_censor_correction(OrderKey { id, generation: 1 }, None));
        }
        let overflow = OrderKey { id: MAX_PENDING_CENSOR_CORRECTIONS as u64, generation: 1 };
        assert!(!feedback.retain_censor_correction(overflow, None));
        assert_eq!(feedback.fill_outcome_unidentified, 1);
        assert_eq!(feedback.censored_keys.len(), MAX_PENDING_CENSOR_CORRECTIONS);
        assert!(feedback.censored_keys.contains_key(&OrderKey { id: 0, generation: 1 }));

        // A legacy checkpoint can already hold more than the new budget.
        feedback.censored_keys.insert(
            OrderKey { id: MAX_PENDING_CENSOR_CORRECTIONS as u64, generation: 1 }, None,
        );
        feedback.censored = (MAX_PENDING_CENSOR_CORRECTIONS + 1) as u64;
        feedback.trim_recovered_censor_corrections();
        assert_eq!(feedback.censored_keys.len(), MAX_PENDING_CENSOR_CORRECTIONS);
        assert_eq!(feedback.censored, MAX_PENDING_CENSOR_CORRECTIONS as u64);
        assert_eq!(feedback.fill_outcome_unidentified, 2);
    }

    #[test]
    fn a_late_fill_reclassifies_only_its_censored_generation_after_recovery() {
        let old = OrderKey { id: 7, generation: 1 };
        let replacement = OrderKey { id: 7, generation: 2 };
        let saved = EntryFeedback {
            cohorts: vec![EntryCohort {
                side: 1,
                depth: 3,
                offset_from_touch: 0,
                amend: false,
                accepted: 1,
                observed: 0,
                reached: 0,
                censored: 1,
                bridge_mass: Default::default(),
            }],
            censored_keys: [(old.clone(), Some((1, 3, 0, false)))].into(),
            censored: 1,
            ..EntryFeedback::default()
        };
        let checkpoint = serde_json::to_vec(&saved).unwrap();
        let mut restored: EntryFeedback = serde_json::from_slice(&checkpoint).unwrap();

        restored.reclassify_censored_fills(&[(replacement, 1)].into());
        assert_eq!(restored.censored, 1);
        assert_eq!(restored.revision, 0);
        for _ in 0..2 {
            restored.reclassify_censored_fills(&[(old.clone(), 1)].into());
        }
        let cohort = &restored.cohorts[0];
        assert_eq!((cohort.accepted, cohort.censored, cohort.reached), (1, 0, 1));
        assert_eq!((restored.censored, restored.reached, restored.revision), (0, 1, 1));
        assert!(restored.censored_keys.is_empty());
    }
}
