//! Public depth, in receive order. This estimator only orders search.
//! It cannot turn an unpriced action into an executable action.
use crate::facts::Book;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Flow {
    epoch: u64,
    sequence: u64,
    ns: u64,
    price: [i64; 2],
    lots: [i128; 2],
    since: [u64; 2],
    joint_since: u64,
    joint_completed: u64,
    joint_duration: u128,
    recent_xy: [f64; 6],
    recent_xx: [f64; 6],
    recent_error: [f64; 6],
    // Observed lifetime starts at the first observation, not at the
    // unknown entry time of a level present in the opening snapshot.
    completed: [u64; 2],
    duration: [u128; 2],
    features: [f64; 6],
    // Univariate least-squares experts. All statistics use the frozen
    // previous frame; the next frame can never enter its own forecast.
    xy: [f64; 6],
    xx: [f64; 6],
    squared_error: [f64; 6],
    null_error: f64,
}

impl Flow {
    pub(crate) fn observe(
        slot: &mut Option<Self>,
        book: &Book,
        own: &BTreeMap<(i64, i64), i128>,
        depth: f64,
    ) {
        let Some(c) = &book.coverage else {
            *slot = None;
            return;
        };
        let external = |s: i64, p: i64, q: i64| {
            let qty = i128::from(q) - own.get(&(s, p)).copied().unwrap_or_default();
            (qty > 0).then_some((p, qty))
        };
        let b = book
            .bids
            .iter()
            .rev()
            .take_while(|(p, _)| **p >= c.bid_floor)
            .find_map(|(&p, &q)| external(1, p, q));
        let a = book
            .asks
            .iter()
            .take_while(|(p, _)| **p <= c.ask_ceiling)
            .find_map(|(&p, &q)| external(-1, p, q));
        let (Some((bid, x)), Some((ask, y))) = (b, a) else {
            *slot = None;
            return;
        };
        Self::update(
            slot,
            book.epoch,
            book.sequence,
            book.receive_ns,
            [bid, ask],
            [x, y],
            depth,
        );
    }

    fn update(
        slot: &mut Option<Self>,
        epoch: u64,
        sequence: u64,
        ns: u64,
        price: [i64; 2],
        lots: [i128; 2],
        depth: f64,
    ) {
        let total = (lots[0] + lots[1]) as f64;
        let imbalance = (lots[0] - lots[1]) as f64 / total;
        let mut features = [imbalance, depth, 0., 0., 0., 0.];
        let Some(f) = slot
            .as_mut()
            .filter(|f| f.epoch == epoch && ns >= f.ns && sequence >= f.sequence)
        else {
            *slot = Some(Self {
                epoch,
                sequence,
                ns,
                price,
                lots,
                since: [ns; 2],
                joint_since: ns,
                joint_completed: 0,
                joint_duration: 0,
                recent_xy: [0.; 6],
                recent_xx: [0.; 6],
                recent_error: [0.; 6],
                completed: [0; 2],
                duration: [0; 2],
                features,
                xy: [0.; 6],
                xx: [0.; 6],
                squared_error: [0.; 6],
                null_error: 0.,
            });
            return;
        };
        // Own acknowledgements at an unchanged public sequence do not
        // generate order flow or labels. Re-anchor if external depth changed.
        if sequence == f.sequence {
            if price != f.price || lots != f.lots {
                *slot = None;
            }
            return;
        }
        let movement = (i128::from(price[0]) + i128::from(price[1])
            - i128::from(f.price[0])
            - i128::from(f.price[1]))
        .signum() as f64;
        // Compare unforgotten sufficient statistics with a model
        // discounted by observed joint BBO lifetime. Both are scored
        // against the same next batch before seeing its outcome.
        let rho = if f.joint_duration == 0 {
            1.
        } else {
            (-((ns - f.ns) as f64) * (f.joint_completed - 1) as f64 / f.joint_duration as f64).exp()
        };
        f.null_error += movement * movement;
        for (i, &x) in f.features.iter().enumerate() {
            let forecast = if f.xx[i] > 0. {
                (x * f.xy[i] / f.xx[i]).clamp(-1., 1.)
            } else {
                0.
            };
            let recent = if f.recent_xx[i] > 0. {
                (x * f.recent_xy[i] / f.recent_xx[i]).clamp(-1., 1.)
            } else {
                0.
            };
            f.recent_error[i] += (movement - recent).powi(2);
            f.recent_xy[i] = f.recent_xy[i] * rho + x * movement;
            f.recent_xx[i] = f.recent_xx[i] * rho + x * x;
            f.squared_error[i] += (movement - forecast).powi(2);
            f.xy[i] += x * movement;
            f.xx[i] += x * x;
        }
        let mut ofi = 0i128;
        let mut refill = 0i128;
        for s in 0..2 {
            let sign = if s == 0 { 1i128 } else { -1 };
            let d = sign * (i128::from(price[s]) - i128::from(f.price[s]));
            if d >= 0 {
                ofi += sign * lots[s];
            }
            if d <= 0 {
                ofi -= sign * f.lots[s];
            }
            if d == 0 {
                refill += sign * (lots[s] - f.lots[s]).max(0);
            } else {
                // First observed lifetime is left-censored.
                if f.completed[s] > 0 {
                    f.duration[s] += u128::from(ns - f.since[s]);
                }
                f.completed[s] = f.completed[s].saturating_add(1);
                f.since[s] = ns;
            }
            let age = (ns - f.since[s]) as f64;
            if f.duration[s] > 0 {
                let mean = f.duration[s] as f64 / (f.completed[s] - 1) as f64;
                features[4 + s] = age / (age + mean);
            }
        }
        if price != f.price {
            if f.joint_completed > 0 {
                f.joint_duration += u128::from(ns - f.joint_since);
            }
            f.joint_completed = f.joint_completed.saturating_add(1);
            f.joint_since = ns;
        }
        let scale = total + (f.lots[0] + f.lots[1]) as f64;
        features[2] = ofi as f64 / scale;
        features[3] = refill as f64 / scale;
        f.features = features;
        f.price = price;
        f.lots = lots;
        f.ns = ns;
        f.sequence = sequence;
    }

    pub(crate) fn ask_first(&self) -> bool {
        let mut loss = self.null_error;
        let mut signal = 0.;
        for i in 0..self.xx.len() {
            for (error, xy, xx) in [
                (self.squared_error[i], self.xy[i], self.xx[i]),
                (self.recent_error[i], self.recent_xy[i], self.recent_xx[i]),
            ] {
                if xx > 0. && error < loss {
                    loss = error;
                    signal = self.features[i] * xy;
                }
            }
        }
        signal < 0.
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ofi_clock_and_reset() {
        let mut x = None;
        Flow::update(&mut x, 1, 1, 10, [10, 11], [3, 4], 0.);
        Flow::update(&mut x, 1, 2, 20, [10, 11], [2, 6], 0.);
        let f = x.clone().unwrap();
        assert_eq!(f.features[2], -3. / 15.);
        Flow::update(&mut x, 1, 2, 21, [10, 11], [2, 6], 0.);
        assert_eq!(x, Some(f));
        Flow::update(&mut x, 1, 3, 30, [9, 11], [4, 6], 0.);
        assert_eq!(x.as_ref().unwrap().since, [30, 10]);
        Flow::update(&mut x, 2, 4, 31, [9, 11], [4, 6], 0.);
        assert_eq!(x.unwrap().features[2], 0.);
    }
}
