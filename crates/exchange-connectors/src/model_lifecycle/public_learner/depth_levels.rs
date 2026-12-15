//! The number of book levels of the depth imbalance covariate (final design
//! §3, §7: no fixed count), chosen on prospective evidence.
//!
//! Every level count L the book covers on both sides is a candidate. A full
//! Hawkes fit per L is beyond a 2 vCPU host, so the selection compares the
//! counts under one declared approximation: the excitation is the one of
//! the law in force (λ = baseline + excitation, the excitation from the
//! trainer's memory at its frozen parameters), and each count has its own
//! baseline weights (intercept, slope on its imbalance) per channel, learned
//! on the Learner's background thread from the records as they come. Each
//! record is scored by every count before its weights take it (a
//! predict-then-update score): the exposure since the previous record at
//! the previous record's imbalance, and the trade, if any, at its channel.
//! The excitation's integral is the same for every count and cancels from
//! their differences. A count's differences against the count in force
//! accumulate (`model::ScoreGain`, aged at the market law's learned
//! forgetting rate) until a gain is positive beyond its standard error:
//! that count comes in force and the evidence starts over. The approximation
//! only chooses the count: the next full fit (on a window collected with the
//! new covariate) estimates the excitation again with it.
//!
//! The candidates are only kept while the host's memory admits them: under
//! a shortage the largest counts leave first (`dropped`). Nothing here runs
//! on the Core's hot path.

use super::*;
use mm_core::control::model::ScoreGain;
use std::collections::BTreeMap;

/// One candidate count's baseline weights per channel and their
/// accumulated Gauss–Newton information (symmetric 2 × 2: a, b, c).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    weights: Vec<[f64; 2]>,
    information: Vec<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct DepthLevels {
    /// The level count in force.
    pub in_force: usize,
    candidates: BTreeMap<usize, Candidate>,
    /// Per count other than the one in force, its accumulated gain over it.
    pub gains: BTreeMap<usize, ScoreGain>,
    /// Counts dropped under a memory shortage, and counts a record did not
    /// cover (no longer candidates).
    pub dropped: Vec<usize>,
    pub uncovered: u64,
    /// The previous record's model time and imbalances, within one run.
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<(f64, Vec<Option<f64>>)>,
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
            uncovered: 0, previous: None, changes: 0, changed_ns: None,
        }
    }
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 { 1.0 / (1.0 + (-x).exp()) } else { let e = x.exp(); e / (1.0 + e) }
}

impl DepthLevels {
    /// The candidates the selection holds now.
    pub(crate) fn candidates(&self) -> usize {
        self.candidates.len()
    }

    /// A coverage break: the next record opens a new run.
    pub(crate) fn interrupt(&mut self) {
        self.previous = None;
    }

    /// One accepted record at model time `time` (receipt `receive_ns`) with
    /// the imbalance at every covered count, a trade on `channel` if any,
    /// under the trainer's frozen `parameters` and its memory before this
    /// record (`memory`, at the features in force `features`). Returns the
    /// count that comes in force, if one does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe(
        &mut self, time: f64, receive_ns: u64, imbalances: &[Option<f64>], channel: Option<usize>,
        parameters: &Parameters, memory: Option<&mm_core::joint::hawkes::Memory>, features: &[f64],
        forgetting_per_second: f64,
    ) -> Result<Option<usize>> {
        let channels = parameters.channels.len();
        // Candidates: every count covered so far; one a record does not
        // cover leaves.
        // A count is a covariate only if the Core book supplies it at every
        // record: one a record does not cover leaves for good (it would
        // degrade the Trader's market memory, `MarketState::observe_book`),
        // even the count in force. A wider book after the next snapshot
        // does not bring it back.
        let covered = imbalances.len();
        let uncovered: Vec<usize> = self.candidates.keys().copied().filter(|&levels| levels > covered)
            .chain((self.in_force > covered && !self.candidates.contains_key(&self.in_force)).then_some(self.in_force))
            .collect();
        for levels in &uncovered {
            self.candidates.remove(levels);
            self.gains.remove(levels);
            if !self.dropped.contains(levels) {
                self.dropped.push(*levels);
            }
        }
        self.uncovered = self.uncovered.saturating_add(uncovered.len() as u64);
        // The count in force left: the covered count with the largest
        // accumulated gain over it comes in force, else the largest covered
        // count still a candidate, else one level (always covered when any
        // level is). The evidence starts over, as at any change.
        if covered > 0 && self.in_force > covered {
            let next = self.gains.iter().filter(|(levels, _)| **levels <= covered)
                .max_by(|a, b| a.1.sum.total_cmp(&b.1.sum)).map(|(levels, _)| *levels)
                .or_else(|| self.candidates.keys().rev().copied().find(|&levels| levels <= covered))
                .unwrap_or(1);
            self.in_force = next;
            self.gains.clear();
            self.changes = self.changes.saturating_add(1);
            self.changed_ns = Some(receive_ns);
            self.previous = Some((time, imbalances.to_vec()));
            return Ok(Some(next));
        }
        for levels in 1..=covered {
            if self.dropped.contains(&levels) || self.candidates.contains_key(&levels) {
                continue;
            }
            let weights = parameters.channels.iter().map(|channel| {
                [channel.weights.first().copied().unwrap_or(0.0), channel.weights.get(1).copied().unwrap_or(0.0)]
            }).collect();
            self.candidates.insert(levels, Candidate { weights, information: vec![[0.0; 3]; channels] });
        }
        // Under a memory shortage the largest counts leave first.
        while self.candidates.len() > 1 && super::official_mark::memory_short() {
            let Some(&largest) = self.candidates.keys().rev().find(|&&levels| levels != self.in_force) else { break };
            self.candidates.remove(&largest);
            self.gains.remove(&largest);
            self.dropped.push(largest);
        }
        let previous = self.previous.replace((time, imbalances.to_vec()));
        let Some((then, held)) = previous else { return Ok(None) };
        let seconds = time - then;
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Ok(None);
        }
        // The excitation of each channel at this record, from the trainer's
        // memory advanced to it: the rate less the baseline at the features
        // in force.
        let excitation: Option<Vec<f64>> = match (memory, channel) {
            (Some(memory), Some(_)) if memory.time <= time => {
                let mut memory = memory.clone();
                memory.advance(parameters, time)?;
                let rates = memory.rates(parameters, features)?;
                let baseline = parameters.baseline(features)?;
                Some(rates.iter().zip(&baseline).map(|(rate, base)| (rate - base).max(0.0)).collect())
            }
            (_, Some(_)) => return Ok(None),
            (_, None) => None,
        };
        let mut scores = BTreeMap::new();
        for (&levels, candidate) in &mut self.candidates {
            let Some(Some(x)) = held.get(levels - 1).copied() else { continue };
            let z = [1.0, x];
            let mut score = 0.0;
            for (index, channel_law) in parameters.channels.iter().enumerate() {
                let w = candidate.weights[index];
                let s = sigmoid(w[0] + w[1] * x);
                let base = channel_law.cap * s;
                let slope = channel_law.cap * s * (1.0 - s);
                let excited = excitation.as_ref().map_or(0.0, |rates| rates[index]);
                let rate = base + excited;
                score -= seconds * base;
                let mut gradient = [-seconds * slope * z[0], -seconds * slope * z[1]];
                if channel == Some(index) {
                    if !(rate > 0.0) {
                        continue;
                    }
                    score += rate.ln();
                    gradient[0] += slope * z[0] / rate;
                    gradient[1] += slope * z[1] / rate;
                }
                // Gauss–Newton information of the exposure: Δt (∂λ)(∂λ)ᵀ/λ.
                if rate > 0.0 {
                    let scale = seconds * slope * slope / rate;
                    let information = &mut candidate.information[index];
                    information[0] += scale;
                    information[1] += scale * x;
                    information[2] += scale * x * x;
                }
                // The weights take the record after it was scored.
                let [a, b, c] = candidate.information[index];
                let determinant = a * c - b * b;
                if determinant > 0.0 && determinant.is_finite() {
                    let step = [(c * gradient[0] - b * gradient[1]) / determinant, (a * gradient[1] - b * gradient[0]) / determinant];
                    if step.iter().all(|value| value.is_finite()) {
                        candidate.weights[index] = [w[0] + step[0], w[1] + step[1]];
                    }
                }
            }
            scores.insert(levels, score);
        }
        let Some(&in_force) = scores.get(&self.in_force) else { return Ok(None) };
        for (&levels, &score) in &scores {
            if levels != self.in_force && (score - in_force).is_finite() {
                self.gains.entry(levels).or_default().add(receive_ns, score - in_force, forgetting_per_second);
            }
        }
        let leading = self.gains.iter().filter(|(_, gain)| gain.established())
            .max_by(|a, b| a.1.sum.total_cmp(&b.1.sum)).map(|(levels, _)| *levels);
        if let Some(levels) = leading {
            self.in_force = levels;
            self.gains.clear();
            self.changes = self.changes.saturating_add(1);
            self.changed_ns = Some(receive_ns);
            return Ok(Some(levels));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::joint::hawkes::{Channel, EventKind, MarkLaw};

    fn law() -> Parameters {
        let marks = MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0, fit_events: 2.0, fit_tail_events: 1.0 };
        let channel = |kind| Channel { kind, cap: 10.0, weights: vec![0.0, 0.0], mark_scale: 1.0, marks: marks.clone() };
        Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0], vec![0.0]], vec![vec![0.0], vec![0.0]]],
            channels: vec![channel(EventKind::ConsumeAsk), channel(EventKind::ConsumeBid)],
        }
    }

    /// Trades come on the ask channel only when the imbalance at two levels
    /// is high: the count of two levels learns the dependence and its
    /// prospective gain over the one level in force is established.
    #[test]
    fn the_level_count_that_predicts_comes_in_force() {
        let parameters = law();
        let memory = mm_core::joint::hawkes::Memory::empty(&parameters, 0.0).unwrap();
        let mut levels = DepthLevels::default();
        let mut changed = None;
        for step in 0..4000u64 {
            let high = step % 2 == 0;
            let two = if high { 0.9 } else { -0.9 };
            let imbalances = [Some(0.0), Some(two)];
            let channel = (step % 2 == 1 && step % 4 == 1).then_some(0);
            let time = step as f64 * 0.1;
            if let Some(count) = levels.observe(time, step * 100_000_000, &imbalances, channel,
                &parameters, Some(&memory), &[1.0, 0.0], 0.0).unwrap()
            {
                changed = Some(count);
                break;
            }
        }
        assert_eq!(changed, Some(2));
        assert_eq!(levels.in_force, 2);
        assert!(levels.gains.is_empty());
    }
}
