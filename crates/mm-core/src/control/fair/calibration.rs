//! Non-overlapping prospective windows by horizon.
//! Every window freezes the imbalance and the Hawkes displacement of its
//! origin and scores the combination that origin published.
use super::*;
use std::collections::BTreeMap;
mod combination;
use combination::Combination;

type SelectedWindow = (u64, f64, f64, f64, f64);
type Labels = imbl::Vector<std::sync::Arc<serde_json::Value>>;
type ResearchPanels = BTreeMap<String, BTreeMap<(u64, bool), (u64, Comparison, Labels)>>;

/// Calendar-time residual life of completed constant-mid intervals.
/// A gap censors both adjacent intervals. No fictitious initial price change.
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PriceClock {
    last: Option<(f64, u64, u64)>,
    changed_at: Option<u64>,
    duration: f64,
    residual_area: f64,
    // Relative discount since the last completed plateau. Keep in log
    // space so a long quiet period cannot erase the current horizon.
    discount: f64,
}

impl PriceClock {
    fn censored(&self) -> Self {
        Self { last: None, changed_at: None, ..self.clone() }
    }

    fn observe(&mut self, now: u64, mid: f64, until: u64, rate: f64) {
        let Some((old, at, valid)) = self.last.replace((mid, now, until)) else { return };
        if now < at || now > valid {
            self.changed_at = None;
            return;
        }
        self.discount += rate * ((now - at) as f64 * 1e-9);
        if mid == old { return; }
        if let Some(left) = self.changed_at.replace(now) && now > left {
            let dt = (now - left) as f64;
            let decay = (-self.discount).exp();
            self.duration = self.duration.mul_add(decay, dt);
            self.residual_area = self.residual_area.mul_add(decay, dt * dt / 2.);
            self.discount = 0.;
        }
    }

    fn horizon(&self) -> Option<u64> {
        let ns = self.residual_area / self.duration;
        (ns.is_finite() && ns > 0.).then(|| ns.ceil() as u64)
    }
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Calibration {
    basis: String,
    /// Freeze clocks for this fitted basis so a rate revision cannot
    /// continually postpone an open deadline or pool incompatible horizons.
    public_ns: Vec<u64>,
    support_ns: u64,
    price_clock: PriceClock,
    price_horizon_ns: Option<u64>,
    next_price_horizon_ns: Option<u64>,
    last_failure: Option<String>,
    window_failure: Option<(u64, String)>,
    scores: std::sync::Arc<BTreeMap<u64, Scores>>,
    masked: MaskedMid,
    // Fixed space coverage even when adaptive horizon keys retire. Never
    // pooled into the estimator or used as independent observations.
    basis_panel: Comparison,
    // Isolated research only. No retention past the next report boundary.
    #[serde(skip)]
    research: Option<std::sync::Arc<ResearchPanels>>,
    basis_matured: u64,
    interrupted: u64,
    expired: u64,
    pending: BTreeMap<u64, Origin>,
    opened: Option<(u64, u64, f64, f64)>,
}

// Only the research panel holds origin parameters. Receiver state may
// evolve during the window, but subsequent model publications cannot
// change the mark law used by this counterfactual.
#[derive(Debug, Clone, PartialEq)]
struct PathAudit {
    classes: std::sync::Arc<Vec<Vec<crate::joint::response::QuantityImpact>>>,
    stationary: f64,
    dynamic: Option<f64>,
}

impl PathAudit {
    fn trade(&mut self, row: usize, features: Option<&[f64]>) {
        self.dynamic = self.dynamic.and_then(|total| {
            let classes = self.classes.get(row)?;
            if !classes.iter().any(|c| c.jump_weight > 0.) { return None; }
            let (mark, _, _) = crate::joint::response::aligned_row(classes, features?).ok()?;
            Some(total + mark.jump_ticks)
        });
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Origin {
    #[serde(skip)]
    audit: Option<PathAudit>,
    end: u64,
    valid_until: u64,
    start: f64,
    last: f64,
    /// Hawkes displacement alone.
    x: f64,
    /// Coefficients of [imbalance, x] from windows closed before this
    /// origin, and the displacement they publish.
    weights: [f64; 2],
    change: f64,
    /// Slope of the imbalance regression alone, for the reported panel.
    #[serde(deserialize_with = "Option::deserialize")]
    slope: Option<f64>,
    discount: f64,
    micro_change: Option<f64>,
    identified: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    published: Option<f64>,
    normal_lots: [Option<i64>; 2],
    before_consumption: [Option<f64>;2],
    start_ns: u64,
    jumps: std::sync::Arc<[f64]>,
    errors: std::sync::Arc<[f64]>,
    imbalance: f64,
    last_imbalance: Option<f64>,
    /// Slope of the published displacement in the imbalance.
    sensitivity: Option<f64>,
}

impl Origin {
    fn regressors(&self) -> [f64; 2] {
        [self.imbalance, self.x]
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Scores {
    last_end: u64,
    joint_mass: f64,
    // Published error = flow + liquidity + residual. Cross terms
    // remain signed. Row squares separate co-movement from marginal risk.
    components: [f64; 3],
    covariance: [[f64; 3]; 3],
    row_squares: f64,
    validation_mass: f64,
    validated: u64,
    validation_square: f64,
    mid_loss: f64,
    fair_loss: f64,
    fair_bias: f64,
    mid_bias: f64,
    mid_downside: [f64; 2],
    downside: [f64; 2],
    gain_mean: f64,
    comparison: Comparison,
    prediction_energy: f64,
    combination: Combination,
}

// Prospective labels share an origin and market clock. Raw totals are
// deliberately separate from discounted production risk moments.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
struct LossPanel {
    n: u64,
    mid: f64,
    micro: f64,
    hawkes: f64,
    directional: u64,
}
impl LossPanel {
    fn record(&mut self, y: f64, micro: f64, x: f64) {
        self.n += 1;
        self.mid += y*y;
        self.micro += (y-micro).powi(2);
        self.hawkes += (y-x).powi(2);
        self.directional += u64::from(x != 0.);
    }

    fn report(self) -> serde_json::Value {
        let mean = |value: f64| (self.n > 0).then(|| value / self.n as f64);
        let skill = |loss: f64, base: f64| (base > 0.).then(|| 1. - loss / base);
        serde_json::json!({
            "windows": self.n,
            "directional": self.directional,
            "mid_mse": mean(self.mid),
            "micro_mse": mean(self.micro),
            "hawkes_mse": mean(self.hawkes),
            "micro_vs_mid": skill(self.micro,self.mid),
            "hawkes_vs_mid": skill(self.hawkes,self.mid),
            "hawkes_vs_micro": skill(self.hawkes,self.micro)
        })
    }
}

// Conditional on observed consumption only. Positive values move against
// the passive side. The origin prediction precedes every qualifying print.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Consumption {
    n: u64,
    sum_x: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_yy: f64,
    sum_xy: f64,
    threatened_n: u64,
    threatened_sum_y: f64,
    post_sum: f64,
    threatened_post_sum: f64,
}
impl Consumption {
    fn record(&mut self, x: f64, y: f64, post: f64) {
        self.post_sum += post;
        self.n += 1;
        self.sum_x += x;
        self.sum_y += y;
        self.sum_xx += x * x;
        self.sum_yy += y * y;
        self.sum_xy += x * y;
        if x > 0. {
            self.threatened_n += 1;
            self.threatened_sum_y += y;
            self.threatened_post_sum += post;
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Signal {
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    signed: u64,
    hits: u64,
}

impl Signal {
    fn record(&mut self, o: &Origin, y: f64) {
        self.x += o.x;
        self.y += y;
        self.xx += o.x * o.x;
        self.xy += o.x * y;
        if y != 0. && o.x != 0. {
            self.signed += 1;
            self.hits += u64::from((y > 0.) == (o.x > 0.));
        }
    }
    fn report(&self, common: &LossPanel) -> serde_json::Value {
        let n = common.n as f64;
        let vx = n*self.xx - self.x*self.x;
        let vy = n*common.mid - self.y*self.y;
        let correlation = (vx > 0. && vy > 0.)
            .then(|| (n*self.xy-self.x*self.y)/(vx.sqrt()*vy.sqrt()));
        serde_json::json!({
            "n":common.n, "sum_x":self.x, "sum_y":self.y,
            "sum_xx":self.xx, "sum_yy":common.mid, "sum_xy":self.xy,
            "correlation":correlation,
            "slope":(self.xx > 0.).then(|| self.xy / self.xx),
            "signed_n":self.signed, "hits":self.hits,
            "hit_rate":(self.signed>0).then(|| self.hits as f64/self.signed as f64),
        })
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Comparison {
    attribution: Attribution,
    normal_flow: [FlowMoments; 2],
    paired_models: u64,
    model_ss: [f64; 3],
    signal: Signal,
    common: LossPanel,
    moving: LossPanel,
    micro_present: u64,
    identified: u64,
    directional: u64,
    consumption: [Consumption; 2],
}
impl Comparison {
    fn record(&mut self, o: &Origin, y: f64) {
        self.micro_present += u64::from(o.micro_change.is_some());
        self.identified += u64::from(o.identified);
        self.directional += u64::from(o.x != 0.);
        if !o.identified { return; }
        // The imbalance regression alone, once its slope is identified.
        if let Some(slope) = o.slope {
            let losses = [0., slope * o.imbalance, o.x].map(|p| (y - p).powi(2));
            if losses.iter().all(|x| x.is_finite()) {
                self.paired_models += 1;
                for (sum, loss) in self.model_ss.iter_mut().zip(losses) { *sum += loss; }
            }
        }
        self.attribution.record(y - o.x, o.errors.iter().sum());
        if let Some(micro) = o.micro_change {
            self.common.record(y, micro, o.x);
            self.signal.record(o, y);
            if y != 0. { self.moving.record(y, micro, o.x); }
        }
        // Each consuming side contributes at most one label per window.
        // Mixed windows belong to both condition sets, never two fills.
        for (s, sign) in [-1.,1.].into_iter().enumerate() {
            if let Some(lots) = o.normal_lots[s] {
                self.normal_flow[s].record(lots, y);
            }
            if let Some(before) = o.before_consumption[s] {
                self.consumption[s].record(sign * o.x, sign * y, sign * (o.last - before));
            }
        }
    }

    fn report(&self, matured: u64) -> serde_json::Value {
        serde_json::json!({
            "matured": matured, "error_ticks2":self.attribution, "micro_available":self.micro_present,
            "hawkes_identified":self.identified, "directional":self.directional,
            "signal":self.signal.report(&self.common), "common": self.common.report(), "moving": self.moving.report(),
            "paired_models":self.paired_models, "m0_m1_m2_ss":self.model_ss,
            "normal_flow_bid_ask": self.normal_flow,
            "consumption_bid_ask": self.consumption,
            "public_consumption_windows_bid_ask": self.consumption.map(|c| c.n),
            "public_adverse_ticks_bid_ask": self.consumption.map(|c|
                (c.n > 0).then(|| (c.sum_y - c.sum_x) / c.n as f64))
        })
    }
}

impl Scores {
    fn effective_windows(&self) -> f64 {
        self.validation_mass.powi(2) / self.validation_square
    }

    pub(super) fn weights(&self) -> [f64; 2] {
        self.combination.weights()
    }

    /// Coefficient sampling variance of the published displacement.
    pub(super) fn combination_variance(&self, weights: [f64; 2], regressors: [f64; 2]) -> Result<f64> {
        self.combination.variance(weights, regressors)
    }

    // Nothing is forecast, so the whole realized change is residual. The
    // estimator spread of the unmasked price stays as an upper bound.
    fn attribute_midpoint(&self, risk: &mut PriceRisk) {
        risk.weights = [0.; 2];
        risk.joint_mass = self.validation_mass;
        risk.validation_bias = self.mid_bias;
        risk.innovation_means = [0., 0., self.mid_bias];
        risk.innovation_covariance = [[0.; 3]; 3];
        risk.innovation_covariance[2][2] = (self.mid_loss - self.mid_bias.powi(2)).max(0.);
        risk.count_diagonal_mse = 0.;
        risk.count_cross_mse = 0.;
    }

    fn gain_per_second(&self, horizon: u64) -> Option<f64> {
        let score = self.gain_mean * 1e9 / horizon as f64;
        (self.validation_mass > 0. && score.is_finite()).then_some(score)
    }

    fn record(&mut self, o: &Origin) -> Result<()> {
        if o.end <= self.last_end || !o.discount.is_finite() || o.discount < 0. {
            return Err("invalid fair window chronology or discount".into());
        }
        let decay = (-o.discount * (o.end - self.last_end) as f64 * 1e-9).exp();
        let y = o.last - o.start;
        let e = y - o.change;
        let gain = o.change * (2. * y - o.change);
        if ![gain, y*y, e*e, o.change*o.change].iter().all(|v| v.is_finite()) {
            return Err("invalid realized price loss".into());
        }
        // Scored above with the origin's coefficients. This label reaches
        // only the coefficients of later origins.
        self.combination = self.combination.with(decay, o.regressors(), y)?;
        self.last_end = o.end;
        self.validated = self.validated.saturating_add(1);
        let retained = self.validation_mass * decay;
        self.validation_mass = retained + 1.;
        self.validation_square = self.validation_square * decay * decay + 1.;
        self.comparison.record(o, y);
        for (mean, value) in [
            (&mut self.gain_mean, gain),
            (&mut self.prediction_energy, o.change*o.change),
            (&mut self.mid_loss, y*y),
            (&mut self.fair_loss, e*e),
            (&mut self.fair_bias, e),
            (&mut self.mid_bias, y),
        ] {
            // Avoid cancellation when nearly all old mass has expired.
            *mean = if retained < 1. {
                value + (*mean - value) * (retained / self.validation_mass)
            } else {
                *mean + (value - *mean) / self.validation_mass
            };
        }
        for (s, sign) in [-1., 1.].into_iter().enumerate() {
            let mid_loss = (sign * y).max(0.);
            self.mid_downside[s] = self.mid_downside[s] * (retained / self.validation_mass)
                + mid_loss.powi(2) / self.validation_mass;
            let loss = (sign * e).max(0.);
            self.downside[s] = self.downside[s] * (retained / self.validation_mass) + loss * loss / self.validation_mass;
        }
        // Price labels do not depend on a simultaneous depth update.
        self.joint_mass *= decay;
        if let (Some(terminal), Some(sensitivity)) = (o.last_imbalance, o.sensitivity) {
            let hawkes = o.weights[1];
            let flow = hawkes * o.errors.iter().sum::<f64>();
            let liquidity = sensitivity * (terminal - o.imbalance);
            let v = [flow, liquidity, e - flow - liquidity];
            // Keep the valid price label even when an optional component
            // overflows. Publish the joint moments only as a complete set.
            let mass = self.joint_mass + 1.;
            let share = 1. / mass;
            let retained = self.joint_mass / mass;
            let delta: [f64; 3] = std::array::from_fn(|i| v[i] - self.components[i]);
            let mut components = self.components;
            let mut covariance = self.covariance;
            for i in 0..3 {
                components[i] += share * delta[i];
                for j in 0..3 {
                    covariance[i][j] =
                        retained * (self.covariance[i][j] + share * delta[i] * delta[j]);
                }
            }
            let squares = self.row_squares
                + (hawkes * hawkes * o.errors.iter().map(|x| x*x).sum::<f64>() - self.row_squares) * share;
            if !squares.is_finite() || components.iter().chain(covariance.iter().flatten()).any(|x| !x.is_finite()) {
                return Err("nonfinite forecast attribution".into());
            }
            self.joint_mass = mass;
            self.components = components;
            self.covariance = covariance;
            self.row_squares = squares;
        }
        Ok(())
    }

    /// Every variance is already in units of the published displacement.
    pub(super) fn apply(
        &self,
        f: &mut Fair,
        parameter_parts: [f64; 4],
        combination: f64,
    ) -> Result<()> {
        let parameter: f64 = parameter_parts.iter().sum();
        let n = self.effective_windows();
        let impact = f.impact_se_ticks.powi(2);
        let covariance = self.covariance;
        f.risk = PriceRisk {
            weights: f.risk.weights,
            regressors: f.risk.regressors,
            combination,
            estimator_sigma_ticks: [0.; 6],
            variance_bounds: [0.; 2],
            dependence_upper: 0.,
            parameter,
            parameter_parts,
            unresolved_sensitivity_ticks: 0.,
            impact,
            joint_mass: self.joint_mass,
            impact_diagonal: 0.,
            impact_cross: 0.,
            validation_bias: self.fair_bias,
            innovation_means: self.components,
            innovation_covariance: covariance,
            count_diagonal_mse: self.row_squares,
            count_cross_mse: covariance[0][0] + self.components[0].powi(2) - self.row_squares,
            validation_windows: n,
        };
        f.paired_windows = self.validated;
        f.effective_windows = n;
        f.mid_mse = self.mid_loss;
        f.price_mse = self.fair_loss;
        f.downside_mse = self.downside;
        f.fair_skill = (self.mid_loss > 0.).then(|| self.gain_mean / self.mid_loss);
        // Forecast uncertainty is epistemic. The paired future return
        // variance is market risk and is never added to it as a second MSE.
        // The separate learners do not identify their mutual correlations.
        // The sharp supremum over all PSD correlation matrices is attained
        // when the signed forecast perturbations are perfectly aligned.
        let [a, b, c, d] = parameter_parts.map(f64::sqrt);
        let parts = [a, b, c, d, impact.sqrt(), combination.sqrt()];
        if parts.iter().any(|x| !x.is_finite()) {
            return Err("invalid estimator dispersion".into());
        }
        let upper = parts.iter().sum::<f64>();
        let largest = parts.iter().copied().fold(0., f64::max);
        f.risk.estimator_sigma_ticks = parts;
        // Sharp PSD bounds with fixed marginal variances and unknown correlations.
        f.risk.variance_bounds = [(2. * largest - upper).max(0.).powi(2), upper.powi(2)];
        f.uncertainty_ticks = upper;
        f.risk.dependence_upper = (upper.powi(2) - parameter - impact - combination).max(0.);
        f.error_rate = f.price_mse * 1e9 / f.horizon_ns as f64;
        if !(f.price.is_finite()
            && f.price > 0.
            && f.uncertainty_ticks.is_finite()
            && f.horizon_qv.is_finite()
            && f.lag_qv.is_finite()
            && f.error_rate.is_finite()
            && covariance.iter().flatten().all(|v| v.is_finite()))
        {
            return Err("invalid forward risk moments".into());
        }
        Ok(())
    }
}

/// As many windows. A longer horizon matures fewer in the same clock time
/// and could never catch up, so it may instead cover as much of that time,
/// once a residual is left beside two coefficients.
fn enough_evidence((next, n): (u64, f64), (current, held): (u64, f64)) -> bool {
    n >= held || (next > current && n > 2. && n * next as f64 >= held * current as f64)
}

impl Calibration {
    pub(crate) fn reset_basis(&mut self) {
        // A completed midpoint plateau belongs to the instrument, not the
        // Hawkes parameter coordinates. Never bridge an incomplete interval.
        let price_clock = self.price_clock.censored();
        *self = Self {price_clock, research: self.research.take(), ..Default::default()};
    }

    // Frozen jump contributions are indexed by market row. A new aligned
    // quantity class within the same basis cannot change an open label.
    pub(crate) fn trade(&mut self, side: i8, row: Option<usize>, now: u64, normal: Option<i64>, features: Option<&[f64]>) -> Result<()> {
        for o in self.pending.values_mut().filter(|o| now <= o.end) {
            // EventKind::impact_index uses Ask then Bid at every level.
            if now <= o.start_ns { continue; }
            let side_index = usize::from(side > 0);
            let volume = &mut o.normal_lots[side_index];
            *volume = volume.zip(normal).and_then(|(v, q)| v.checked_add(q));
            o.before_consumption[side_index].get_or_insert(o.last);
            let Some(row) = row else { continue };
            if let Some(audit) = &mut o.audit { audit.trade(row, features); }
            let jump = o.jumps.get(row).ok_or("missing frozen trade impact")?;
            *std::sync::Arc::make_mut(&mut o.errors)
                .get_mut(row)
                .ok_or("missing frozen count exposure")? += jump;
        }
        Ok(())
    }

    // Only an actual paired return on the release clock identifies its
    // whole-book contribution. No neighboring horizon is substituted.
    pub(super) fn inventory_mid_qv(&self, ns: u64) -> Option<f64> {
        let score = self.scores.get(&ns)?;
        (score.validated > 0).then_some(score.mid_loss)
    }

    pub(super) fn use_masked_mid(&self, f: &mut Fair) -> Result<()> {
        let score = self.scores.get(&f.horizon_ns).ok_or("missing chosen mid horizon")?;
        f.price = f.mid;
        f.fair_skill = (score.mid_loss > 0.).then_some(0.);
        score.attribute_midpoint(&mut f.risk);
        f.price_mse = score.mid_loss;
        f.downside_mse = score.mid_downside;
        f.error_rate = score.mid_loss * 1e9 / f.horizon_ns as f64;
        Ok(())
    }

    pub(super) fn select(
        &self,
        model: &Model,
        upper: u64,
    ) -> Result<(u64, &Scores)> {
        if self.basis != model.market_basis_ref()? {
            return Err("Fair Value basis warming".into());
        }
        // The public clock is independent of order state. Each required
        // operation is checked once, when integrating its actual latency law.
        let h = self.price_horizon_ns.ok_or("no completed midpoint interval")?;
        if h > upper { return Err("midpoint horizon outside pricing support".into()); }
        let scores = self.scores.get(&h).filter(|s| s.validated > 0)
            .ok_or("midpoint horizon has no mature price label")?;
        Ok((h,scores))
    }

    fn update_horizons(&mut self, measured: u64, support: u64) {
        let current = self.price_horizon_ns.get_or_insert(measured);
        let priced = *current;
        if *current > support {
            *current = measured;
        }
        let windows = |h: u64| self.scores.get(&h)
            .filter(|s| s.validated > 0).map_or(0., Scores::effective_windows);
        if let Some(next) = self.next_price_horizon_ns {
            // A measurement across the current clock refutes the candidate.
            if next > support || measured == *current || (measured > *current) != (next > *current) {
                self.next_price_horizon_ns = None;
            } else if windows(next) > 0. && enough_evidence((next, windows(next)), (*current, windows(*current))) {
                *current = next;
                self.next_price_horizon_ns = None;
            }
        }
        if *current != measured && self.next_price_horizon_ns.is_none() {
            self.next_price_horizon_ns = Some(measured);
        }
        // A horizon that starts here inherits the imbalance evidence of the
        // one priced so far, never its forecast losses.
        let current = *current;
        for to in [Some(current), self.next_price_horizon_ns].into_iter().flatten() {
            if to == priced || self.scores.contains_key(&to) { continue; }
            let Some(source) = self.scores.get(&priced) else { continue };
            let combination = source.combination.transferred(priced, to);
            if combination == Combination::default() { continue; }
            let score = Scores { last_end: source.last_end, combination, ..Scores::default() };
            // A window opened before that evidence closed shares its moves.
            if self.pending.get(&to).is_some_and(|o| o.start_ns < score.last_end) {
                self.pending.remove(&to);
                self.interrupted += 1;
            }
            std::sync::Arc::make_mut(&mut self.scores).insert(to, score);
        }
        // The inventory clock keeps its own label; kernel decays are
        // integration parameters, not competing price horizons.
        let scales = &mut self.public_ns;
        scales.clear();
        scales.push(current);
        scales.extend(self.next_price_horizon_ns);
        scales.push(support);
        scales.sort_unstable();
        scales.dedup();
        self.support_ns = support;
        self.retire_scores();
    }

    fn retire_scores(&mut self) {
        let active=&self.public_ns;
        if self.scores.keys().any(|h|active.binary_search(h).is_err()) {
            std::sync::Arc::make_mut(&mut self.scores).retain(|h,_|active.binary_search(h).is_ok());
        }
    }

    pub(crate) fn observe_clock(&mut self, model: &Model, now: u64, mid: f64, until: u64) {
        if let Ok(response) = &model.public_response {
            self.price_clock.observe(now, mid, until, response.forgetting_per_second);
        } else {
            self.price_clock.last = None;
            self.price_clock.changed_at = None;
        }
    }

    pub(crate) fn observe<'a>(
        &mut self,
        model: &Model,
        now: u64,
        mid: f64,
        until: u64,
        micro: impl FnOnce() -> Option<f64>,
        features: &[f64],
        memory: impl FnOnce() -> Result<&'a [Vec<f64>]>,
    ) -> Result<Option<crate::control::evaluation::LiveForecast>> {
        let basis = model.market_basis_ref()?;
        if self.basis != basis {
            let clock = std::mem::take(&mut self.price_clock);
            self.reset_basis();
            self.price_clock = clock;
            self.basis = basis.to_owned();
        }
        self.opened = None;
        self.last_failure = None;
        let imbalance = *features.get(1).ok_or("missing measured imbalance")?;
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        let mut due = Vec::new();
        let support = support_ns(response.maximum_seconds)?;
        if let Some(ns) = self.price_clock.horizon() {
            self.update_horizons(ns.min(support), support);
        } else {
            // Inventory observations need no directional price clock.
            self.support_ns = support;
            self.public_ns.clear();
            self.public_ns.push(support);
            self.retire_scores();
        }
        for &h in &self.public_ns {
            if !self.pending.contains_key(&h) { due.push(h); }
        }
        if due.is_empty() {
            return Ok(None);
        }
        let law = &model.market;
        if !law.adaptive_joint() {
            return Err("invalid joint basis".into());
        }
        let memory = memory()?;
        let (base, _) = super::super::condition::intensities(law, memory, features)?;
        let op = response.operator(&law.parameters)?;
        let cut = response.impact_cut(features)?;
        let marks = &cut.moments;
        op.numerical_check(memory, &base, marks)?;
        let stationary = &op.stationary;
        let jumps: std::sync::Arc<[f64]> = marks.iter().map(|c| c.jump_ticks).collect();

        // Selection reads matured scores only. Pass the counts of the
        // selected origin directly to evaluation, never across cuts.
        let selected = self.select(model, support).ok().map(|(h, _)| h);
        let identified = marks.iter().any(|c| c.distinct_time_mass > 0.);
        let audit = self.research.as_ref().map(|_| std::sync::Arc::new(response.classes.clone()));
        let micro = micro();
        let mut live = None;
        for h in due {
            let counts = match op.conditional_marks(memory, &base, h) {
                Ok(counts) => counts,
                Err(error) => { self.window_failure = Some((h, error)); continue; }
            };
            let mut errors = vec![0.; jumps.len()];
            let mut count = [0.; 2];
            let mut raw = 0.;
            let mut qv = 0.;
            let mut mix_sensitivity = 0.;
            let mut stationary_shift = 0.;
            let mut contribution = [0.; 2];
            for (i, (channel, n)) in law.parameters.channels.iter().zip(counts.iter().copied()).enumerate() {
                if let Some(j) = channel.kind.impact_index() {
                    errors[j] = -n * jumps[j];
                    // Count innovations above still use gross exposure.
                    let directional = excess(n, stationary[i], h);
                    let shift = directional * jumps[j];
                    if audit.is_some() {
                        stationary_shift += stationary[i] * jumps[j] * (h as f64 * 1e-9);
                    }
                    contribution[j % 2] += shift;
                    if selected == Some(h) {
                        count[j % 2] += n;
                        raw += shift;
                        qv += n * marks[j].second;
                    }
                    mix_sensitivity += directional * cut.imbalance_slopes[j];
                }
            }
            // Score the displacement representable by the published price.
            let x = projected_price(mid, contribution) - mid;
            let score = self.scores.get(&h);
            let weights = score.map_or([0.; 2], Scores::weights);
            let change = combined_price(mid, weights, [imbalance, x]) - mid;
            let sensitivity = match op.imbalance_sensitivity(&law.parameters, features, h, &jumps) {
                Ok(slope) => Some(weights[0] + weights[1] * (mix_sensitivity + slope)),
                Err(error) => { self.window_failure = Some((h, error)); None }
            };
            // An empty projection measures mid risk but has no mark law
            // to freeze as the live/reference comparison.
            if selected == Some(h) && response.impacts.iter().any(Option::is_some) {
                live = Some(crate::control::evaluation::LiveForecast {
                    horizon: h, change, moments: (count, raw, qv),
                });
            }
            let origin = Origin {
                    audit: audit.as_ref().map(|classes| PathAudit {
                        classes: classes.clone(), stationary: stationary_shift, dynamic: identified.then_some(0.),
                    }),
                    end: now.checked_add(h).ok_or("forecast clock overflow")?,
                    valid_until: until,
                    start: mid,
                    start_ns: now,
                    micro_change: micro.filter(|p| p.is_finite()).map(|p| p-mid),
                    identified,
                    published: live.as_ref().filter(|v| v.horizon == h).map(|v| v.change),
                    slope: score.and_then(|s| s.combination.imbalance_slope()),
                    weights,
                    change,
                    normal_lots: [Some(0); 2], before_consumption: [None;2],
                    last: mid,
                    x,
                    discount: response.forgetting_per_second,
                    jumps: jumps.clone(),
                    errors: errors.into(),
                    imbalance,
                    last_imbalance: Some(imbalance),
                    sensitivity,
                };
            self.pending.insert(h,origin);
        }
        self.opened = live.as_ref().map(|f| (now, f.horizon, mid, f.change));
        Ok(live)
    }

    pub(crate) fn refuse(&mut self, reason: String) {
        self.opened = None;
        self.last_failure = Some(reason);
    }
    // Only completed public durations and unreported measurements cross a
    // basis change. Predictions and unfinished durations do not.
    pub(crate) fn carry_measurements(&mut self, previous: &Self) {
        self.price_clock = previous.price_clock.censored();
        self.research.clone_from(&previous.research);
    }
    /// The first read enables collection. Subsequent reads consume deltas
    /// including horizons and bases retired between successive reports.
    pub(crate) fn drain_research(&mut self) -> serde_json::Value {
        let mut rows = Vec::new();
        for (basis, panels) in self.research.replace(Default::default()).map(std::sync::Arc::unwrap_or_clone).unwrap_or_default() {
            for ((horizon_ns, selected), (matured, panel, labels)) in panels {
                let windows: Vec<SelectedWindow> = labels.iter().filter_map(|label| {
                    label["identified"].as_bool()?.then_some(())?;
                    Some((label["start_ns"].as_u64()?, label["mid"].as_f64()?, label["x"].as_f64()?,
                        label["published"].as_f64()?, label["y"].as_f64()?))
                }).collect();
                rows.push(serde_json::json!({
                    "selected_windows":windows,
                    "basis": basis, "horizon_ns": horizon_ns, "selected_at_origin": selected,
                    "selected_labels":labels, "comparison": panel.report(matured)
                }));
            }
        }
        serde_json::Value::Array(rows)
    }
    pub(crate) fn diagnostics(&self) -> serde_json::Value {
        let rows: Vec<_> = self
            .scores
            .iter()
            .map(|(&ns, s)| serde_json::json!({
                "horizon_ns":ns,"effective_windows":s.effective_windows(),
                "prediction_energy_ticks2":s.prediction_energy,"paired_gain":s.gain_mean,"paired":s.validated,"gain_ticks2_per_second":s.gain_per_second(ns),
                "imbalance_hawkes_weights":s.weights(),"imbalance_slope":s.combination.imbalance_slope(),
                "comparison":s.comparison.report(s.validated)
            }))
            .collect();
        serde_json::json!({"measured_price_residual_ns":self.price_clock.horizon(),"public_ns":self.public_ns,"support_ns":self.support_ns,"price_horizon_ns":self.price_horizon_ns,"next_price_horizon_ns":self.next_price_horizon_ns,
        "basis":self.basis, "basis_all_horizons":self.basis_panel.report(self.basis_matured),
        "masked_mid":self.masked.report(), "interrupted_windows":self.interrupted,"expired_windows":self.expired,
        "last_window_failure":self.window_failure,"open_windows":self.pending.len(),"failure":self.last_failure,"scores":rows,
        "latest_public_prediction":self.opened.map(|(origin,horizon,mid,change)|serde_json::json!({
            "origin_ns":origin,"horizon_ns":horizon,"price_ticks":mid+change,"predicted_change_ticks":change
        }))})
    }
    pub(crate) fn horizons(&self) -> &[u64] { &self.public_ns }

    pub(crate) fn paired(&self, basis: &str) -> u64 {
        if self.basis != basis {
            return 0;
        }
        self.scores
            .values()
            .map(|s| s.validated)
            .max()
            .unwrap_or(0)
    }
    // A newer ticker identifies a label, but not a fresh depth covariate.
    // A ticker-only endpoint supports loss evaluation, not joint attribution.
    pub(crate) fn advance_labels(&mut self, now: u64, mid: f64, until: u64, imbalance: Option<f64>) {
        self.opened = None;
        self.masked.advance(now, mid, until, imbalance.is_none(), &self.public_ns);
        let label = |o: &Origin, y:f64| {
                                let count_error = o.errors.iter().sum::<f64>();
                                serde_json::json!({
                                    "start_ns":o.start_ns,"end_ns":o.end,"available_ns":now,"mid":o.start,
                                    "x":o.x,"m1":o.slope.map(|b| b * o.imbalance),"published":o.published,"micro":o.micro_change,"identified":o.identified,
                                    "y":y,"imbalance":o.imbalance,
                                    "e_n":count_error,
                                    "stationary_ticks":o.audit.as_ref().map(|a|a.stationary),
                                    "dynamic_ticks":o.audit.as_ref().and_then(|a|a.dynamic),
                                    "before_consumption":o.before_consumption
                                })
        };
        let mut advance = |h:u64, o:&mut Origin| {
            // A quote can meet the previous expiry but cannot bridge a gap.
            if now <= o.end {
                if now < o.start_ns || o.valid_until < now {
                    self.expired += 1;
                    return false;
                }
                o.last = mid;
                o.last_imbalance = imbalance;
                o.valid_until = until;
            }
            if now >= o.end {
                if o.valid_until <= o.end {
                    self.expired += 1;
                    return false;
                }
                let score = std::sync::Arc::make_mut(&mut self.scores).entry(h).or_default();
                match score.record(o) {
                    Ok(()) => {
                        self.basis_matured += 1;
                        let y = o.last - o.start;
                        self.basis_panel.record(o, y);
                        if let Some(rows) = &mut self.research {
                            let rows=std::sync::Arc::make_mut(rows);
                            let panels = match rows.get_mut(&self.basis) {
                                Some(panels) => panels,
                                None => rows.entry(self.basis.clone()).or_default(),
                            };
                            let (n, panel, labels) = panels.entry((h, o.published.is_some())).or_default();
                            *n += 1;
                            panel.record(o, y);
                            if o.published.is_some() {
                                labels.push_back(std::sync::Arc::new(label(o,y)));
                            }
                        }
                    }
                    Err(error) => self.window_failure = Some((h, error)),
                }
                return false;
            }
            true
        };
        self.pending.retain(|&h,o| advance(h,o));
    }
    /// The feeds of an unbroken stream disagree at this cut, or a quote is
    /// out of date. This is no observation: whatever is open carries its own
    /// validity bound, and the next cut settles or expires it. Censoring
    /// here would drop exactly the moves that reach the depth feed first.
    pub(crate) fn hold(&mut self) {
        self.opened = None;
    }
    /// A broken public stream, or an external price hidden behind our own
    /// display. Only open intervals and windows are lost. Closed windows
    /// keep the imbalance and the change they paired.
    pub(crate) fn interrupt(&mut self) {
        self.interrupted += self.pending.len() as u64;
        self.price_clock.last = None;
        self.price_clock.changed_at = None;
        self.masked.pending.clear();
        self.pending.clear();
        self.opened = None;
    }
}

#[test]
fn negative_skill_remains_visible_in_diagnostics() {
    let s = Scores { validation_mass: 1., gain_mean: -0.25, ..Scores::default() };
    assert!(s.gain_per_second(10).is_some_and(|score| score < 0.));
    assert!(Scores::default().gain_per_second(10).is_none());
}

#[test]
fn zero_displacement_beats_harmful_displacement() {
    let mut scores = Scores::default();
    let mut origin = Origin {
        audit: None,
        end: 10, valid_until: 11, start: 100., last: 101., x: 0., discount: 0.,
        micro_change: None, start_ns: 0, identified:true, published: Some(0.), slope: None, weights: [0., 1.], change: 0., normal_lots: [Some(0); 2], before_consumption: [None;2],
        jumps: vec![].into(), errors: vec![].into(), imbalance: 0., last_imbalance: None, sensitivity: None,
    };
    scores.record(&origin).unwrap();
    assert_eq!(scores.mid_loss, 1.);
    assert_eq!(scores.fair_loss, 1.);
    assert_eq!(scores.gain_per_second(10), Some(0.));
    let mut tested = Scores::default();
    origin.last = origin.start;
    origin.change = 0.01;
    tested.record(&origin).unwrap();
    assert!(tested.gain_per_second(10) < scores.gain_per_second(10));
    origin.end += 10;
    origin.change = 0.;
    tested.record(&origin).unwrap();
    assert!(tested.prediction_energy > 0.);
}

#[test]
fn common_origins_do_not_impute_missing_prices_or_double_count_consumption() {
    let mut c = Calibration::default();
    c.pending.insert(10, Origin {
        audit: None,
        end: 10, valid_until: 20, start: 100., last: 100., x: 0.5, discount: 0.,
        micro_change: Some(0.25), start_ns: 1, identified: true, published: Some(0.), slope: None, weights: [0., 1.], change: 0., normal_lots: [Some(0); 2], before_consumption: [None;2],
        jumps: vec![0., 0.].into(), errors: vec![0., 0.].into(), imbalance: 0., last_imbalance: None, sensitivity: None,
    });
    c.trade(1,Some(0),1, Some(1), None).unwrap();
    c.trade(-1,None,2, Some(1), None).unwrap();
    assert_eq!(c.pending[&10].before_consumption,[Some(100.),None]);
    c.pending.get_mut(&10).unwrap().last = 99.5;
    let frozen=c.clone();
    assert!(std::sync::Arc::ptr_eq(&frozen.pending[&10].errors,&c.pending[&10].errors));
    c.trade(-1,Some(1),3, Some(1), None).unwrap();
    assert!(std::sync::Arc::ptr_eq(&frozen.pending[&10].jumps,&c.pending[&10].jumps));
    assert!(!std::sync::Arc::ptr_eq(&frozen.pending[&10].errors,&c.pending[&10].errors));
    assert_eq!(c.pending[&10].before_consumption[0], Some(100.));
    c.trade(1,Some(0),11, Some(1), None).unwrap();
    let mut missing = c.pending[&10].clone();
    assert_eq!(c.drain_research(), serde_json::json!([]));
    c.advance_labels(10,99.,20,None);
    missing.end = 20;
    missing.micro_change = None;
    missing.identified = false;
    c.pending.insert(10,missing);
    c.advance_labels(20,101.,30,None);
    let s = &c.scores[&10];
    assert_eq!(s.validated,2);
    let q = &s.comparison;
    assert_eq!(q.common.n,1);
    assert_eq!(q.moving.n,1);
    assert_eq!(q.consumption.map(|c| c.n), [1,0]);
    assert_eq!(q.consumption[0].threatened_n, 0);
    assert_eq!(q.report(2)["public_adverse_ticks_bid_ask"][0], 1.5);
    let r = q.common.report();
    assert_eq!(r["hawkes_vs_mid"], -1.25);
    assert_eq!(r["micro_mse"], 1.5625);
    assert!(LossPanel::default().report()["hawkes_vs_mid"].is_null());
    std::sync::Arc::make_mut(&mut c.scores).clear();
    c.interrupt();
    assert_eq!(c.basis_matured, 2);
    assert_eq!(c.basis_panel.common.n, 1);
    let rows = c.drain_research();
    assert_eq!(rows[0]["horizon_ns"], 10);
    assert_eq!(rows[0]["selected_at_origin"], true);
    assert_eq!(rows[0]["selected_windows"][0][3], 0.);
    assert_eq!(rows[0]["comparison"], c.basis_panel.report(2));
    let labels = rows[0]["selected_labels"].as_array().unwrap();
    assert_eq!(labels.len(), 2);
    assert_eq!(labels[1]["identified"], false);
    assert!(labels[1]["micro"].is_null());
    assert_eq!(labels[1]["available_ns"], 20);
    assert_eq!(c.drain_research(), serde_json::json!([]));
}

#[test]
fn horizon_energy_tracks_published_displacement_after_forgetting() {
    let mid = 6003.5;
    let mut o = Origin {
        audit: None,
        end: 1_000_000_000, valid_until: u64::MAX, start: mid, last: mid, x: 0., discount: 0.,
        micro_change: None, start_ns: 0, identified:true, published: Some(0.), slope: None, weights: [0., 1.], change: 1., normal_lots: [Some(0); 2], before_consumption: [None;2],
        jumps: vec![].into(), errors: vec![].into(), imbalance: 0., last_imbalance: None, sensitivity: None,
    };
    let mut s = Scores::default();
    s.record(&o).unwrap();
    o.end += 1_000_000_000;
    o.discount = 1000.;
    o.change = projected_price(mid, [-1e-11, 0.]) - mid;
    s.record(&o).unwrap();
    assert!(o.change < 0.);
    assert_eq!(s.prediction_energy, o.change * o.change);
    assert_eq!(s.gain_mean, -s.prediction_energy);
    o.end += 1_000_000_000;
    o.change = projected_price(mid, [-1e-14, 0.]) - mid;
    s.record(&o).unwrap();
    assert_eq!(s.gain_per_second(1_000_000_000), Some(0.));
}

#[test]
fn consumption_uses_frozen_direction_even_when_realized_sign_reverses() {
    let mut s = Scores::default();
    let mut o = Origin {
        audit: None,
        end: 10, valid_until: 11, start: 100., last: 102., x: 0.5, discount: 0.,
        micro_change: Some(-0.25), start_ns: 0, identified: true, published: Some(0.), slope: None, weights: [0., 1.], change: 0., normal_lots: [Some(0); 2], before_consumption: [None,Some(100.)],
        jumps: vec![].into(), errors: vec![].into(), imbalance: 0., last_imbalance: None, sensitivity: None,
    };
    s.record(&o).unwrap();
    o.end = 20;
    o.last = 99.;
    s.record(&o).unwrap();
    let signal = &s.comparison.signal;
    assert_eq!((signal.signed, signal.hits), (2, 1));
    assert!(signal.report(&s.comparison.common)["correlation"].is_null());
    let ask = s.comparison.consumption[1];
    assert_eq!((ask.n, ask.threatened_n), (2, 2));
    assert_eq!((ask.sum_x, ask.threatened_sum_y, ask.sum_xy), (1., 1., 0.5));
}

#[test]
fn price_horizon_waits_for_equal_evidence_and_support_is_not_a_competing_clock() {
    let mut c = Calibration::default();
    let windows = |c: &mut Calibration, h: u64, n: u64| {
        let s = std::sync::Arc::make_mut(&mut c.scores).entry(h).or_default();
        (s.validated, s.validation_mass, s.validation_square) = (n, n as f64, n as f64);
    };
    c.update_horizons(10, 100);
    windows(&mut c, 100, 50);
    windows(&mut c, 10, 3);
    c.update_horizons(20, 100);
    c.update_horizons(30, 100);
    assert_eq!(c.price_horizon_ns, Some(10));
    assert_eq!(c.horizons(), &[10,20,100]);
    // One matured label never displaces three.
    for n in [1, 2] {
        windows(&mut c, 20, n);
        c.update_horizons(30, 100);
        assert_eq!(c.price_horizon_ns, Some(10));
    }
    windows(&mut c, 20, 3);
    c.update_horizons(30, 100);
    assert_eq!(c.price_horizon_ns, Some(20));
    assert_eq!(c.horizons(), &[20,30,100]);
    // A longer horizon needs the same covered time, not the same count.
    assert!(!enough_evidence((30, 33.), (10, 100.)));
    assert!(enough_evidence((30, 34.), (10, 100.)));
    assert!(!enough_evidence((1000, 1.), (10, 3.)));
    assert!(!enough_evidence((5, 99.), (10, 100.)));
    // A longer candidate cannot block a clock now measured shorter.
    c.update_horizons(15, 100);
    assert_eq!(c.horizons(), &[15,20,100]);
    c.update_horizons(5, 5);
    assert_eq!(c.horizons(), &[5]);
    assert_eq!(c.price_horizon_ns, Some(5));
    assert!(c.scores.is_empty());
}

#[test]
fn a_new_horizon_inherits_only_the_imbalance_evidence() {
    let mut c = Calibration::default();
    c.update_horizons(10, 100);
    let combination = (0..4).try_fold(Combination::default(), |m, _| m.with(1., [0.5, 1.], 1.)).unwrap();
    let priced = Scores { last_end: 7, validated: 4, combination, ..Scores::default() };
    std::sync::Arc::make_mut(&mut c.scores).insert(10, priced);
    c.update_horizons(20, 100);
    let next = &c.scores[&20];
    assert_eq!((next.last_end, next.validated), (7, 0));
    // Four windows of half the length count as two and keep their slope.
    assert_eq!(next.combination.imbalance_slope(), Some(2.));
    assert_eq!(next.weights(), [2., 0.]);
    // It cannot price before a label of its own matures.
    assert_eq!(c.price_horizon_ns, Some(10));
}

#[cfg(test)]
fn open_window(start_ns: u64, end: u64, valid_until: u64) -> Origin {
    Origin {
        audit: None,
        end, valid_until, start: 100., last: 100., x: 0., slope: None, weights: [0.; 2], change: 0., discount: 0.,
        micro_change: None, start_ns, identified: true, published: None, normal_lots: [Some(0); 2], before_consumption: [None;2],
        jumps: vec![].into(), errors: vec![].into(), imbalance: 0.1, last_imbalance: None, sensitivity: None,
    }
}

#[test]
fn inherited_evidence_never_shares_a_move_with_an_open_window() {
    for (opened, kept) in [(15, false), (20, true)] {
        let mut c = Calibration::default();
        c.update_horizons(20, 100);
        c.pending.insert(10, open_window(opened, opened + 10, 100));
        let combination = (0..4).try_fold(Combination::default(), |m, _| m.with(1., [0.1, 0.], 3.)).unwrap();
        std::sync::Arc::make_mut(&mut c.scores)
            .insert(20, Scores { last_end: 20, validated: 4, combination, ..Scores::default() });
        c.update_horizons(10, 100);
        assert_eq!(c.pending.contains_key(&10), kept);
        assert_eq!(c.interrupted, u64::from(!kept));
    }
}

#[test]
fn a_held_cut_neither_labels_nor_drops_a_window_but_a_break_does() {
    let mut c = Calibration::default();
    c.pending.insert(10, open_window(5, 15, 30));
    c.hold();
    assert_eq!((c.pending.len(), c.interrupted), (1, 0));
    // The next cut settles it on the price it carried through its end.
    c.advance_labels(16, 101., 40, Some(0.));
    assert_eq!((c.pending.len(), c.basis_matured, c.expired), (0, 1, 0));
    assert_eq!(c.scores[&10].mid_loss, 0.);
    // A quote that lapsed before the end is no label.
    c.pending.insert(10, open_window(20, 30, 25));
    c.hold();
    c.advance_labels(31, 101., 40, Some(0.));
    assert_eq!((c.pending.len(), c.basis_matured, c.expired), (0, 1, 1));
    c.pending.insert(10, open_window(40, 50, 60));
    c.interrupt();
    assert_eq!((c.pending.len(), c.interrupted), (0, 1));
}

#[test]
fn published_price_is_scored_before_its_label_moves_the_coefficients() {
    let mut s = Scores::default();
    let mut o = Origin {
        audit: None,
        end: 10, valid_until: 11, start: 100., last: 102., x: -1., slope: None, weights: [0.; 2], change: 0., discount: 0.,
        micro_change: None, start_ns: 0, identified: true, published: Some(0.), normal_lots: [Some(0); 2], before_consumption: [None;2],
        jumps: vec![1.].into(), errors: vec![4.].into(), imbalance: 1., last_imbalance: Some(1.), sensitivity: Some(0.),
    };
    assert_eq!(s.weights(), [0.; 2]);
    s.record(&o).unwrap();
    // One window identifies no coefficient: the next origin is the midpoint.
    assert_eq!((s.weights(), s.fair_loss), ([0.; 2], 4.));
    o.end = 20;
    s.record(&o).unwrap();
    // The imbalance earns its slope, the opposed Hawkes earns none.
    assert_eq!(s.weights(), [2., 0.]);
    assert_eq!((s.fair_loss, s.gain_mean, s.prediction_energy), (4., 0., 0.));
    (o.end, o.weights, o.change) = (30, s.weights(), 2.);
    s.record(&o).unwrap();
    assert_eq!((s.fair_loss, s.mid_loss, s.gain_mean), (4. - 4. / 3., 4., 4. / 3.));
    // Count surprises of an unused Hawkes forecast explain no error.
    assert_eq!((s.components[0], s.row_squares), (0., 0.));
}

#[test]
fn masked_midpoint_does_not_inherit_the_published_attribution() {
    let s = Scores { validation_mass: 3., mid_loss: 5., mid_bias: 1., fair_bias: 9., ..Scores::default() };
    let mut risk = PriceRisk {
        weights: [2., 1.], validation_bias: 9., innovation_means: [7., 1., 1.],
        innovation_covariance: [[1.; 3]; 3], count_diagonal_mse: 1., parameter: 3., ..PriceRisk::default()
    };
    s.attribute_midpoint(&mut risk);
    assert_eq!((risk.weights, risk.validation_bias, risk.count_diagonal_mse), ([0.; 2], 1., 0.));
    assert_eq!(risk.innovation_means.iter().sum::<f64>(), s.mid_bias);
    assert_eq!(risk.innovation_covariance.iter().flatten().sum::<f64>() + s.mid_bias.powi(2), s.mid_loss);
    assert_eq!(risk.parameter, 3.);
}

#[test]
fn price_clock_counts_completed_plateaus_not_depth_churn_or_gaps() {
    let mut clock = PriceClock::default();
    for (t, mid) in [(0, 2.), (2, 3.), (3, 3.), (5, 3.)] {
        clock.observe(t, mid, 30, 0.);
    }
    assert_eq!(clock.horizon(), None);
    clock.observe(6, 4., 30, 0.);
    assert_eq!(clock.horizon(), Some(2));
    clock.observe(18, 3., 30, 0.);
    assert_eq!(clock.horizon(), Some(5)); // (4²+12²)/(2*(4+12))
    clock.observe(100, 5., 120, 0.);
    clock.observe(101, 6., 120, 0.);
    assert_eq!(clock.horizon(), Some(5));
    clock.observe(103, 7., 120, 0.);
    assert_eq!(clock.duration, 18.);
}

#[test]
fn price_clock_discounts_by_elapsed_time_not_packet_count() {
    let mut c = PriceClock::default();
    let hazard = std::f64::consts::LN_2;
    for (t, mid) in [(0, 1.), (1, 2.), (3, 3.), (4, 4.)] {
        c.observe(t * 1_000_000_000, mid, u64::MAX, hazard);
    }
    // Completed plateaus of 2s and 1s, weights 1/2 and 1.
    assert_eq!(c.horizon(), Some(750_000_000));
}

#[test]
fn model_change_carries_only_completed_public_durations() {
    let mut c = Calibration::default();
    for (t, m) in [(1,3.),(3,4.),(9,5.)] {
        c.price_clock.observe(t,m,100,0.);
    }
    std::sync::Arc::make_mut(&mut c.scores).entry(3).or_default().validated = 1;
    let mut replacement = Calibration::default();
    replacement.carry_measurements(&c);
    c.reset_basis();
    for mut state in [c, replacement] {
        assert_eq!(state.price_clock.horizon(),Some(3));
        assert!(state.scores.is_empty());
        state.price_clock.observe(50,6.,100,0.);
        state.price_clock.observe(51,7.,100,0.);
        assert_eq!(state.price_clock.duration,6.);
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Attribution {
    windows: u64,
    count_ss: f64,
    mapping_ss: f64,
    twice_cross: f64,
    total_ss: f64,
}

impl Attribution {
    fn record(&mut self, error: f64, count: f64) {
        let mapping = error - count;
        let next = [
            self.count_ss + count * count,
            self.mapping_ss + mapping * mapping,
            self.twice_cross + 2. * count * mapping,
            self.total_ss + error * error,
        ];
        if next.iter().all(|v| v.is_finite()) {
            self.windows += 1;
            [self.count_ss, self.mapping_ss, self.twice_cross, self.total_ss] = next;
        }
    }
}

#[test]
fn signed_mapping_error_can_cancel_count_error() {
    let mut a = Attribution::default();
    a.record(1., 3.);
    a.record(-1., -2.);
    assert_eq!((a.count_ss, a.mapping_ss, a.twice_cross), (13., 5., -16.));
    assert_eq!(a.total_ss, a.count_ss + a.mapping_ss + a.twice_cross);
}


// Observable opposing prints, including zero-volume windows. Unknown
// normal quantity censors only the affected side. No FIFO fill assumption.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct FlowMoments {
    windows: u64,
    lots: f64,
    change_ticks: f64,
    lots_change_ticks: f64,
}

impl FlowMoments {
    fn record(&mut self, lots: i64, y: f64) {
        self.windows += 1;
        self.lots += lots as f64;
        self.change_ticks += y;
        self.lots_change_ticks += lots as f64 * y;
    }
}

#[test]
fn unbiased_mid_can_lose_on_every_consumed_bid() {
    let mut m = FlowMoments::default();
    m.record(0, 1.);
    m.record(1, -1.);
    let fair = 100. + m.change_ticks / m.windows as f64;
    let conditional = 100. + m.lots_change_ticks / m.lots;
    assert_eq!((fair - 99.5, conditional - 99.5), (0.5, -0.5));
}


// Only exact external mids qualify. A quantity interval cannot supply a
// training feature. Track the mid benchmark separately on these origins.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct MaskedMid {
    pending: BTreeMap<u64, (u64, u64, f64, f64)>,
    windows: u64,
    squared: f64,
}

impl MaskedMid {
    fn advance(&mut self, now: u64, mid: f64, until: u64, masked: bool, horizons: &[u64]) {
        self.pending.retain(|&h, (end, expiry, start, last)| {
            if now < end.saturating_sub(h) || *expiry < now.min(*end) { return false; }
            if now <= *end {
                *last = mid;
                *expiry = until;
            }
            if now < *end { return true; }
            if *expiry > *end {
                self.squared += (*last - *start).powi(2);
                self.windows += 1;
            }
            false
        });
        if masked {
            for &h in horizons {
                if let Some(end) = now.checked_add(h) {
                    self.pending.entry(h).or_insert((end, until, mid, mid));
                }
            }
        }
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({"windows":self.windows,
            "mse":(self.windows>0).then(||self.squared/self.windows as f64)})
    }
}

#[test]
fn masked_quantity_is_separate_and_later_quotes_cannot_backfill() {
    let mut c = Calibration { public_ns: vec![10], ..Default::default() };
    c.advance_labels(0, 100., 20, None);
    c.advance_labels(5, 101., 20, Some(0.));
    c.advance_labels(11, 110., 30, Some(0.));
    assert_eq!((c.masked.windows, c.masked.squared), (1, 1.));
    assert!(c.scores.is_empty());
}


#[test]
fn dynamic_audit_conditions_on_features_but_never_imputes_unknown_rows() {
    let class = |category, tilt, jump| crate::joint::response::QuantityImpact {
        category, lower_lots: 1, weight: 1., tilt: vec![tilt], mean_lots: 1.,
        excitation_strength: 0., jump_weight: 1., effective_jump_events: 1.,
        jump_ticks: jump, jump_ticks_squared: jump*jump, touch_weight: 1.,
        touch_changed_weight: 1., forecast_weight: 0., forecast_error_ticks: 0.,
        forecast_error_ticks_squared: 0.,
    };
    let mut audit = PathAudit {
        classes: std::sync::Arc::new(vec![vec![class(1, 0., -1.), class(2, 1., 1.)], vec![]]),
        stationary: 2., dynamic: Some(0.),
    };
    audit.trade(0, Some(&[0.]));
    assert_eq!(audit.dynamic, Some(0.));
    audit.trade(0, Some(&[3f64.ln()]));
    assert!((audit.dynamic.unwrap()-0.5).abs() < 1e-12);
    audit.trade(1, Some(&[0.]));
    audit.trade(0, Some(&[0.]));
    assert_eq!(audit.dynamic, None);
}

#[test]
fn committed_cut_keeps_its_own_selected_labels_after_drain(){
    let mut state=Calibration::default();
    state.drain_research();
    let append=|state:&mut Calibration,id:u64|{
        let panels=std::sync::Arc::make_mut(state.research.as_mut().unwrap());
        let entry=panels.entry("test".into()).or_default().entry((1,true)).or_default();
        entry.0+=1;
        entry.2.push_back(std::sync::Arc::new(serde_json::json!({"id":id})));
    };
    append(&mut state,1);
    let mut cut=state.clone();
    append(&mut state,2);
    assert_eq!(cut.drain_research()[0]["selected_labels"].as_array().unwrap().len(),1);
    assert_eq!(state.drain_research()[0]["selected_labels"].as_array().unwrap().len(),2);
    assert_eq!(cut.drain_research(),serde_json::json!([]));
}

#[test]
fn retirement_never_changes_a_published_score_cut() {
    let mut c=Calibration::default();
    std::sync::Arc::make_mut(&mut c.scores).entry(7).or_default().validated=1;
    let previous=c.clone();
    c.public_ns.push(7);
    c.retire_scores();
    assert!(std::sync::Arc::ptr_eq(&previous.scores,&c.scores));
    c.public_ns.clear();
    c.retire_scores();
    assert!(c.scores.is_empty());
    assert_eq!(previous.scores[&7].validated,1);
}
