//! Public depth, in receive order. This estimator only orders search.
//! It cannot turn an unpriced action into an executable action.
use crate::facts::{Book, PublicTrade};

use serde::{Deserialize, Serialize};

const FEATURES: usize = 11;

// Lifetimes are measured on the public receive clock. At each dyadic
// landmark store the remaining time of spells still alive there. Two
// 32-entry arrays cover all u64 timestamps without an unbounded history.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Lifetime {
    observed_start: bool,
    completed: u64,
    elapsed: u128,
    count: [[u64; 32]; 2],
    mean_ns: [[f64; 32]; 2],
    age_loss: f64,
    constant_loss: f64,
    scored: u64,
}

impl Lifetime {
    fn mean(&self) -> Option<f64> {
        (self.elapsed > 0).then(|| self.elapsed as f64 / self.completed as f64)
    }

    fn change(&mut self, duration: u64) {
        // The opening spell after a snapshot or an attribution gap is
        // left-censored. The next price change starts an observable spell.
        if !self.observed_start {
            self.observed_start = true;
            return;
        }
        let prior_mean = self.mean().unwrap_or(0.);
        self.completed = self.completed.saturating_add(1);
        self.elapsed += u128::from(duration);
        if duration == 0 { return; }
        for i in 0..=duration.ilog2() as usize {
            let age = 1u64 << i;
            if duration <= age {
                break;
            }
            let y = (duration - age) as f64;
            let n = &mut self.count[i / 32][i % 32];
            let mean = &mut self.mean_ns[i / 32][i % 32];
            if *n > 0 {
                self.age_loss += (y - *mean).powi(2);
                self.constant_loss += (y - prior_mean).powi(2);
                self.scored = self.scored.saturating_add(1);
            }
            *n = n.saturating_add(1);
            *mean += (y - *mean) / *n as f64;
        }
    }

    fn estimate(&self, age: u64) -> Option<(u64, f64)> {
        let i = age.checked_ilog2()? as usize;
        (self.count[i / 32][i % 32] > 0).then_some((1u64 << i, self.mean_ns[i / 32][i % 32]))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Recovery {
    pending: Option<(u64, i64, i128)>,
    completed: u64,
    mean_ns: f64,
    fraction: f64,
}

impl Recovery {
    fn observe(&mut self, ns: u64, sign: i128, old: (i64, i128), new: (i64, i128)) -> f64 {
        // Preserve the original target through a run of adverse moves.
        if self.pending.is_none() && sign * i128::from(new.0) < sign * i128::from(old.0) {
            self.pending = Some((ns, old.0, old.1));
        }
        let Some((start, p, q)) = self.pending else {
            return 0.;
        };
        let elapsed = (ns - start) as f64;
        self.fraction = match (sign * i128::from(new.0)).cmp(&(sign * i128::from(p))) {
            std::cmp::Ordering::Less => 0.,
            std::cmp::Ordering::Equal => (new.1 as f64 / q as f64).min(1.),
            std::cmp::Ordering::Greater => 1.,
        };
        if self.fraction >= 1. {
            self.completed = self.completed.saturating_add(1);
            self.mean_ns += (elapsed - self.mean_ns) / self.completed as f64;
            self.pending = None;
            return 1.;
        }
        let persistence = if self.mean_ns > 0. {
            elapsed / (elapsed + self.mean_ns)
        } else {
            0.
        };
        (self.fraction - 1.) * (1. + persistence)
    }
}

// Only produced coordinates count toward change rates and variance. Missing
// evidence breaks adjacency, including across private reattributions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Coordinate {
    valid: u64,
    adjacent: u64,
    changes: u64,
    mean: f64,
    m2: f64,
    previous: Option<f64>,
}

impl Coordinate {
    fn observe(&mut self, value: Option<f64>) {
        let prior = std::mem::replace(&mut self.previous, value);
        let Some(x) = value else { return };
        if let Some(y) = prior {
            self.adjacent = self.adjacent.saturating_add(1);
            self.changes = self.changes.saturating_add(u64::from(x != y));
        }
        self.valid = self.valid.saturating_add(1);
        let delta = x - self.mean;
        self.mean += delta / self.valid as f64;
        self.m2 += delta * (x - self.mean);
    }
}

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
    lifetimes: [Lifetime; 3],
    recovery: [Recovery; 2],
    suspended: bool,
    recent_xy: [f64; FEATURES],
    recent_xx: [f64; FEATURES],
    recent_error: [f64; FEATURES],
    features: [f64; FEATURES],
    // Univariate least-squares experts. All statistics use the frozen
    // previous frame; the next frame can never enter its own forecast.
    xy: [f64; FEATURES],
    xx: [f64; FEATURES],
    squared_error: [f64; FEATURES],
    null_error: f64,
    scored_frames: u64,
    pending_quantity: [i128; 2],
    last_print_ns: u64,
    incomplete: bool,
    incomplete_frames: u64,
    #[serde(default)]
    coordinates: [Coordinate; FEATURES],
}

impl Flow {
    // These prints and depth updates share a receive clock, not an
    // exchange sequence. Keep the full-service scenario distinct from
    // the observed net delta. Nothing here mutates actual FIFO.
    pub(super) fn print(&mut self, trade: &PublicTrade) {
        if self.suspended { return; }
        let side = usize::from(trade.side > 0);
        if trade.price != self.price[side] {
            return;
        }
        self.last_print_ns = self.last_print_ns.max(trade.receive_ns);
        let Some(q) = trade
            .normal_quantity
            .filter(|&q| q >= 0 && q <= trade.quantity && trade.receive_ns > self.ns)
        else {
            self.incomplete = true;
            return;
        };
        if let Some(v) = self.pending_quantity[side].checked_add(i128::from(q)) {
            self.pending_quantity[side] = v;
        } else {
            self.incomplete = true;
        }
    }

    pub(super) fn suspend(&mut self) {
        self.suspended = true;
    }

    pub(crate) fn observe(
        slot: &mut Option<Self>,
        book: &Book,
        best: Option<[(i64, i128); 2]>,
        depth: f64,
    ) {
        let Some([(bid, x), (ask, y)]) = best else {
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
        let mut features = [0.; FEATURES];
        features[0] = imbalance;
        features[1] = depth;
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
                lifetimes: Default::default(),
                recovery: Default::default(),
                suspended: false,
                recent_xy: [0.; FEATURES],
                recent_xx: [0.; FEATURES],
                recent_error: [0.; FEATURES],
                features,
                xy: [0.; FEATURES],
                xx: [0.; FEATURES],
                squared_error: [0.; FEATURES],
                null_error: 0.,
                scored_frames: 0,
                pending_quantity: [0; 2],
                last_print_ns: 0,
                incomplete: false,
                incomplete_frames: 0,
                coordinates: Default::default(),
            });
            return;
        };
        // A private reattribution is not a market change. Keep the
        // mature evidence, censor pending outcomes and start a new run.
        if f.suspended || (sequence == f.sequence
            && (price != f.price || lots != f.lots || depth != f.features[1])) {
            f.suspended = false;
            for coordinate in &mut f.coordinates { coordinate.observe(None); }
            f.sequence = sequence;
            f.ns = ns;
            f.price = price;
            f.lots = lots;
            f.features = features;
            f.since = [ns; 2];
            f.joint_since = ns;
            for life in &mut f.lifetimes { life.observed_start = false; }
            for r in &mut f.recovery { r.pending = None; r.fraction = 0.; }
            f.pending_quantity = [0; 2];
            f.incomplete = false;
            f.last_print_ns = 0;
            return;
        }
        if sequence == f.sequence { return; }
        let movement = (i128::from(price[0]) + i128::from(price[1])
            - i128::from(f.price[0])
            - i128::from(f.price[1]))
        .signum() as f64;
        // Compare unforgotten sufficient statistics with a model
        // discounted by observed joint BBO lifetime. Both are scored
        // against the same next batch before seeing its outcome.
        let rho = f.lifetimes[2].mean().map_or(1., |mean| (-((ns - f.ns) as f64) / mean).exp());
        f.scored_frames = f.scored_frames.saturating_add(1);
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
        let mut valid = [false; FEATURES];
        valid[..4].fill(true);
        valid[6] = true;
        let mut ofi = 0i128;
        let mut refill = 0i128;
        for s in 0..2 {
            let sign = if s == 0 { 1i128 } else { -1 };
            let d = sign * (i128::from(price[s]) - i128::from(f.price[s]));
            features[6] += sign as f64
                * f.recovery[s].observe(ns, sign, (f.price[s], f.lots[s]), (price[s], lots[s]));
            if d >= 0 {
                ofi += sign * lots[s];
            }
            if d <= 0 {
                ofi -= sign * f.lots[s];
            }
            if d == 0 {
                refill += sign * (lots[s] - f.lots[s]).max(0);
            } else {
                f.lifetimes[s].change(ns - f.since[s]);
                f.since[s] = ns;
            }
            let age = (ns - f.since[s]) as f64;
            if f.lifetimes[s].observed_start && let Some(mean) = f.lifetimes[s].mean() {
                valid[4 + s] = true;
                features[4 + s] = age / (age + mean);
                if f.lifetimes[s].age_loss < f.lifetimes[s].constant_loss
                    && let Some((_, residual)) = f.lifetimes[s].estimate(ns - f.since[s])
                {
                    valid[7] = true;
                    features[7] += sign as f64 * (residual - mean) / (mean + residual);
                }
            }
        }
        if price != f.price {
            f.lifetimes[2].change(ns - f.joint_since);
            f.joint_since = ns;
        }
        let scale = total + (f.lots[0] + f.lots[1]) as f64;
        features[2] = ofi as f64 / scale;
        features[3] = refill as f64 / scale;
        if f.lifetimes[2].observed_start
            && let Some(mean) = f.lifetimes[2].mean()
            && f.lifetimes[2].age_loss < f.lifetimes[2].constant_loss
            && let Some((_, residual)) = f.lifetimes[2].estimate(ns - f.joint_since)
        {
            valid[8] = true;
            features[8] = imbalance * mean / (mean + residual);
        }
        if f.incomplete || f.last_print_ns > ns {
            f.incomplete_frames = f.incomplete_frames.saturating_add(1);
        } else {
            let [sold, bought] = f.pending_quantity.map(|q| q as f64);
            let normalizer = scale + sold + bought;
            valid[9] = true;
            features[9] = (bought - sold) / normalizer;
            if price == f.price && sold + bought > 0. {
                let replenished =
                    [0, 1].map(|i| (lots[i] - f.lots[i]) as f64 + f.pending_quantity[i] as f64);
                valid[10] = true;
                features[10] = (replenished[0] - replenished[1]) / normalizer;
            }
        }
        f.incomplete = false;
        f.last_print_ns = 0;
        f.pending_quantity = [0; 2];
        for (i, coordinate) in f.coordinates.iter_mut().enumerate() {
            coordinate.observe((valid[i] && features[i].is_finite()).then_some(features[i]));
        }
        f.features = features;
        f.price = price;
        f.lots = lots;
        f.ns = ns;
        f.sequence = sequence;
    }

    pub(super) fn metrics(&self, out: &mut Vec<(&'static str, i128)>) {
        out.push(("flow_suspended", self.suspended as i128));
        if self.suspended { return; }
        let (index, signal, loss, discounted) = self.forecast();
        out.push(("flow_discounted", discounted as i128));
        out.push(("flow_scored_frames", i128::from(self.scored_frames)));
        out.push(("flow_incomplete_frames", i128::from(self.incomplete_frames)));
        macro_rules! keys {
            ($name:literal) => { [
                concat!("flow_", $name, "_valid_ppm"),
                concat!("flow_", $name, "_change_ppm"),
                concat!("flow_", $name, "_variance_ppm2"),
            ] };
        }
        let names = [
            keys!("imbalance"), keys!("depth"), keys!("ofi"), keys!("refill"),
            keys!("bid_age"), keys!("ask_age"), keys!("recovery"), keys!("residual_age"),
            keys!("joint_age"), keys!("print"), keys!("replenishment"),
        ];
        for (keys, c) in names.iter().zip(&self.coordinates) {
            if self.scored_frames > 0 {
                out.push((keys[0], i128::from(c.valid) * 1_000_000 / i128::from(self.scored_frames)));
            }
            if c.adjacent > 0 {
                out.push((keys[1], i128::from(c.changes) * 1_000_000 / i128::from(c.adjacent)));
            }
            if c.valid > 1 {
                out.push((keys[2], (c.m2 * 1e12 / (c.valid - 1) as f64) as i128));
            }
        }
        out.push(("flow_feature", index as i128));
        out.push(("flow_direction_ppm", (signal * 1e6) as i128));
        if self.scored_frames > 0 {
            out.push((
                "flow_mse_gain_ppm",
                ((self.null_error - loss) * 1e6 / self.scored_frames as f64) as i128,
            ));
        }
        for (s, keys) in [
            [
                "bid_age_ns",
                "bid_landmark_ns",
                "bid_residual_mean_ns",
                "bid_lifetime_scores",
                "bid_age_gain_ns2",
            ],
            [
                "ask_age_ns",
                "ask_landmark_ns",
                "ask_residual_mean_ns",
                "ask_lifetime_scores",
                "ask_age_gain_ns2",
            ],
            [
                "joint_age_ns",
                "joint_landmark_ns",
                "joint_residual_mean_ns",
                "joint_lifetime_scores",
                "joint_age_gain_ns2",
            ],
        ]
        .into_iter()
        .enumerate()
        {
            let age = self.ns - self.since.get(s).copied().unwrap_or(self.joint_since);
            let life = &self.lifetimes[s];
            out.push((keys[0], i128::from(age)));
            if life.observed_start && let Some((landmark, mean)) = life.estimate(age) {
                out.push((keys[1], i128::from(landmark)));
                out.push((keys[2], mean as i128));
            }
            out.push((keys[3], i128::from(life.scored)));
            if life.scored > 0 {
                out.push((
                    keys[4],
                    ((life.constant_loss - life.age_loss) / life.scored as f64) as i128,
                ));
            }
        }
        for (r, keys) in self.recovery.iter().zip([
            [
                "bid_recoveries",
                "bid_recovery_mean_ns",
                "bid_recovery_wait_ns",
                "bid_recovery_ppm",
            ],
            [
                "ask_recoveries",
                "ask_recovery_mean_ns",
                "ask_recovery_wait_ns",
                "ask_recovery_ppm",
            ],
        ]) {
            out.push((keys[0], i128::from(r.completed)));
            if r.completed > 0 {
                out.push((keys[1], r.mean_ns as i128));
            }
            if let Some((start, _, _)) = r.pending {
                out.push((keys[2], i128::from(self.ns - start)));
                out.push((keys[3], (r.fraction * 1e6) as i128));
            }
        }
    }

    pub(crate) fn coordinates(&self, book: &Book) -> Option<[f64; FEATURES]> {
        (!self.suspended && (self.epoch, self.sequence, self.ns)
            == (book.epoch, book.sequence, book.receive_ns)).then_some(self.features)
    }

    pub(crate) fn ask_first(&self) -> bool {
        !self.suspended && self.forecast().1 < 0.
    }

    fn forecast(&self) -> (usize, f64, f64, bool) {
        let mut discounted = false;
        let mut index = 0;
        let mut loss = self.null_error;
        let mut signal = 0.;
        for i in 0..self.xx.len() {
            for (recent, error, xy, xx) in [
                (false, self.squared_error[i], self.xy[i], self.xx[i]),
                (
                    true,
                    self.recent_error[i],
                    self.recent_xy[i],
                    self.recent_xx[i],
                ),
            ] {
                if xx > 0. && error < loss {
                    loss = error;
                    index = i + 1;
                    discounted = recent;
                    signal = (self.features[i] * xy / xx).clamp(-1., 1.);
                }
            }
        }
        (index, signal, loss, discounted)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_service_breaks_change_comparisons_without_zero_imputation() {
        let mut flow = None;
        Flow::update(&mut flow, 1, 1, 10, [10, 11], [3, 4], 0.);
        Flow::update(&mut flow, 1, 2, 20, [10, 11], [3, 4], 0.);
        flow.as_mut().unwrap().incomplete = true;
        Flow::update(&mut flow, 1, 3, 30, [10, 11], [3, 4], 0.);
        flow.as_mut().unwrap().pending_quantity[0] = 1;
        Flow::update(&mut flow, 1, 4, 40, [10, 11], [3, 4], 0.);
        let f = flow.unwrap();
        assert_eq!(f.coordinates[9].valid, 2);
        assert_eq!(f.coordinates[9].adjacent, 0);
        assert_eq!(f.coordinates[10].valid, 1);
        assert!(f.coordinates[9].m2 > 0.);
        assert_eq!(f.coordinates[0].valid, 3);
    }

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
