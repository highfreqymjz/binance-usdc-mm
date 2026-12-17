//! Prospective record of the selection rule on matured public paths.
//!
//! A valuation mixes a few overlapping windows and the search keeps the
//! largest estimate, so a positive estimate alone carries the selection
//! bias of that maximum. The decision taken at the cut where a path
//! origin opened is therefore frozen with that origin. Once the path has
//! matured, a later valuation of the same passive slot reads this path's
//! own paired utility, which the frozen decision never saw. A slot may
//! add risk only while that out-of-sample record is positive.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One class per passive touch offset. A structural slot names a
/// different price at every cut and inherits the class of its price.
pub(crate) const CLASSES: usize = super::BASE;
/// Outcomes one decision can report. The rest are read again at the
/// next cut, oldest origin first.
pub const REPORT: usize = 32;

/// The estimated best single opening Post at an origin cut.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub at: u64,
    pub side: u8,
    pub slot: u8,
    pub lots: i64,
    /// Estimated paired utility gain over wealth, times 1e12.
    pub gain_pico: i64,
}

/// The paired utility of a frozen intent on its own matured path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub at: u64,
    pub span_ns: u64,
    /// ALWAYS: the Post valued on every matured origin, whatever was
    /// estimated there. FROZEN: the frozen intent of this origin. FRONT:
    /// the same Post with no queue ahead on arrival, the value a FIFO
    /// rank can add at most.
    pub kind: u8,
    pub side: u8,
    pub slot: u8,
    pub lots: i64,
    /// Per lot, over wealth, times 1e15.
    pub per_lot_femto: i64,
}

pub const ALWAYS: u8 = 0;
pub const FROZEN: u8 = 1;
pub const FRONT: u8 = 2;

#[derive(Debug, Clone, Copy, Default)]
struct Record {
    scored: u64,
    // Windows whose start is no earlier than the end of the previous
    // counted one. Overlapping windows share price moves.
    disjoint: u64,
    frontier: u64,
    mean: f64,
    scatter: f64,
    predicted: f64,
}

impl Record {
    fn observe(&mut self, outcome: &Outcome, predicted: f64) {
        let x = outcome.per_lot_femto as f64 * 1e-15;
        self.scored += 1;
        let delta = x - self.mean;
        self.mean += delta / self.scored as f64;
        self.scatter += delta * (x - self.mean);
        self.predicted += (predicted - self.predicted) / self.scored as f64;
        if outcome.at >= self.frontier {
            self.disjoint += 1;
            self.frontier = outcome.at.saturating_add(outcome.span_ns);
        }
    }
    // Mean less the Student deviate of the same tail as z, in standard
    // errors of the mean over disjoint windows. The variance is itself
    // estimated from those windows, so a few of them prove very little.
    fn lower(&self, z: f64) -> Option<f64> {
        if self.disjoint < 2 || self.scored < 2 { return None; }
        let variance = self.scatter / (self.scored - 1) as f64;
        let deviate = student(z, (self.disjoint - 1) as f64);
        let bound = self.mean - deviate * (variance / self.disjoint as f64).sqrt();
        bound.is_finite().then_some(bound)
    }
}

// Cornish-Fisher expansion of the Student quantile at the normal deviate
// z with v degrees of freedom, through order v^-3. It tends to z.
fn student(z: f64, v: f64) -> f64 {
    let (z2, z3) = (z * z, z * z * z);
    z + (z3 + z) / (4. * v)
        + (5. * z3 * z2 + 16. * z3 + 3. * z) / (96. * v * v)
        + (3. * z3 * z2 * z2 + 19. * z3 * z2 + 17. * z3 - 15. * z) / (384. * v * v * v)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Prospects {
    pending: BTreeMap<u64, Intent>,
    classes: [Record; CLASSES],
    // Every matured origin, by side. The comparison for the frozen record.
    // Indexed by ALWAYS and FRONT (as 1), then side.
    always: [[[Record; CLASSES]; 2]; 2],
    watermark: [[[u64; CLASSES]; 2]; 2],
    intents: u64,
    expired: u64,
}

impl Prospects {
    pub(super) fn pending(&self, at: u64) -> Option<Intent> {
        self.pending.get(&at).copied()
    }
    pub(super) fn freeze(&mut self, intent: Intent, capacity: usize) {
        if usize::from(intent.slot) >= CLASSES || intent.lots <= 0 || self.pending.contains_key(&intent.at) {
            return;
        }
        self.pending.insert(intent.at, intent);
        self.intents += 1;
        // An origin which left the history unscored can never be scored.
        while self.pending.len() > capacity {
            self.pending.pop_first();
            self.expired += 1;
        }
    }
    pub(super) fn unread(&self, kind: u8, at: u64, side: usize, slot: usize) -> bool {
        self.watermark.get(usize::from(kind == FRONT)).and_then(|w| w.get(side)).and_then(|w| w.get(slot))
            .is_some_and(|&seen| at > seen)
    }
    pub(super) fn score(&mut self, outcome: &Outcome) {
        if outcome.kind != FROZEN {
            let (table, side, slot) = (usize::from(outcome.kind == FRONT), usize::from(outcome.side), usize::from(outcome.slot));
            if outcome.lots > 0 && self.unread(outcome.kind, outcome.at, side, slot) {
                self.watermark[table][side][slot] = outcome.at;
                self.always[table][side][slot].observe(outcome, 0.);
            }
            return;
        }
        let Some(intent) = self.pending.get(&outcome.at).copied() else { return };
        if intent.slot != outcome.slot || intent.side != outcome.side || outcome.lots <= 0 { return; }
        self.pending.remove(&outcome.at);
        let predicted = intent.gain_pico as f64 * 1e-12 / intent.lots as f64;
        self.classes[usize::from(intent.slot)].observe(outcome, predicted);
    }
    // The alternatives compared are the recorded classes and the empty
    // action. A Gaussian mean pays ln K nats at sqrt(2 ln K) deviations.
    fn deviations(&self) -> f64 {
        let compared = self.classes.iter().filter(|c| c.scored > 0).count() + 1;
        (2. * (compared as f64).ln()).sqrt()
    }
    pub(super) fn qualified(&self, slot: usize) -> bool {
        let z = self.deviations();
        self.classes.get(slot).and_then(|c| c.lower(z)).is_some_and(|bound| bound > 0.)
    }
    pub(super) fn metrics(&self, out: &mut Vec<(&'static str, i128)>) {
        const NAMES: [[&str; 6]; CLASSES] = [
            ["prospect_scored_0", "prospect_disjoint_0", "prospect_mean_femto_0", "prospect_lower_femto_0", "prospect_predicted_femto_0", "prospect_qualified_0"],
            ["prospect_scored_1", "prospect_disjoint_1", "prospect_mean_femto_1", "prospect_lower_femto_1", "prospect_predicted_femto_1", "prospect_qualified_1"],
            ["prospect_scored_2", "prospect_disjoint_2", "prospect_mean_femto_2", "prospect_lower_femto_2", "prospect_predicted_femto_2", "prospect_qualified_2"],
            ["prospect_scored_3", "prospect_disjoint_3", "prospect_mean_femto_3", "prospect_lower_femto_3", "prospect_predicted_femto_3", "prospect_qualified_3"],
            ["prospect_scored_4", "prospect_disjoint_4", "prospect_mean_femto_4", "prospect_lower_femto_4", "prospect_predicted_femto_4", "prospect_qualified_4"],
            ["prospect_scored_5", "prospect_disjoint_5", "prospect_mean_femto_5", "prospect_lower_femto_5", "prospect_predicted_femto_5", "prospect_qualified_5"],
        ];
        let femto = |v: f64| if v.is_finite() { (v * 1e15).round() as i128 } else { 0 };
        let z = self.deviations();
        out.push(("prospect_intents", i128::from(self.intents)));
        out.push(("prospect_pending", self.pending.len() as i128));
        out.push(("prospect_expired", i128::from(self.expired)));
        const TABLES: [[[&str; 3]; CLASSES]; 4] = [
            [["always_bid_scored_0", "always_bid_disjoint_0", "always_bid_mean_femto_0"], ["always_bid_scored_1", "always_bid_disjoint_1", "always_bid_mean_femto_1"], ["always_bid_scored_2", "always_bid_disjoint_2", "always_bid_mean_femto_2"], ["always_bid_scored_3", "always_bid_disjoint_3", "always_bid_mean_femto_3"], ["always_bid_scored_4", "always_bid_disjoint_4", "always_bid_mean_femto_4"], ["always_bid_scored_5", "always_bid_disjoint_5", "always_bid_mean_femto_5"]],
            [["always_ask_scored_0", "always_ask_disjoint_0", "always_ask_mean_femto_0"], ["always_ask_scored_1", "always_ask_disjoint_1", "always_ask_mean_femto_1"], ["always_ask_scored_2", "always_ask_disjoint_2", "always_ask_mean_femto_2"], ["always_ask_scored_3", "always_ask_disjoint_3", "always_ask_mean_femto_3"], ["always_ask_scored_4", "always_ask_disjoint_4", "always_ask_mean_femto_4"], ["always_ask_scored_5", "always_ask_disjoint_5", "always_ask_mean_femto_5"]],
            [["front_bid_scored_0", "front_bid_disjoint_0", "front_bid_mean_femto_0"], ["front_bid_scored_1", "front_bid_disjoint_1", "front_bid_mean_femto_1"], ["front_bid_scored_2", "front_bid_disjoint_2", "front_bid_mean_femto_2"], ["front_bid_scored_3", "front_bid_disjoint_3", "front_bid_mean_femto_3"], ["front_bid_scored_4", "front_bid_disjoint_4", "front_bid_mean_femto_4"], ["front_bid_scored_5", "front_bid_disjoint_5", "front_bid_mean_femto_5"]],
            [["front_ask_scored_0", "front_ask_disjoint_0", "front_ask_mean_femto_0"], ["front_ask_scored_1", "front_ask_disjoint_1", "front_ask_mean_femto_1"], ["front_ask_scored_2", "front_ask_disjoint_2", "front_ask_mean_femto_2"], ["front_ask_scored_3", "front_ask_disjoint_3", "front_ask_mean_femto_3"], ["front_ask_scored_4", "front_ask_disjoint_4", "front_ask_mean_femto_4"], ["front_ask_scored_5", "front_ask_disjoint_5", "front_ask_mean_femto_5"]],
        ];
        for (names, class) in TABLES.iter().flatten().zip(self.always.iter().flatten().flatten()) {
            out.extend([
                (names[0], i128::from(class.scored)),
                (names[1], i128::from(class.disjoint)),
                (names[2], femto(class.mean)),
            ]);
        }
        for (names, class) in NAMES.iter().zip(&self.classes) {
            let lower = class.lower(z);
            out.extend([
                (names[0], i128::from(class.scored)),
                (names[1], i128::from(class.disjoint)),
                (names[2], femto(class.mean)),
                (names[3], lower.map_or(0, femto)),
                (names[4], femto(class.predicted)),
                (names[5], i128::from(lower.is_some_and(|bound| bound > 0.))),
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(at: u64, femto: i64) -> Outcome {
        Outcome { at, span_ns: 10, kind: FROZEN, side: 0, slot: 0, lots: 1, per_lot_femto: femto }
    }

    #[test]
    fn a_slot_qualifies_only_on_a_positive_record_of_disjoint_windows() {
        let mut p = Prospects::default();
        assert!(!p.qualified(0));
        for (i, x) in [5_000, 6_000, 5_500, 6_500].into_iter().enumerate() {
            let at = 100 * (i as u64 + 1);
            p.freeze(Intent { at, side: 0, slot: 0, lots: 2, gain_pico: 9 }, 8);
            // An overlapping duplicate or an unfrozen origin is not evidence.
            p.score(&outcome(at + 1, 1_000_000));
            p.score(&outcome(at, x));
            p.score(&outcome(at, x));
        }
        assert!(p.qualified(0));
        assert!(!p.qualified(1));
        let mut losing = Prospects::default();
        for (i, x) in [5_000, -9_000, 4_000, -8_000].into_iter().enumerate() {
            let at = 100 * (i as u64 + 1);
            losing.freeze(Intent { at, side: 0, slot: 0, lots: 2, gain_pico: 9 }, 8);
            losing.score(&outcome(at, x));
        }
        assert!(!losing.qualified(0));
    }

    #[test]
    fn few_windows_need_a_wider_margin_than_many() {
        // 97.5% points: 2.776 at four degrees of freedom, 2.228 at ten.
        assert!((student(1.959964, 4.) - 2.776).abs() < 0.03);
        assert!((student(1.959964, 10.) - 2.228).abs() < 0.002);
        assert!((student(1.959964, 1e9) - 1.959964).abs() < 1e-6);
        assert!(student(1.2, 1.) > 2.);
        let mut p = Prospects::default();
        for (i, x) in [1_000, 9_000].into_iter().enumerate() {
            let at = 100 * (i as u64 + 1);
            p.freeze(Intent { at, side: 0, slot: 0, lots: 1, gain_pico: 1 }, 8);
            p.score(&outcome(at, x));
        }
        // Mean 5000 with standard error 4000 passes a normal margin of
        // 1.18 and fails the margin two windows can support.
        assert!(!p.qualified(0));
    }

    #[test]
    fn overlapping_windows_count_once_and_old_intents_expire() {
        let mut p = Prospects::default();
        for at in [100, 101, 102, 103] {
            p.freeze(Intent { at, side: 0, slot: 0, lots: 1, gain_pico: 1 }, 8);
            p.score(&outcome(at, 7_000 + at as i64));
        }
        // Four scored windows inside one span are a single exposure.
        assert!(!p.qualified(0));
        for at in 0..20 { p.freeze(Intent { at: 1_000 + at, side: 0, slot: 1, lots: 1, gain_pico: 1 }, 8); }
        assert_eq!(p.pending.len(), 8);
        assert_eq!(p.expired, 12);
        // Every origin is read once per side and slot, in origin order.
        let always = |at| Outcome { kind: ALWAYS, side: 1, ..outcome(at, 3) };
        for at in [5, 9, 9, 7] { p.score(&always(at)); }
        assert_eq!((p.always[0][1][0].scored, p.always[0][0][0].scored), (2, 0));
        assert!(p.unread(ALWAYS, 10, 1, 0) && !p.unread(ALWAYS, 9, 1, 0) && p.unread(ALWAYS, 9, 0, 0));
        // The front-of-queue reading keeps its own watermark.
        assert!(p.unread(FRONT, 9, 1, 0));
        p.score(&Outcome { kind: FRONT, ..always(9) });
        assert_eq!(p.always[1][1][0].scored, 1);
    }
}
