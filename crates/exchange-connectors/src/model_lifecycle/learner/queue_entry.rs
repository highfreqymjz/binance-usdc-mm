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
    latest_fill_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_fill_after_depth_ms: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct EntryFeedback {
    pub(super) cohorts: Vec<mm_core::control::model::EntryCohort>,
    #[serde(skip)]
    bridge_atom_count: std::sync::OnceLock<usize>,
    pub(super) revision: u64,
    open: Vec<Entry>,
    // An unresolved terminal report or superseding amendment may precede
    // a ledger fill. Keep the censored identity until its first correction.
    #[serde(with = "generation_index")]
    censored_keys: std::collections::BTreeMap<OrderKey, Option<CohortKey>>,
    /// The exchange-time exposure interval for identities whose terminal
    /// report was observed locally.
    #[serde(with = "generation_index")]
    censored_windows: std::collections::BTreeMap<OrderKey, CensoredWindow>,
    #[serde(with = "generation_index")]
    censored_anchors: std::collections::BTreeMap<OrderKey, CensoredAnchor>,
    /// Last joined record for inspection, with cumulative cohort counts.
    last: Option<(Entry, String)>,
    reached: u64,
    censored: u64,
    refused: u64,
    interrupted: u64,
    fill_outcome_unidentified: u64,
    /// Queue-entry calibration admissions skipped because the adaptive
    /// correction-index budget could not reserve a durable generation slot.
    memory_paused_samples: u64,
    /// Last clean account reconciliation with an explicit venue history window.
    fill_integrity: Option<FillIntegrityWatermark>,
    /// The unmerged batch actually observed by the decision-label learner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision_fill_history_ms: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_batch_receive_ns: Option<u64>,
    /// The covered book's level at real entries behind the best against
    /// the model's invariant level law there (#857 F1).
    depth_level_fit: DepthLevelFit,
}

/// The declared hypothesis of the release's deep reactions, scored on the
/// real book (A2, `market_events::untracked_level`): a level d ticks behind
/// the best that the model state does not follow is taken at the invariant
/// law Poisson(λ_d), λ_d = α_d/κ_d of its frozen-distance depth law
/// (`QueueRemovalLaw::invariant_level_mean`), independent of the followed
/// state. The external lots k the covered book shows at a price behind the
/// best (own resting lots there excluded) are compared with λ_d of the
/// model in force, per distance (`DepthFitGroup`), in two groups reported
/// apart:
/// - `cuts`: at every decision cut, every distance behind the best on both
///   sides, up to the model's followed depth, that the covered book
///   covers, whether or not an order goes there: the level the hypothesis
///   is about, sampled at the Trader's decision instants (its committed
///   relevant events);
/// - `entries`: the price of each Post or Amend the Trader decided behind
///   the best (an entry the calibration memory pauses is not scored).
///   Whether an order goes deep depends on that level's depth (a short
///   queue is chosen more readily), so this group is selected on k: its
///   residual leans low and its Pearson statistic is not ≈ its levels; it
///   describes the levels actually joined, it is no test of the law.
/// Diagnostic only: it changes no law.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct DepthLevelFit {
    cuts: DepthFitGroup,
    entries: DepthFitGroup,
}

/// Per distance (entry d − 1: d ticks behind the best, both sides) the
/// scored levels, Σ(k − λ) (bias), Pearson's Σ(k − λ)²/λ (≈ levels under
/// the law; much larger: over-dispersed or dependent), the log score
/// Σ ln p_λ(k) and the levels impossible under it (k > 0 at λ = 0); levels
/// whose distance has no invariant law (or no model or covered price)
/// apart.
#[derive(Clone, Default, Serialize, Deserialize)]
struct DepthFitGroup {
    distances: Vec<DepthLevelFitCell>,
    without_law: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct DepthLevelFitCell {
    levels: u64,
    residual: f64,
    pearson: f64,
    log_score: f64,
    impossible: u64,
}

impl DepthFitGroup {
    /// One level `distance` ticks behind the best on `side` (0 bid, 1 ask)
    /// with `lots` external lots displayed.
    fn observe(&mut self, queue: Option<&mm_core::control::model::QueueRemovalLaw>, side: usize, distance: u64, lots: Option<i64>) {
        let (Some(queue), Some(lots)) = (queue, lots.and_then(|lots| u64::try_from(lots).ok())) else {
            self.without_law = self.without_law.saturating_add(1);
            return;
        };
        let (Ok(mean), Ok(index)) = (queue.invariant_level_mean(side, distance), usize::try_from(distance - 1)) else {
            self.without_law = self.without_law.saturating_add(1);
            return;
        };
        if self.distances.len() <= index {
            // The model's followed depth bounds the distances.
            self.distances.resize_with(index + 1, DepthLevelFitCell::default);
        }
        let cell = &mut self.distances[index];
        cell.levels = cell.levels.saturating_add(1);
        let k = lots as f64;
        cell.residual += k - mean;
        if mean == 0.0 {
            if lots > 0 {
                cell.impossible = cell.impossible.saturating_add(1);
            }
            return;
        }
        cell.pearson += (k - mean) * (k - mean) / mean;
        let (ln_factorial, _) = mm_core::control::value::ln_gamma(k + 1.0);
        cell.log_score += k * mean.ln() - mean - ln_factorial;
    }
}

impl DepthLevelFit {
    /// Every covered level behind the best of a decision cut, up to the
    /// model's followed depth on each side (`cuts`). A price outside the
    /// covered book ends its side; without an external touch, a model or a
    /// depth law nothing is scored.
    fn observe_cut(&mut self, decided: &State) {
        let Some(queue) = decided.model.as_deref().and_then(|model| model.execution.queue_removal.as_ref()) else { return };
        let Ok(touch) = decided.external_touch() else { return };
        let units = decided.config.contract.units();
        let followed = u64::try_from(queue.evidence.depth.len()).unwrap_or(u64::MAX);
        for (index, sign) in [(0_usize, 1_i8), (1, -1)] {
            let best = if sign > 0 { touch.bid_ticks } else { touch.ask_ticks };
            for distance in 1..=followed {
                let Some(price) = i64::try_from(distance).ok()
                    .and_then(|distance| if sign > 0 { best.checked_sub(distance) } else { best.checked_add(distance) })
                    .filter(|price| *price > 0)
                else { break };
                let Some(raw) = price.checked_mul(units.tick)
                    .and_then(|atoms| covered_depth_lots(&decided.book, sign, atoms, units.lot))
                else { break };
                let own: i64 = decided.execution.orders.values()
                    .filter(|order| order.resting && order.side == sign && order.price_ticks == price)
                    .map(|order| order.remaining_lots).sum();
                self.cuts.observe(Some(queue), index, distance, Some((raw - own).max(0)));
            }
        }
    }

    /// The level of a Post or Amend decided behind the best (`entries`).
    fn observe_entry(&mut self, queue: Option<&mm_core::control::model::QueueRemovalLaw>, side: usize, distance: u64, lots: Option<i64>) {
        self.entries.observe(queue, side, distance, lots);
    }
}

type CohortKey = (i8, i64, i64, bool);

#[derive(Clone, Copy, Serialize, Deserialize)]
struct CensoredAnchor {
    anchor_ms: u64,
    first_fill_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconciled_terminal_by_ms: Option<u64>,
}

pub(super) fn remember_first_fill(first: &mut Option<u64>, anchor_ms: u64, times: &[u64]) {
    if let Some(earliest) = times.iter().copied().filter(|&time| time > anchor_ms).min() {
        *first = Some(first.map_or(earliest, |old| old.min(earliest)));
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FillIntegrityWatermark {
    completed_ns: u64,
    snapshot_sha256: String,
    private_watermarks: std::collections::BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_ms: Option<[u64; 2]>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CensoredWindow {
    anchor_ms: u64,
    terminal_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    filled_terminal: bool,
}

impl CensoredWindow {
    fn contains_fill(self, execution_ms: u64) -> bool {
        execution_ms > self.anchor_ms && before_terminal(execution_ms, self.terminal_ms, self.filled_terminal)
    }
}

#[derive(Default)]
pub(super) struct BookedFill {
    pub lots: i64,
    pub execution_ms: Vec<u64>,
}

// This bounds retained learner-side indexing and cohort evidence. The
// accounting below includes variable-length queue beliefs and map nodes,
// with a multiplier for serialization/publication copies.
const RETAINED_COPY_FACTOR: usize = 3;

/// A capacity envelope based on retained elements so a restored vector
/// and one grown in memory reserve the same budget. Open vectors release
/// excess capacity after observations close their entries.
pub(super) fn estimated_vector_bytes<T>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    len.saturating_mul(4).saturating_mul(std::mem::size_of::<T>())
}

pub(super) fn release_excess_capacity<T>(entries: &mut Vec<T>) {
    if entries.capacity() > entries.len().saturating_mul(4) {
        entries.shrink_to_fit();
    }
}

impl Entry {
    fn cohort_key(&self) -> Option<CohortKey> {
        self.counted.then_some((self.side, self.decision_depth?, self.offset?, self.amend))
    }
}

impl EntryFeedback {
    pub(super) fn interrupt(&mut self) {
        let interrupted = std::mem::take(&mut self.open);
        self.interrupted = self.interrupted.saturating_add(interrupted.len() as u64);
        for entry in interrupted {
            // A known accepted cohort has observed exposure, but the rest of
            // its lifecycle is cut by a clock or process discontinuity. Keep
            // it as right-censored and retain the exact generation so a later
            // generation-tagged fill can revise the label.
            if let Some(cohort_key) = entry.cohort_key() {
                if let Ok(index) = self.cohorts.binary_search_by_key(&cohort_key, |cohort| {
                    (cohort.side, cohort.depth, cohort.offset_from_touch, cohort.amend)
                }) {
                    self.cohorts[index].censored = self.cohorts[index].censored.saturating_add(1);
                    self.revision = self.revision.saturating_add(1);
                    self.censored = self.censored.saturating_add(1);
                    self.retain_censor_correction(entry.key.clone(), Some(cohort_key), None);
                    self.retain_censored_anchor(&entry);
                }
            }
            self.last = Some((entry, "interrupted".into()));
        }
    }

    fn entry_bytes(entry: &Entry) -> usize {
        std::mem::size_of::<Entry>()
            .saturating_add(entry.bridge.as_ref().map_or(0, |bridge| {
                estimated_vector_bytes::<(i64, f64)>(bridge.atoms().len())
                    .saturating_add(2 * std::mem::size_of::<usize>())
            }))
    }

    fn correction_index_bytes(&self) -> usize {
        let tree_node_overhead = 4 * std::mem::size_of::<usize>();
        let entry_cohort_bytes = std::mem::size_of::<mm_core::control::model::EntryCohort>()
            .saturating_add(tree_node_overhead);
        let pending_identity_bytes = std::mem::size_of::<OrderKey>()
            .saturating_add(std::mem::size_of::<Option<CohortKey>>())
            .saturating_add(tree_node_overhead)
            .saturating_add(Self::exposure_record_bytes());
        let open_bytes = estimated_vector_bytes::<Entry>(self.open.len())
            .saturating_add(self.open.iter().map(Self::entry_bytes).fold(0usize, usize::saturating_add))
            // Every open sample can later need one correction identity and
            // can create a cohort with growing vector capacity.
            .saturating_add(self.open.len().saturating_mul(
                pending_identity_bytes.saturating_add(entry_cohort_bytes.saturating_mul(4)),
            ));
        let censored_bytes = self.censored_keys.len().saturating_mul(
            std::mem::size_of::<OrderKey>()
                .saturating_add(std::mem::size_of::<Option<CohortKey>>())
                .saturating_add(tree_node_overhead),
        ).saturating_add(self.censored_windows.len().saturating_add(self.censored_anchors.len())
            .saturating_mul(Self::exposure_record_bytes()));
        let bridge_atom_count = *self.bridge_atom_count.get_or_init(|| {
            self.cohorts.iter().map(|cohort| cohort.bridge_mass.len()).sum()
        });
        let cohort_bytes = estimated_vector_bytes::<mm_core::control::model::EntryCohort>(self.cohorts.len())
            .saturating_add(bridge_atom_count.saturating_mul(
                std::mem::size_of::<(i64, f64)>().saturating_add(tree_node_overhead),
            ));
        let last_bytes = self.last.as_ref().map_or(0, |(entry, outcome)| {
            Self::entry_bytes(entry).saturating_add(outcome.len())
        });
        let integrity_bytes = self.fill_integrity.as_ref().map_or(0, |watermark| {
            watermark.snapshot_sha256.len()
                .saturating_add(watermark.private_watermarks.iter().map(|(source, _)| {
                    source.len()
                        .saturating_add(std::mem::size_of::<u64>())
                        .saturating_add(tree_node_overhead)
                }).fold(0usize, usize::saturating_add))
        });
        std::mem::size_of::<EntryFeedback>()
            .saturating_add(open_bytes)
            .saturating_add(censored_bytes)
            .saturating_add(cohort_bytes)
            .saturating_add(last_bytes)
            .saturating_add(integrity_bytes)
            .saturating_mul(RETAINED_COPY_FACTOR)
    }

    fn can_admit_sample(&self, budget_bytes: usize) -> bool {
        let capacity_growth = estimated_vector_bytes::<Entry>(1);
        let tree_node_overhead = 4 * std::mem::size_of::<usize>();
        let projected_identity = std::mem::size_of::<OrderKey>()
            .saturating_add(std::mem::size_of::<Option<CohortKey>>())
            .saturating_add(tree_node_overhead)
            .saturating_add(Self::exposure_record_bytes());
        let projected_cohort = std::mem::size_of::<mm_core::control::model::EntryCohort>()
            .saturating_add(tree_node_overhead)
            .saturating_mul(4);
        let projected_addition = capacity_growth
            .saturating_add(std::mem::size_of::<Entry>())
            .saturating_add(projected_identity)
            .saturating_add(projected_cohort)
            .saturating_mul(RETAINED_COPY_FACTOR);
        let projected_bytes = self.correction_index_bytes().saturating_add(projected_addition);
        projected_bytes <= budget_bytes
    }

    fn exposure_record_bytes() -> usize {
        std::mem::size_of::<OrderKey>()
            + std::mem::size_of::<CensoredWindow>().max(std::mem::size_of::<CensoredAnchor>())
            + 4 * std::mem::size_of::<usize>()
    }

    fn observe_fill_integrity(&mut self, state: &State, snapshot: &mm_core::recovery::Snapshot) {
        let Some(report) = state.recovery.as_ref().filter(|report| {
            report.issues.is_empty() && report.completed_ns == snapshot.completed_ns
        }) else {
            return;
        };
        let Some([start, end]) = snapshot.fill_history_ms else { return };
        if !snapshot.complete_orders
            || !snapshot.complete_fills
            || start >= end
            || snapshot.private_watermarks.is_empty()
            || state.unsettled_terminal_reports().next().is_some()
            || snapshot.private_watermarks.iter().any(|(source, watermark)| {
                state.source_sequences.get(source).is_none_or(|(seen, _)| seen < watermark)
            })
            || self.fill_integrity.as_ref().is_some_and(|previous| {
                snapshot.completed_ns < previous.completed_ns
                    || previous.private_watermarks.iter().any(|(source, watermark)| {
                        snapshot.private_watermarks.get(source).is_none_or(|current| current < watermark)
                    })
            })
        {
            return;
        }
        // Both windows have complete history and the validation above
        // establishes that the new private cursors dominate the old ones.
        let history = self.fill_integrity.as_ref().and_then(|previous| previous.history_ms)
            .filter(|&[lo, hi]| start <= hi && end >= lo)
            .map_or([start, end], |[lo, hi]| [lo.min(start), hi.max(end)]);
        self.decision_fill_history_ms =
            (self.history_batch_receive_ns == Some(snapshot.completed_ns)).then_some([start, end]);
        self.fill_integrity = Some(FillIntegrityWatermark {
            completed_ns: snapshot.completed_ns,
            snapshot_sha256: report.snapshot_hash.clone(),
            private_watermarks: snapshot.private_watermarks.clone(),
            history_ms: Some(history),
        });
    }

    fn retain_censor_correction(
        &mut self,
        key: OrderKey,
        cohort: Option<CohortKey>,
        window: Option<CensoredWindow>,
    ) {
        self.censored_keys.entry(key.clone()).or_insert(cohort);
        if let Some(window) = window {
            self.censored_windows.entry(key).or_insert(window);
        }
    }

    fn retain_censored_anchor(&mut self, entry: &Entry) {
        if let Some((anchor_ms, _)) = entry.first_depth {
            self.censored_anchors.entry(entry.key.clone()).or_insert(CensoredAnchor {
                anchor_ms,
                first_fill_ms: entry.first_fill_after_depth_ms
                    .or_else(|| entry.latest_fill_ms.filter(|&time| time > anchor_ms)),
                reconciled_terminal_by_ms: None,
            });
        }
    }

    pub(super) fn reconciliation_covers_fills(&self, state: &State, snapshot: &mm_core::recovery::Snapshot) -> bool {
        self.fill_integrity.as_ref().zip(state.recovery.as_ref()).is_some_and(|(watermark, report)| {
            watermark.completed_ns == snapshot.completed_ns
                && watermark.completed_ns == report.completed_ns
                && watermark.snapshot_sha256 == report.snapshot_hash && report.issues.is_empty()
        })
    }

    pub(super) fn fills_cover(&self, state: &State, first_ms: u64, terminal_ms: u64) -> bool {
        Self::fill_window_covered(self.fill_integrity.as_ref(), state, first_ms, terminal_ms)
    }

    pub(super) fn invalidate_decision_fill_history(&mut self) {
        self.decision_fill_history_ms = None;
        self.history_batch_receive_ns = None;
    }

    pub(super) fn decision_fills_cover(&self, state: &State, first_ms: u64, terminal_ms: u64) -> bool {
        self.decision_fill_history_ms.is_some_and(|[start, end]| {
            start <= first_ms && terminal_ms < end
                && Self::fill_window_covered(self.fill_integrity.as_ref(), state, first_ms, terminal_ms)
        })
    }

    fn fill_window_covered(
        watermark: Option<&FillIntegrityWatermark>,
        state: &State,
        first_ms: u64,
        terminal_ms: u64,
    ) -> bool {
        watermark.is_some_and(|watermark| {
            first_ms <= terminal_ms
                && state.recovery.as_ref().is_some_and(|report| {
                    report.issues.is_empty()
                        && report.completed_ns == watermark.completed_ns
                        && report.snapshot_hash == watermark.snapshot_sha256
                })
                && watermark.history_ms.is_some_and(|[start, end]| {
                    start <= first_ms && terminal_ms < end
                })
                && watermark.private_watermarks.iter().all(|(source, cursor)| {
                    state.source_sequences.get(source).is_some_and(|(seen, _)| seen >= cursor)
                })
        })
    }

    fn close_censored_window(&mut self, key: &OrderKey, terminal_ms: u64, filled_terminal: bool) {
        let Some(anchor) = self.censored_anchors.remove(key) else { return };
        if terminal_ms <= anchor.anchor_ms {
            self.censored_keys.remove(key);
            return;
        }
        let window = CensoredWindow { anchor_ms: anchor.anchor_ms, terminal_ms, filled_terminal };
        self.censored_windows.insert(key.clone(), window);
        if anchor.first_fill_ms.is_some_and(|time| window.contains_fill(time)) {
            self.mark_censored_fill(key, 0);
        }
    }

    pub(super) fn observe_censored_fills(
        &mut self,
        state: &State,
        fills: &std::collections::BTreeMap<OrderKey, BookedFill>,
    ) {
        for key in fills.keys() {
            if self.censored_anchors.contains_key(key) {
                let Ok(terminal) = state.settled_native_terminal(key) else { continue };
                if let Some(terminal) = terminal {
                    if terminal.filled > 0 {
                        self.close_censored_window(key, terminal.transaction_ms, terminal.fully_filled);
                    }
                } else if let Some(end) = amendment_end_ms(state, key) {
                    self.close_censored_window(key, end, false);
                }
            }
        }
        self.reclassify_censored_fills(fills);
    }

    fn reclassify_censored_fills(
        &mut self,
        fills: &std::collections::BTreeMap<OrderKey, BookedFill>,
    ) {
        for (key, fill) in fills {
            if let Some(anchor) = self.censored_anchors.get_mut(key) {
                remember_first_fill(&mut anchor.first_fill_ms, anchor.anchor_ms, &fill.execution_ms);
            }
            let Some(window) = self.censored_windows.get(key) else {
                continue;
            };
            if !fill.execution_ms.iter().any(|&time| window.contains_fill(time)) {
                continue;
            }
            self.mark_censored_fill(key, fill.lots);
        }
    }

    fn mark_censored_fill(&mut self, key: &OrderKey, new_lots: i64) {
        if let Some(context) = self.censored_keys.remove(key) {
            self.censored_windows.remove(key);
            if let Some(i) = context.and_then(|key| self.cohorts.binary_search_by_key(&key,
                |c| (c.side, c.depth, c.offset_from_touch, c.amend)).ok()) {
                self.cohorts[i].censored = self.cohorts[i].censored.saturating_sub(1);
                self.cohorts[i].reached += 1;
                self.revision += 1;
            }
            self.censored = self.censored.saturating_sub(1);
            self.reached = self.reached.saturating_add(1);
            if let Some((entry, outcome)) = self.last.as_mut().filter(|(e, _)| &e.key == key) {
                entry.booked_fill_lots += new_lots;
                *outcome = "filled".into();
            }
        }
    }

    pub(super) fn observe(&mut self, before: &State, event: &Event, after: &State, decision_cut: Option<&State>,
        fills: &std::collections::BTreeMap<OrderKey, BookedFill>,
        zero_fill_terminals: &std::collections::BTreeMap<&OrderKey, u64>,
    ) {
        for key in zero_fill_terminals.keys() {
            self.censored_keys.remove(*key);
            self.censored_anchors.remove(*key);
            self.censored_windows.remove(*key);
        }
        for terminal in after.settled_native_terminals().iter().filter(|terminal| terminal.filled > 0) {
            self.close_censored_window(&terminal.order, terminal.transaction_ms, terminal.fully_filled);
        }
        self.observe_censored_fills(after, fills);
        if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event
            && frame.source == "private/history"
            && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
        {
            self.history_batch_receive_ns = Some(frame.receive_ns);
        }
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) || after.clock_ns < before.clock_ns {
            // Reconciliation can extend a previously certified exchange-time
            // interval only after validating the new private cursors.
            self.interrupt();
            return;
        }
        if let Event::Reconciliation(snapshot) = event {
            self.observe_fill_integrity(after, snapshot);
            if self.reconciliation_covers_fills(after, snapshot)
                && after.unsettled_terminal_reports().next().is_none()
            {
                for order in snapshot.orders.iter().filter(|order| order.terminal) {
                    let key = OrderKey { id: order.id, generation: order.generation };
                    if let Some(anchor) = self.censored_anchors.get_mut(&key)
                        && let Some(bound) = order.terminal_observed_by_ms
                    {
                        anchor.reconciled_terminal_by_ms = Some(
                            anchor.reconciled_terminal_by_ms.map_or(bound, |previous| previous.min(bound)),
                        );
                    }
                }
                let mut unidentified = Vec::new();
                let closed: Vec<_> = self.censored_anchors.iter().filter_map(|(key, anchor)| {
                    if let Some(terminal) = after.settled_native_terminal(key).ok()? {
                        Some((key.clone(), terminal.transaction_ms, terminal.fully_filled, terminal.filled == 0))
                    } else if let Some(end) = amendment_end_ms(after, key) {
                        Some((key.clone(), end, false, false))
                    } else {
                        if anchor.reconciled_terminal_by_ms.is_some_and(|bound| {
                            bound <= anchor.anchor_ms || self.fills_cover(after, anchor.anchor_ms, bound)
                        }) {
                            unidentified.push(key.clone());
                        }
                        None
                    }
                }).collect();
                for key in unidentified {
                    self.censored_anchors.remove(&key);
                }
                for (key, end, filled_terminal, zero) in closed {
                    if zero {
                        self.censored_anchors.remove(&key);
                        self.censored_keys.remove(&key);
                    } else {
                        self.close_censored_window(&key, end, filled_terminal);
                    }
                }
                let anchored = &self.censored_anchors;
                let windowed = &self.censored_windows;
                let unidentified_before = self.censored_keys.len();
                self.censored_keys.retain(|key, _| anchored.contains_key(key) || windowed.contains_key(key));
                self.fill_outcome_unidentified = self.fill_outcome_unidentified
                    .saturating_add((unidentified_before - self.censored_keys.len()) as u64);
                let watermark = self.fill_integrity.as_ref();
                self.censored_windows.retain(|key, window| {
                    if Self::fill_window_covered(watermark, after, window.anchor_ms, window.terminal_ms) {
                        self.censored_keys.remove(key);
                        false
                    } else {
                        true
                    }
                });
            }
        }
        let units = before.config.contract.units();
        if let Event::Decision { record, .. } = event {
            if let Some(decided) = decision_cut {
                self.depth_level_fit.observe_cut(decided);
            }
            for command in &record.plan.commands {
                let (key, side, price) = match &command.action {
                    Action::Post { key, side, price, .. } => (key.clone(), *side, *price),
                    Action::Amend { key, new_generation, price, .. } => {
                        let Some(old) = before.execution.orders.get(key) else { continue };
                        (OrderKey { id: key.id, generation: *new_generation }, old.side, *price)
                    }
                    _ => continue,
                };
                if self.open.iter().any(|entry| entry.key == key)
                    || self.censored_keys.contains_key(&key)
                {
                    continue;
                }
                if !self.can_admit_sample(after.calibration_index_budget_bytes() as usize) {
                    self.memory_paused_samples = self.memory_paused_samples.saturating_add(1);
                    continue;
                }
                let raw_depth = decision_cut.and_then(|cut| price.checked_mul(units.tick)
                    .and_then(|p| covered_depth_lots(&cut.book, side, p, units.lot)));
                let own_lots: i64 = decision_cut.into_iter().flat_map(|cut| cut.execution.orders.values())
                    .filter(|o| o.resting && o.side == side && o.price_ticks == price)
                    .map(|o| o.remaining_lots).sum();
                let depth = raw_depth.map(|lots| (lots - own_lots).max(0));
                let offset = decision_cut.and_then(|cut| cut.external_touch().ok())
                    .and_then(|t| price.checked_sub(if side > 0 { t.bid_ticks } else { t.ask_ticks }))
                    .and_then(|delta| delta.checked_mul(i64::from(side)));
                if let Some(behind) = offset.filter(|&offset| offset < 0) {
                    let queue = before.model.as_deref().and_then(|model| model.execution.queue_removal.as_ref());
                    self.depth_level_fit.observe_entry(queue, usize::from(side < 0), behind.unsigned_abs(), depth);
                }
                self.open.push(Entry {
                    amend: matches!(command.action, Action::Amend { .. }), offset, counted: false, bridge: None,
                    command_id: command.id, key, side, price, decision_ns: record.decision.now_ns,
                    decision_depth: depth, raw_decision_depth: raw_depth, attempted_ns: None, sent_ns: None, answer_ns: None,
                    direct_answer_ns: None, effect_ms: None, effect_delay_ns: None, first_depth: None,
                    booked_fill_lots: 0, latest_fill_ms: None, first_fill_after_depth_ms: None,
                });
            }
        }
        let mut index = 0;
        let mut bridge_headroom = if self.open.is_empty() {
            0
        } else {
            (after.calibration_index_budget_bytes() as usize).saturating_sub(self.correction_index_bytes())
        };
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
                entry.first_fill_after_depth_ms = None;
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
            let bridge_candidate = active.and_then(|o| o.queue_track.as_ref())
                .filter(|t| mature && t.effective_ms == effect && t.entry_covered(after.execution.continuous_prints)).and_then(|t| t.entry_belief.as_ref());
            let bridge = bridge_candidate.filter(|law| {
                if entry.bridge.as_ref() == Some(*law) {
                    return true;
                }
                let added = estimated_vector_bytes::<(i64, f64)>(law.atoms().len())
                    .saturating_add(law.atoms().len().saturating_mul(
                        4 * std::mem::size_of::<usize>(),
                    ))
                    .saturating_mul(2)
                    .saturating_mul(RETAINED_COPY_FACTOR);
                if added > bridge_headroom {
                    self.memory_paused_samples = self.memory_paused_samples.saturating_add(1);
                    return false;
                }
                bridge_headroom -= added;
                true
            });
            // Coverage certifies a closed historical window. Later gaps in the
            // live book cannot rescind that observation. If the learner's
            // adaptive evidence budget is full, keep the generation identity
            // and omit this optional bridge sample.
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
                let prior_atom_count = cohort.bridge_mass.len();
                if !entry.counted {
                    cohort.accepted += 1;
                    self.revision += 1;
                    entry.counted = true;
                }
                if let Some(prior) = entry.bridge.take() {
                    for &(ahead, mass) in prior.atoms() {
                        if let std::collections::btree_map::Entry::Occupied(mut atom) =
                            cohort.bridge_mass.entry(ahead)
                        {
                            let remaining = (*atom.get() - mass).max(0.0);
                            if remaining > 0.0 {
                                *atom.get_mut() = remaining;
                            } else {
                                atom.remove();
                            }
                        }
                    }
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
                if let Some(total) = self.bridge_atom_count.get_mut() {
                    *total = *total - prior_atom_count + cohort.bridge_mass.len();
                }
            }
            entry.booked_fill_lots += fills.get(&entry.key).map_or(0, |fill| fill.lots);
            if let Some(fill) = fills.get(&entry.key) {
                if let Some((anchor_ms, _)) = entry.first_depth {
                    remember_first_fill(&mut entry.first_fill_after_depth_ms, anchor_ms, &fill.execution_ms);
                }
                if let Some(latest) = fill.execution_ms.iter().copied().max() {
                    entry.latest_fill_ms = Some(entry.latest_fill_ms.map_or(latest, |old| old.max(latest)));
                }
            }
            let accepted = intent.receipt.as_ref().is_some_and(|r| r.outcome == ReceiptOutcome::Accepted);
            let mut censor_correction = None;
            let outcome = if !accepted && intent.status == CommandStatus::Abandoned {
                self.interrupted += 1;
                "interrupted"
            } else if !accepted && (intent.status == CommandStatus::Rejected || intent.receipt.as_ref()
                .is_some_and(|r| r.outcome == ReceiptOutcome::AmendCancelled)) {
                self.refused += 1;
                "rejected"
            } else if accepted && (superseded || order.is_some_and(|o|
                o.generation == entry.key.generation && o.order.terminal)) {
                let end = after.settled_native_terminals().iter().find(|terminal| terminal.order == entry.key)
                    .map(|terminal| (terminal.transaction_ms, terminal.fully_filled))
                    .or_else(|| superseded.then(|| amendment_end_ms(after, &entry.key)).flatten().map(|ms| (ms, false)));
                let window = entry.first_depth
                    .zip(end)
                    .filter(|((anchor_ms, _), (terminal_ms, _))| anchor_ms < terminal_ms)
                    .map(|((anchor_ms, _), (terminal_ms, filled_terminal))| CensoredWindow {
                        anchor_ms, terminal_ms, filled_terminal,
                    });
                let reached_in_window = window.is_some_and(|window| {
                    entry.first_fill_after_depth_ms.or(entry.latest_fill_ms)
                        .is_some_and(|execution_ms| window.contains_fill(execution_ms))
                });
                if reached_in_window { self.reached += 1; "filled" }
                else {
                    if !zero_fill_terminals.contains_key(&entry.key) {
                        censor_correction = Some((entry.key.clone(), entry.cohort_key(), window));
                    }
                    "censored"
                }
            } else {
                index += 1;
                continue;
            };
            let entry = self.open.swap_remove(index);
            if let Some((key, cohort, window)) = censor_correction {
                self.retain_censor_correction(key, cohort, window);
                if window.is_none() {
                    self.retain_censored_anchor(&entry);
                }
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
        release_excess_capacity(&mut self.open);
    }
}

#[derive(Serialize)]
pub(super) struct EntryFeedbackStatus<'a> {
    revision: u64,
    cohorts: &'a [mm_core::control::model::EntryCohort],
    open: usize,
    pending_censor_corrections: usize,
    retained_index_bytes: usize,
    correction_budget_bytes: usize,
    memory_paused_samples: u64,
    last_outcome: Option<&'a str>,
    reached: u64,
    censored: u64,
    refused: u64,
    interrupted: u64,
    fill_outcome_unidentified: u64,
    fill_history_ms: Option<[u64; 2]>,
    fill_integrity_sources: usize,
    depth_level_fit: &'a DepthLevelFit,
}

impl EntryFeedback {
    pub(super) fn status(&self, budget_bytes: usize) -> EntryFeedbackStatus<'_> {
        EntryFeedbackStatus {
            revision: self.revision,
            cohorts: &self.cohorts,
            open: self.open.len(),
            pending_censor_corrections: self.censored_keys.len(),
            retained_index_bytes: self.correction_index_bytes(),
            correction_budget_bytes: budget_bytes,
            memory_paused_samples: self.memory_paused_samples,
            last_outcome: self.last.as_ref().map(|(_, outcome)| outcome.as_str()),
            reached: self.reached,
            censored: self.censored,
            refused: self.refused,
            interrupted: self.interrupted,
            fill_outcome_unidentified: self.fill_outcome_unidentified,
            fill_history_ms: self.fill_integrity.as_ref().and_then(|watermark| watermark.history_ms),
            fill_integrity_sources: self.fill_integrity.as_ref().map_or(0, |watermark| watermark.private_watermarks.len()),
            depth_level_fit: &self.depth_level_fit,
        }
    }
}

/// Return incremental booked fills and, separately, repeated history
/// timestamps for outstanding calibration labels.
pub(super) fn booked_fills(
    before: &State,
    event: &Event,
    after: &State,
    needs_history: impl Fn(&OrderKey) -> bool,
) -> mm_core::Result<(
    std::collections::BTreeMap<OrderKey, BookedFill>,
    std::collections::BTreeMap<OrderKey, BookedFill>,
)> {
    let mut fills = std::collections::BTreeMap::<OrderKey, BookedFill>::new();
    let mut history = std::collections::BTreeMap::<OrderKey, BookedFill>::new();
    mm_core::learning::for_each_committed_fill(before, event, after, |trade, previous, booked, historical| {
        let (Some(id), Some(generation)) = (booked.managed_order_id, booked.managed_order_generation) else {
            return;
        };
        let key = OrderKey { id, generation };
        let newly_attributed = previous.is_none_or(|old| {
            old.managed_order_id.is_none() || old.managed_order_generation.is_none()
        });
        let newly_timed = previous.is_some_and(|old| {
            old.execution_ms.is_none() && booked.execution_ms.is_some()
        });
        if newly_attributed || newly_timed {
            let fill = fills.entry(key).or_default();
            if newly_attributed {
                fill.lots += booked.quantity / after.config.contract.units().lot;
            }
            if let Some(execution_ms) = booked.execution_ms {
                fill.execution_ms.push(execution_ms);
            }
        } else if historical && needs_history(&key)
            && booked.symbol == trade.symbol && booked.price == trade.price
            && booked.quantity == trade.quantity && booked.side == trade.side
            && trade.native_trade_id.is_some() && booked.native_trade_id == trade.native_trade_id
            && let Some(execution_ms) = booked.execution_ms.filter(|&ms| trade.execution_ms == Some(ms))
        {
            history.entry(key).or_default().execution_ms.push(execution_ms);
        }
    })?;
    Ok((fills, history))
}

impl EntryFeedback {
    pub(super) fn needs_fill_history(&self, key: &OrderKey) -> bool {
        self.censored_keys.contains_key(key)
    }
}

/// A fill may close the generation in the same exchange millisecond. The
/// order of a fill and a different terminal outcome in that millisecond is unknown.
pub(super) fn before_terminal(execution_ms: u64, terminal_ms: u64, filled_terminal: bool) -> bool {
    execution_ms < terminal_ms || (filled_terminal && execution_ms == terminal_ms)
}

/// An accepted amendment ends its predecessor at the exchange transaction
/// time. A different fill at the same millisecond has ambiguous ordering.
pub(super) fn amendment_end_ms(state: &State, old: &OrderKey) -> Option<u64> {
    state.order_generation_commands(old.id).find_map(|intent| {
        if intent.status != CommandStatus::Confirmed
            || !matches!(&intent.command.action, Action::Amend { key, .. } if key == old)
        {
            return None;
        }
        let receipt = intent.receipt.as_ref()?;
        if receipt.outcome == ReceiptOutcome::Accepted { receipt.effective_ms } else { None }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::control::model::EntryCohort;

    #[test]
    fn retained_corrections_are_not_evicted_at_the_legacy_limit() {
        let mut feedback = EntryFeedback::default();
        for id in 0..4_097 {
            feedback.retain_censor_correction(OrderKey { id, generation: 1 }, None, None);
        }
        assert_eq!(feedback.censored_keys.len(), 4_097);
        assert!(feedback.censored_keys.contains_key(&OrderKey { id: 0, generation: 1 }));
        assert!(feedback.censored_keys.contains_key(&OrderKey { id: 4_096, generation: 1 }));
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
            censored_windows: [(
                old.clone(),
                CensoredWindow {
                    anchor_ms: 10,
                    terminal_ms: 30,
                    filled_terminal: false,
                },
            )]
            .into(),
            censored: 1,
            ..EntryFeedback::default()
        };
        let checkpoint = serde_json::to_vec(&saved).unwrap();
        let mut restored: EntryFeedback = serde_json::from_slice(&checkpoint).unwrap();

        restored.reclassify_censored_fills(&[(replacement, BookedFill {
            lots: 1,
            execution_ms: vec![20],
        })].into());
        assert_eq!(restored.censored, 1);
        assert_eq!(restored.revision, 0);
        for _ in 0..2 {
            restored.reclassify_censored_fills(&[(old.clone(), BookedFill {
                lots: 1,
                execution_ms: vec![20],
            })].into());
        }
        let cohort = &restored.cohorts[0];
        assert_eq!((cohort.accepted, cohort.censored, cohort.reached), (1, 0, 1));
        assert_eq!((restored.censored, restored.reached, restored.revision), (0, 1, 1));
        assert!(restored.censored_keys.is_empty());
    }

    /// #857 F1: real entries behind the best scored against the invariant
    /// level law Poisson(2) 1 tick behind (lots join at 4/s, each leaves
    /// at 2/s); 2 ticks behind has no law and is counted apart.
    #[test]
    fn deep_entries_score_the_invariant_level_law() {
        use mm_core::control::model::{CalibrationInformation, DepthLevelEvidence, QueueRemovalEvidence, QueueRemovalLaw};
        let queue = QueueRemovalLaw {
            per_lot_second: [0.01; 2],
            ahead_odds: 1.0,
            evidence: QueueRemovalEvidence {
                entry_cohorts: std::sync::Arc::from(Vec::new()),
                removed_lots: [10.0; 2], lot_seconds: [1000.0; 2], added_lots: [10.0; 2], level_seconds: [1000.0; 2],
                depth: vec![
                    DepthLevelEvidence { removed_lots: [200.0; 2], lot_seconds: [100.0; 2], added_lots: [400.0; 2], level_seconds: [100.0; 2] },
                    DepthLevelEvidence::default(),
                ],
                reached_generations: 0, unreached_generations: 0, informative_generations: 0,
                odds_score: 0.0, odds_information: 0.0,
                information: CalibrationInformation {
                    prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0, forgetting_per_second: 0.0, labels: 0,
                },
            },
        };
        let mut fit = DepthFitGroup::default();
        fit.observe(Some(&queue), 0, 1, Some(2));
        fit.observe(Some(&queue), 1, 1, Some(5));
        fit.observe(Some(&queue), 0, 2, Some(3));
        fit.observe(None, 0, 1, Some(3));
        assert_eq!(fit.without_law, 2);
        let cell = &fit.distances[0];
        assert_eq!(cell.levels, 2);
        assert!((cell.residual - 3.0).abs() < 1e-12);
        assert!((cell.pearson - 4.5).abs() < 1e-12);
        // ln p(2) + ln p(5) under Poisson(2).
        let expected = (2.0 * 2f64.ln() - 2.0 - 2f64.ln()) + (5.0 * 2f64.ln() - 2.0 - 120f64.ln());
        assert!((cell.log_score - expected).abs() < 1e-9);
    }
}

pub(super) mod generation_index {
    use super::OrderKey;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub(in crate::model_lifecycle::learner) fn serialize<T: Serialize, S: Serializer>(
        map: &BTreeMap<OrderKey, T>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map.iter())
    }

    pub(in crate::model_lifecycle::learner) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<OrderKey, T>, D::Error> {
        let mut map = BTreeMap::new();
        for (key, value) in Vec::<(OrderKey, T)>::deserialize(d)? {
            if map.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("duplicate calibration generation"));
            }
        }
        Ok(map)
    }
}
