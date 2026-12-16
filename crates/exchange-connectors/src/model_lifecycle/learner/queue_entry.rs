use super::{Event, State, external_lots};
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
    offset: Option<i64>,
    amend: bool,
    counted: bool,
    // Reconsider a refused expansion only with a larger budget. Geometric
    // growth bounds all failed work for this one effect by twice its peak.
    #[serde(skip)]
    next_bridge_terms: u64,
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    decision_fill_history_ms: Option<[u64; 2]>,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    history_batch_receive_ns: Option<u64>,
    /// The covered book's level at real entries behind the best against
    /// the model's invariant level law there (#857 F1).
    depth_level_fit: DepthLevelFit,
}

/// The declared hypothesis of the release's deep reactions, scored on the
/// real book (`market_events::untracked_level`): a level d ticks behind
/// the best that the model state does not follow is taken at the invariant
/// law Poisson(λ_d), λ_d = α_d/κ_d of its frozen-distance depth law
/// (`QueueRemovalLaw::invariant_level_mean`), independent of the followed
/// state. The external lots k the covered book shows at a price behind the
/// best (own resting lots there excluded) are compared with λ_d of the
/// model in force, per distance (`DepthFitGroup`), in two groups reported
/// apart:
/// - `cuts`: at every decision cut, each identified distance on both
///   sides behind the external best that the covered book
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

/// Score at exact d, then sum by dyadic band [lower, 2 * lower) on both sides. The
/// scored levels, Σ(k − λ) (bias), Pearson's Σ(k − λ)²/λ (≈ levels under
/// the law; much larger: over-dispersed or dependent), the log score
/// Σ ln p_λ(k) and the levels impossible under it (k > 0 at λ = 0); levels
/// whose distance has no invariant law (or no model or covered price)
/// apart.
#[derive(Clone, Default, Serialize, Deserialize)]
struct DepthFitGroup {
    by_lower_tick: std::collections::BTreeMap<u64, DepthLevelFitCell>,
    budget_refusals: u64,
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

/// ln(k!) via Lanczos ln Γ(k+1), for the depth diagnostic's Poisson log score.
fn log_factorial(k: f64) -> f64 {
    const COEFFICIENTS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let z = (k + 1.0) - 1.0;
    let mut sum = COEFFICIENTS[0];
    for (i, coefficient) in COEFFICIENTS.iter().enumerate().skip(1) {
        sum += coefficient / (z + i as f64);
    }
    let t = z + 7.5;
    let lead = (z + 0.5) * t.ln();
    0.5 * (2.0 * std::f64::consts::PI).ln() + lead - t + sum.ln()
}

impl DepthFitGroup {
    /// One level `distance` ticks behind the best on `side` (0 bid, 1 ask)
    /// with `lots` external lots displayed.
    fn observe(&mut self, queue: Option<&mm_core::control::model::QueueRemovalLaw>, side: usize, distance: u64, lots: Option<i64>, budget: usize) {
        let mean = queue.and_then(|q| q.invariant_level_mean(side, distance).ok());
        self.observe_mean(mean, distance, lots, budget);
    }

    fn observe_mean(&mut self, mean: Option<f64>, distance: u64, lots: Option<i64>, budget: usize) {
        let (Some(mean), Some(lots)) = (mean, lots.and_then(|n| u64::try_from(n).ok())) else {
            self.without_law = self.without_law.saturating_add(1);
            return;
        };
        let Some(power) = distance.checked_ilog2() else {
            self.without_law = self.without_law.saturating_add(1);
            return;
        };
        let lower = 1u64 << power;
        if self.by_lower_tick.len() >= budget / size_of::<(u64, DepthLevelFitCell)>()
            && !self.by_lower_tick.contains_key(&lower)
        {
            self.budget_refusals = self.budget_refusals.saturating_add(1);
            return;
        }
        let cell = self.by_lower_tick.entry(lower).or_default();
        cell.levels = cell.levels.saturating_add(1);
        let k = lots as f64;
        let residual = k - mean;
        cell.residual += residual;
        if mean == 0.0 {
            if lots > 0 {
                cell.impossible = cell.impossible.saturating_add(1);
            }
            return;
        }
        cell.pearson += residual * residual / mean;
        cell.log_score += k * mean.ln() - mean - log_factorial(k);
    }
}

impl DepthLevelFit {
    /// Every published passive retreat distance behind the best at a decision cut
    /// on each side (`cuts`). A price outside the
    /// covered book ends its side; without an external touch, a model or a
    /// depth law nothing is scored.
    fn observe_cut(&mut self, decided: &State) {
        let Some(queue) = decided.model.as_deref().and_then(|model| model.execution.queue_removal.as_ref()) else { return };
        let Ok(touch) = decided.external_touch() else { return };
        let units = decided.config.contract.units();
        let budget = decided.calibration_index_budget_bytes() as usize;
        for (index, sign) in [(0_usize, 1_i8), (1, -1)] {
            let best = if sign > 0 { touch.bid_ticks } else { touch.ask_ticks };
            for point in &queue.evidence.depth[index] {
                let distance = point.distance;
                let Some(price) = i64::try_from(distance).ok()
                    .and_then(|distance| if sign > 0 { best.checked_sub(distance) } else { best.checked_add(distance) })
                    .filter(|price| *price > 0)
                else { break };
                let Some(atoms) = price.checked_mul(units.tick) else { break };
                let Some(raw) = covered_depth_lots(&decided.book, sign, atoms, units.lot) else { break };
                let lots = external_lots(decided, sign, atoms, raw);
                self.cuts.observe_mean(point.invariant_mean().ok(), distance, lots, budget);

            }
        }
    }

    /// The level of a Post or Amend decided behind the best (`entries`).
    fn observe_entry(&mut self, queue: Option<&mm_core::control::model::QueueRemovalLaw>, side: usize, distance: u64, lots: Option<i64>, budget: usize) {
        self.entries.observe(queue, side, distance, lots, budget);
    }
}

type CohortKey = (i8, i64, i64, bool);

#[derive(Clone, Copy, Serialize, Deserialize)]
struct CensoredAnchor {
    anchor_ms: u64,
    first_fill_ms: Option<u64>,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    history_ms: Option<[u64; 2]>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CensoredWindow {
    anchor_ms: u64,
    terminal_ms: u64,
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
    pub(super) fn trim_depth_fit(&mut self, budget: usize) {
        let limit = budget / size_of::<(u64, DepthLevelFitCell)>();
        let fit = &mut self.depth_level_fit;
        for group in [&mut fit.cuts, &mut fit.entries] {
            while group.by_lower_tick.len() > limit {
                group.by_lower_tick.pop_last();
                group.budget_refusals = group.budget_refusals.saturating_add(1);
            }
        }
    }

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
        if matches!(event, Event::ClockDiscontinuity { .. }) || after.clock_ns < before.clock_ns {
            // Reconciliation can extend a previously certified exchange-time
            // interval only after validating the new private cursors.
            self.interrupt();
            return;
        }
        if let Event::Reconciliation(snapshot) | Event::ResumeReconciliation(snapshot) = event {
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
                // Bind the label to the same observation used by the
                // decision. A newer native touch replaces both L2 ladders
                // for pricing; never fit it against the superseded size.
                let coordinates = decision_cut.and_then(|cut| {
                    let scope = cut.depth_evidence(record.decision.now_ns);
                    if !scope.usable() { return None; }
                    let s = usize::from(side < 0);
                    let atoms = price.checked_mul(units.tick)?;
                    let (best,depth) = if scope.ladder(s) {
                        let top = cut.external_touch().ok()?;
                        let raw = covered_depth_lots(&cut.book, side, atoms, units.lot)?;
                        ([top.bid_ticks,top.ask_ticks][s],external_lots(cut, side, atoms, raw)?)
                    } else {
                        let ticker = cut.economic_bbo_at(record.decision.now_ns).ok()??;
                        let best = [ticker.bid,ticker.ask][s];
                        if units.tick <= 0 || best % units.tick != 0 { return None; }
                        let improves = if side > 0 { atoms > best } else { atoms < best };
                        let depth = if improves {
                            0
                        } else {
                            if atoms != best { return None; }
                            let size = [ticker.bid_quantity,ticker.ask_quantity][s];
                            if units.lot <= 0 || size <= 0 || size % units.lot != 0 { return None; }
                            external_lots(cut, side, atoms, size / units.lot)?
                        };
                        (best / units.tick,depth)
                    };
                    let offset = price.checked_sub(best)?.checked_mul(i64::from(side))?;
                    Some((depth,offset))
                });
                let (depth,offset) = coordinates.unzip();
                if let Some(behind) = offset.filter(|&offset| offset < 0) {
                    let queue = decision_cut.and_then(|cut| cut.model.as_deref()).and_then(|model| model.execution.queue_removal.as_ref());
                    self.depth_level_fit.observe_entry(queue, usize::from(side < 0), behind.unsigned_abs(), depth, after.calibration_index_budget_bytes() as usize);
                }
                self.open.push(Entry {
                    amend: matches!(command.action, Action::Amend { .. }), offset, counted: false, bridge: None, next_bridge_terms: 0,
                    command_id: command.id, key, side, price, decision_ns: record.decision.now_ns,
                    decision_depth: depth, attempted_ns: None, sent_ns: None, answer_ns: None,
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
                entry.next_bridge_terms = 0;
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
            // Once the continuous print cursor has closed the entry
            // window, this effect's historical law is immutable. Expand
            // a compact fall only once, under both CPU and memory limits.
            let term_bytes = (estimated_vector_bytes::<(i64, f64)>(1)
                + 4 * std::mem::size_of::<usize>()) * 2 * RETAINED_COPY_FACTOR;
            let max_terms = after.model.as_ref().and_then(|m| m.queue_filter_budget)
                .map_or(0, |b| b.work.min(b.states)).min((bridge_headroom / term_bytes) as u64);
            let bridge = active.and_then(|o| o.queue_track.as_ref())
                .filter(|t| mature && t.effective_ms == effect
                    && (revised || entry.bridge.is_none())
                    && entry.decision_depth.is_some() && entry.offset.is_some()
                    && max_terms >= entry.next_bridge_terms
                    && t.entry_covered(after.execution.continuous_prints))
                .and_then(|t| {
                    let law = t.entry_distribution(max_terms);
                    if law.is_none() {
                        entry.next_bridge_terms = max_terms.saturating_mul(2).max(1);
                    }
                    law
                }).filter(|law| {
                    let added = law.atoms().len().saturating_mul(term_bytes);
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
            let bridge_changed = bridge.is_some();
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
                    entry.bridge = Some(law);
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
            let outcome = if !accepted && (intent.status == CommandStatus::Abandoned
                || intent.status == CommandStatus::Rejected && !super::venue_write(intent.attempted_ns,intent.sent_ns)) {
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

// The full bridge distributions belong to the learner and model.
// A control response has a fixed wire limit regardless of the number
// of generations, depth keys or possible queue positions.
#[derive(Default, Serialize)]
struct CohortTotals {
    side: i8,
    amend: bool,
    distinct_cohorts: usize,
    bridge_atoms: usize,
    observed: u64,
    accepted: u64,
    reached: u64,
    censored: u64,
}

#[derive(Serialize)]
pub(super) struct EntryFeedbackStatus<'a> {
    revision: u64,
    cohort_totals: [CohortTotals; 4],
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
        let mut cohort_totals = std::array::from_fn(|i| CohortTotals {
            side: if i < 2 { 1 } else { -1 },
            amend: i % 2 != 0,
            ..CohortTotals::default()
        });
        for c in &self.cohorts {
            let group = &mut cohort_totals[2 * usize::from(c.side < 0) + usize::from(c.amend)];
            group.distinct_cohorts += 1;
            group.bridge_atoms = group.bridge_atoms.saturating_add(c.bridge_mass.len());
            group.observed = group.observed.saturating_add(c.observed);
            group.accepted = group.accepted.saturating_add(c.accepted);
            group.reached = group.reached.saturating_add(c.reached);
            group.censored = group.censored.saturating_add(c.censored);
        }
        EntryFeedbackStatus {
            revision: self.revision,
            cohort_totals,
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
    rows: &[mm_core::learning::CommittedFill<'_>],
    after: &State,
    needs_history: impl Fn(&OrderKey) -> bool,
) -> (
    std::collections::BTreeMap<OrderKey, BookedFill>,
    std::collections::BTreeMap<OrderKey, BookedFill>,
) {
    let mut fills = std::collections::BTreeMap::<OrderKey, BookedFill>::new();
    let mut history = std::collections::BTreeMap::<OrderKey, BookedFill>::new();
    for row in rows {
        let (trade, previous, booked) = (row.reported, row.previous.as_deref(), row.booked.as_ref());
        let (Some(id), Some(generation)) = (booked.managed_order_id, booked.managed_order_generation) else {
            continue;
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
        } else if row.historical && needs_history(&key)
            && booked.symbol == trade.symbol && booked.price == trade.price
            && booked.quantity == trade.quantity && booked.side == trade.side
            && trade.native_trade_id.is_some() && booked.native_trade_id == trade.native_trade_id
            && let Some(execution_ms) = booked.execution_ms.filter(|&ms| trade.execution_ms == Some(ms))
        {
            history.entry(key).or_default().execution_ms.push(execution_ms);
        }
    }
    (fills, history)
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
