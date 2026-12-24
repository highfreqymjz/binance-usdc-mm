//! Up and down midpoint-move intensities on the visible imbalance alone.
//! Nonnegative least squares of the continuous-time loss ∫λ²dt − 2∫λ dN on
//! the public receive clock. Each intensity interpolates its two imbalance
//! endpoints. The moments are kept online and solved exactly when read.
use super::combination::{Moments, accumulate, influence, nonnegative, quadratic};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Moves {
    n: f64,
    ticks: f64,
    ticks_squared: f64,
    /// Σx and Σxxᵀ at the left limits of the counted moves.
    events: [f64; 2],
    scatter: Moments,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Imbalance {
    last: Option<(u64, f64, u64)>,
    x: Option<[f64; 2]>,
    left: Option<[f64; 2]>,
    exposure: Moments,
    /// Up, down.
    moves: [Moves; 2],
}

/// Expected change, its slope in the imbalance and its sampling variance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::control::fair) struct Drift {
    pub change: f64,
    pub slope: f64,
    pub variance: f64,
}

fn endpoints(z: f64) -> [f64; 2] {
    [(1. - z) * 0.5, (1. + z) * 0.5]
}

impl Imbalance {
    /// `z` is None while the quantity is masked: the closing interval still
    /// counts at its known left limit, the opening one is censored.
    pub(super) fn observe(&mut self, now: u64, mid: f64, until: u64, z: Option<f64>) {
        if self.last.is_some_and(|(at, _, end)| now < at || now > end) {
            self.censor();
        }
        if let Some((at, before, _)) = self.last.replace((now, mid, until)) {
            // Every move at one receipt time sees the same left limit.
            if now > at {
                self.left = self.x;
                if let Some(x) = self.x {
                    accumulate(&mut self.exposure, x, (now - at) as f64 * 1e-9);
                }
            }
            let dy = mid - before;
            if dy != 0. && let Some(x) = self.left {
                let m = &mut self.moves[usize::from(dy < 0.)];
                m.n += 1.;
                m.ticks += dy.abs();
                m.ticks_squared += dy * dy;
                for (sum, v) in m.events.iter_mut().zip(x) { *sum += v; }
                accumulate(&mut m.scatter, x, 1.);
            }
        }
        self.x = z.map(endpoints);
    }

    /// Drop the open interval. Completed exposure and moves stay valid.
    pub(super) fn censor(&mut self) {
        self.last = None;
        self.x = None;
        self.left = None;
    }

    /// Hold the visible imbalance over the horizon, as at every origin.
    /// None until both endpoints are observed and each direction has a move
    /// size dispersion, which one move cannot identify.
    pub(super) fn forecast(&self, ns: u64, z: f64) -> Option<Drift> {
        let x = endpoints(z);
        let g = influence(&self.exposure, x)?;
        let dt = ns as f64 * 1e-9;
        let mut drift = Drift { change: 0., slope: 0., variance: 0. };
        for (m, sign) in self.moves.iter().zip([1., -1.]) {
            if m.n < 2. { return None; }
            let mean = m.ticks / m.n;
            let rate = nonnegative(&self.exposure, m.events);
            let level = rate[0] * x[0] + rate[1] * x[1];
            drift.change += sign * dt * mean * level;
            drift.slope += sign * dt * mean * (rate[1] - rate[0]) * 0.5;
            // Poisson rate error and mean move error, independent by side.
            let size = (m.ticks_squared / m.n - mean * mean).max(0.) / (m.n - 1.);
            drift.variance += dt * dt * (mean * mean * quadratic(&m.scatter, g) + level * level * size);
        }
        [drift.change, drift.slope, drift.variance].iter().all(|v| v.is_finite()).then_some(drift)
    }
}

#[cfg(test)]
const SECOND: u64 = 1_000_000_000;

#[test]
fn moves_follow_the_imbalance_seen_before_them() {
    let mut s = Imbalance::default();
    // Two seconds at each endpoint: up after pure bid, down after pure ask.
    s.observe(0, 100., u64::MAX, Some(1.));
    s.observe(SECOND, 101., u64::MAX, Some(1.));
    s.observe(2 * SECOND, 104., u64::MAX, Some(-1.));
    s.observe(3 * SECOND, 102., u64::MAX, Some(-1.));
    // One down move has no identified size error.
    assert!(s.forecast(SECOND, 0.).is_none());
    s.observe(4 * SECOND, 100., u64::MAX, Some(0.));
    let at = |z| s.forecast(SECOND, z).unwrap();
    assert_eq!((at(1.).change, at(-1.).change), (2., -2.));
    assert_eq!((at(0.).change, at(0.).slope), (0., 2.));
    // Two Poisson counts at rate one: half the squared mean move, plus the
    // unbiased variance 2/2 of the mean of 1 and 3 ticks.
    assert_eq!((at(1.).variance, at(-1.).variance), (3., 2.));
}

#[test]
fn same_time_move_cannot_learn_from_its_own_packet() {
    let mut s = Imbalance::default();
    s.observe(1, 100., 10, Some(0.));
    s.observe(2, 100., 10, Some(0.5));
    s.observe(2, 101., 10, Some(1.));
    assert_eq!(s.moves[0].events, [0.5, 0.5]);
    assert_eq!((s.moves[0].n, s.moves[1].n), (1., 0.));
}

#[test]
fn mask_and_expired_quote_censor_only_their_own_interval() {
    let mut s = Imbalance::default();
    s.observe(0, 100., 10, Some(0.));
    s.observe(2, 101., 10, None);
    let known = (s.exposure, s.moves.clone());
    assert_eq!(known.1[0].n, 1.);
    s.observe(5, 102., 10, Some(0.5));
    assert_eq!((s.exposure, s.moves.clone()), known);
    s.censor();
    s.observe(9, 105., 10, Some(0.5));
    assert_eq!((s.exposure, s.moves.clone()), known);
    s.observe(11, 106., 20, Some(0.5));
    assert_eq!((s.exposure, s.moves.clone()), known);
    s.observe(12, 107., 20, Some(0.5));
    assert_eq!(s.moves[0].n, 2.);
}
