//! Independent removal labels. No allocation probabilities are used to
//! split a mixed queue. Net decreases can still be masked by replenishment.
use super::*;

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PureQueues {
    waiting: [Option<Window>; 2],
    // Per resting side, exclude any interval with a potentially serving print.
    latest: [Option<u64>; 2],
    exposure: [[f64; 2]; 2],
    falls: [[f64; 2]; 2],
    pub(super) pairs: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Window {
    start: u64,
    end: u64,
    cohort: usize,
    exposure: f64,
    removed: f64,
}

impl QueueRemovalCalibration {
    pub(super) fn observe_pure(
        &mut self,
        before: &State,
        after: &State,
        event: &Event,
        continuous: bool,
    ) {
        let q = &mut self.pure;
        if !continuous
            || after.execution.depth_rebased
            || matches!(
                event,
                Event::ClockDiscontinuity { .. }
                    | Event::MarketRecovered { .. }
                    | Event::PublicHistoryOrigin { .. }
            )
        {
            q.waiting = [None, None];
            q.latest = [None, None];
            q.exposure = [[0.; 2]; 2];
            q.falls = [[0.; 2]; 2];
            return;
        }
        let Some((first, last)) = after.execution.continuous_prints else {
            q.waiting = [None, None];
            return;
        };
        if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event {
            for fact in &frame.facts {
                if let mm_core::input::Fact::PublicTrade(t) = fact {
                    let side = usize::from(t.side > 0);
                    let Some(ms) = after.execution.print_ms else {
                        q.waiting[side] = None;
                        q.latest[side] = Some(last);
                        continue;
                    };
                    if q.waiting[side]
                        .as_ref()
                        .is_some_and(|w| ms >= w.start && ms <= w.end)
                    {
                        q.waiting[side] = None;
                    }
                    q.latest[side] = Some(q.latest[side].map_or(ms, |v| v.max(ms)));
                }
            }
        }
        if before.execution.depth_ms != after.execution.depth_ms {
            for (key, old) in before.execution.orders.iter() {
                let s = usize::from(old.side < 0);
                if q.waiting[s].is_some() || old.reduce_only || !old.resting || old.command_pending
                {
                    continue;
                }
                let Some(new) = after.execution.orders.get(key) else {
                    continue;
                };
                if !new.resting
                    || new.command_pending
                    || old.filled_lots != new.filled_lots
                    || old.price_ticks != new.price_ticks
                    || old.remaining_lots != new.remaining_lots
                {
                    continue;
                }
                let Some((a, b)) = old.queue_track.as_ref().zip(new.queue_track.as_ref()) else {
                    continue;
                };
                let Some((start, end)) = a.depth_ms.zip(b.depth_ms) else {
                    continue;
                };
                if start >= end
                    || first >= start
                    || q.latest[s].is_some_and(|ms| ms >= start)
                    || a.printed_lots != b.printed_lots
                    || !a.pending_prints.is_empty()
                    || !b.pending_prints.is_empty()
                    || Some(start) != before.execution.depth_ms
                    || Some(end) != after.execution.depth_ms
                {
                    continue;
                }
                let Some((l, r)) = a.others_level_lots.zip(b.others_level_lots) else {
                    continue;
                };
                if l <= 0 || r < 0 {
                    continue;
                }
                // The hard interval always starts at zero. Only a
                // settled point mass identifies a pure cohort.
                let [(rank, mass)] = a.settled.atoms() else {
                    continue;
                };
                if *mass != 1. {
                    continue;
                }
                let cohort = if *rank == l {
                    0
                } else if *rank == 0 {
                    1
                } else {
                    continue;
                };
                q.waiting[s] = Some(Window {
                    start,
                    end,
                    cohort,
                    exposure: l as f64 * (end - start) as f64 * 1e-3,
                    removed: (l - r).max(0) as f64,
                });
            }
        }
        for s in 0..2 {
            let Some(w) = q.waiting[s].take() else {
                continue;
            };
            if first >= w.start {
                continue;
            }
            if last <= w.end {
                q.waiting[s] = Some(w);
                continue;
            }
            q.exposure[s][w.cohort] += w.exposure;
            q.falls[s][w.cohort] += w.removed;
            let [a, b] = q.falls[s];
            let [x, y] = q.exposure[s];
            if !(a > 0. && b > 0. && x > 0. && y > 0.) {
                continue;
            }
            let theta = (a / x).ln() - (b / y).ln();
            let j = 1. / (1. / a + 1. / b);
            if !theta.is_finite() || !j.is_finite() || j <= 0. {
                continue;
            }
            // Disjoint pairs. Score the previously published estimate before updating.
            let loss = move |v: f64| 0.5 * j * (v - theta).powi(2);
            if let Some(v) =
                self.information
                    .estimate(&self.forgetting, QUEUE_ODDS_MEMBER)
            {
                self.forward_labels = self.forward_labels.saturating_add(1);
                self.forward_interval_loss_base += loss(0.);
                self.forward_interval_loss_corrected += loss(v);
            }
            self.information.consume(
                after.clock_ns,
                &mut self.forgetting,
                QUEUE_ODDS_MEMBER,
                |v| {
                    Some(private_calibration::ScalarLabel {
                        score: v.map_or(0., |value| j * (theta - value)),
                        fisher: j,
                        information: j,
                        vector: j * theta,
                        loss,
                    })
                },
            );
            self.odds_score += j * theta;
            self.odds_information += j;
            q.pairs = q.pairs.saturating_add(1);
            q.exposure[s] = [0.; 2];
            q.falls[s] = [0.; 2];
        }
    }
}
