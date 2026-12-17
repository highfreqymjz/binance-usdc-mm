//! Compare depth covariates on the same covered packets. Each challenger
//! starts at the trainer's pre-receipt state, then learns independently.
//! Commit paired likelihood differences only after a packet closes.
use super::*;
use mm_core::control::model::ScoreGain;
use std::collections::BTreeMap;

type Samples = BTreeMap<usize, Option<f64>>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    score: ProspectiveScore,
    learned: Parameters,
    scored_through: f64,
    previous_difference: f64,
    open_gain: f64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct DepthLevels {
    pub in_force: usize,
    #[serde(rename = "hawkes_candidates")]
    candidates: BTreeMap<usize, Candidate>,
    #[serde(rename = "hawkes_gains")]
    pub gains: BTreeMap<usize, ScoreGain>,
    pub dropped: Vec<usize>,
    pub uncovered: u64,
    #[serde(default)]
    last_endpoint: Option<(f64, u64)>,
    /// Times the count in force changed, and the receipt of the last
    /// change: from it until a fit with the new count is adopted the law
    /// in force stays published, frozen, while a new window collects.
    pub changes: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub changed_ns: Option<u64>,
}

impl Default for DepthLevels {
    /// The first count is one level: the coarsest the book always covers.
    fn default() -> Self {
        Self {
            in_force: 1, candidates: BTreeMap::new(), gains: BTreeMap::new(), dropped: Vec::new(),
            uncovered: 0, last_endpoint: None,
            changes: 0, changed_ns: None,
        }
    }
}

impl DepthLevels {
    /// The candidates the selection holds now.
    pub(crate) fn candidates(&self) -> usize {
        self.candidates.len() + usize::from(self.last_endpoint.is_some())
    }

    /// A coverage break: the next record opens a new run.
    pub(crate) fn interrupt(&mut self) {
        self.last_endpoint = None;
        self.candidates.clear();
    }

    pub(super) fn switch(&mut self, levels: usize, receive_ns: u64) {
        self.in_force = levels;
        self.reset_fit();
        self.changes = self.changes.saturating_add(1);
        self.changed_ns = Some(receive_ns);
    }

    /// A receipt refused solely for insufficient depth cannot enter
    /// observe(). Use its coverage to choose the next training window.
    pub(super) fn shorten(&self, samples: &Samples) -> Option<usize> {
        let observable = |n: usize| n < self.in_force && samples.get(&n).is_some_and(Option::is_some);
        let levels = self.gains.iter().filter(|(n,_)| observable(**n))
            .max_by(|a,b| a.1.sum.total_cmp(&b.1.sum)).map(|(&n,_)| n)
            .or_else(|| samples.keys().rev().copied().find(|&n| observable(n)))?;
        Some(levels)
    }

    /// A newly adopted fit can have different caps and channel identities.
    /// Its challengers need a new common baseline and paired evidence.
    pub(super) fn reset_fit(&mut self) {
        self.interrupt();
        self.gains.clear();
        self.dropped.clear();
    }

    pub(super) fn observe(
        &mut self, record: &PublicEvent, ordinal: u64, watermark: u64, samples: &Samples,
        parameters: &Parameters, trainer: &ProspectiveScore,
    ) -> Result<Option<usize>> {
        let stats = &trainer.filter.stats;
        if stats.unsupported_events != 0 || trainer.failure.is_some() {
            self.interrupt();
            return Ok(None);
        }
        let previous = self.last_endpoint.replace((record.end, record.receive_ns));
        let short = super::official_mark::memory_short();
        if short {
            self.dropped = self.candidates.keys().copied().collect();
            self.candidates.clear();
            self.gains.clear();
            return Ok(None);
        }
        self.dropped.clear();
        let active = stats.log_likelihood();
        if !active.is_finite() {
            return Err("nonfinite reference depth likelihood".into());
        }
        let mut closed_packet = false;
        let before = self.candidates.len();
        self.candidates.retain(|level, _| samples.get(level).is_some_and(Option::is_some));
        self.uncovered = self.uncovered.saturating_add((before - self.candidates.len()) as u64);
        self.gains.retain(|level, _| samples.get(level).is_some_and(Option::is_some));
        for (&level, &value) in samples {
            let Some(x) = value else { continue };
            if level == self.in_force || !level.is_power_of_two() { continue; }
            let candidate = self.candidates.entry(level).or_insert_with(|| Candidate {
                score: trainer.clone(),
                learned: parameters.clone(),
                scored_through: record.end,
                previous_difference: 0.,
                open_gain: 0.,
            });
            let other = &candidate.score.filter.stats;
            if let Some((end, receipt)) = previous
                && record.end > end && end > candidate.scored_through
                && stats.time == Some(end) && !stats.at_initial_boundary
                && stats.memory.is_some() && other.time == stats.time
                && other.current_packet_size == stats.current_packet_size
            {
                let difference = other.log_likelihood() - active;
                let dt = end - candidate.scored_through;
                let discount = (-stats.estimator.forgetting.rate * dt).exp();
                candidate.open_gain = discount * candidate.open_gain + (difference - candidate.previous_difference);
                candidate.scored_through = end;
                candidate.previous_difference = difference;
                if !candidate.open_gain.is_finite() {
                    return Err("nonfinite paired depth log score".into());
                }
                if stats.current_packet_size != 0 {
                    closed_packet = true;
                    self.gains.entry(level).or_default().add(
                        receipt, std::mem::take(&mut candidate.open_gain), stats.estimator.forgetting.rate,
                    );
                }
            }
            let mut event = record.clone();
            event.covariates = [x];
            candidate.score.observe(&event, None, ordinal, watermark, &mut candidate.learned);
            let observed = &candidate.score.filter.stats;
            if candidate.score.failure.is_some() || observed.unsupported_events != 0
                || observed.memory.is_none() || observed.time != Some(record.end)
            {
                self.candidates.remove(&level);
                self.gains.remove(&level);
            }
        }
        if !closed_packet { return Ok(None); }
        Ok(self.gains.iter().filter(|(level, gain)| self.candidates.contains_key(*level)
            && gain.supports_depth_change(self.candidates()))
            .max_by(|a,b| a.1.sum.total_cmp(&b.1.sum)).map(|(&level,_)| level))
    }
}
