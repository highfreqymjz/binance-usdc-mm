//! Non-overlapping prospective windows by horizon.
//! Every window is priced with the Hawkes response known at its origin.
use super::*;
use std::collections::BTreeMap;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Calibration {
    basis: String,
    /// Freeze clocks for this fitted basis so a rate revision cannot
    /// continually postpone an open deadline or pool incompatible horizons.
    public_ns: Vec<u64>,
    support_ns: u64,
    refresh_ns: Option<u64>,
    next_refresh_ns: Option<u64>,
    last_failure: Option<String>,
    window_failure: Option<(u64, String)>,
    scores: BTreeMap<u64, Scores>,
    // Fixed space coverage even when adaptive horizon keys retire. Never
    // pooled into the rank or used as independent observations.
    basis_panel: Comparison,
    // Isolated research only. No retention past the next report boundary.
    #[serde(skip)]
    research: Option<BTreeMap<String, BTreeMap<(u64, bool), (u64, Comparison)>>>,
    basis_matured: u64,
    interrupted: u64,
    expired: u64,
    pending: BTreeMap<u64, Origin>,
    opened: Option<(u64, u64, f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Origin {
    end: u64,
    valid_until: u64,
    start: f64,
    last: f64,
    x: f64,
    discount: f64,
    micro_change: Option<f64>,
    identified: bool,
    selected_at_origin: bool,
    before_consumption: [Option<f64>;2],
    start_ns: u64,
    jumps: Vec<f64>,
    errors: Vec<f64>,
    imbalance: f64,
    last_imbalance: Option<f64>,
    sensitivity: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Scores {
    last_end: u64,
    joint_mass: f64,
    // Raw prediction error = flow + liquidity + residual. Cross terms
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
    downside: [f64; 2],
    gain_mean: f64,
    comparison: Comparison,
    prediction_energy: f64,
}

// Prospective labels share an origin and market clock. Raw totals are
// deliberately separate from discounted production horizon selection.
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
        if let Some(micro) = o.micro_change {
            self.common.record(y, micro, o.x);
            self.signal.record(o, y);
            if y != 0. { self.moving.record(y, micro, o.x); }
        }
        // Each consuming side contributes at most one label per window.
        // Mixed windows belong to both condition sets, never two fills.
        for (s, sign) in [-1.,1.].into_iter().enumerate() {
            if let Some(before) = o.before_consumption[s] {
                self.consumption[s].record(sign * o.x, sign * y, sign * (o.last - before));
            }
        }
    }

    fn report(&self, matured: u64) -> serde_json::Value {
        serde_json::json!({
            "matured": matured, "micro_available":self.micro_present,
            "hawkes_identified":self.identified, "directional":self.directional,
            "signal":self.signal.report(&self.common), "common": self.common.report(), "moving": self.moving.report(),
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

    // Equal gains (common for zero jumps) do not justify extending the
    // forecast to the last BTreeMap key with a single mature label.
    fn tie_break(&self, h: u64, other: &Self, other_h: u64) -> std::cmp::Ordering {
        self.effective_windows().total_cmp(&other.effective_windows())
            .then_with(|| other_h.cmp(&h))
    }

    fn objective(&self, horizon: u64) -> Option<f64> {
        let score = self.gain_mean * 1e9 / horizon as f64;
        (self.validation_mass > 0. && score.is_finite()).then_some(score)
    }

    fn record(&mut self, o: &Origin) -> Result<()> {
        if o.end <= self.last_end || !o.discount.is_finite() || o.discount < 0. {
            return Err("invalid fair window chronology or discount".into());
        }
        let decay = (-o.discount * (o.end - self.last_end) as f64 * 1e-9).exp();
        let y = o.last - o.start;
        let e = y - o.x;
        let gain = o.x * (2. * y - o.x);
        if ![gain, y*y, e*e, o.x*o.x].iter().all(|v| v.is_finite()) {
            return Err("invalid realized price loss".into());
        }
        self.last_end = o.end;
        self.validated = self.validated.saturating_add(1);
        let retained = self.validation_mass * decay;
        self.validation_mass = retained + 1.;
        self.validation_square = self.validation_square * decay * decay + 1.;
        self.comparison.record(o, y);
        for (mean, value) in [
            (&mut self.gain_mean, gain),
            (&mut self.prediction_energy, o.x*o.x),
            (&mut self.mid_loss, y*y),
            (&mut self.fair_loss, e*e),
            (&mut self.fair_bias, e),
        ] {
            // Avoid cancellation when nearly all old mass has expired.
            *mean = if retained < 1. {
                value + (*mean - value) * (retained / self.validation_mass)
            } else {
                *mean + (value - *mean) / self.validation_mass
            };
        }
        for (s, sign) in [-1., 1.].into_iter().enumerate() {
            let loss = (sign * e).max(0.);
            self.downside[s] = self.downside[s] * (retained / self.validation_mass) + loss * loss / self.validation_mass;
        }
        // Price labels do not depend on a simultaneous depth update.
        self.joint_mass *= decay;
        if let (Some(terminal), Some(sensitivity)) = (o.last_imbalance, o.sensitivity) {
            let flow = o.errors.iter().sum::<f64>();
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
                + (o.errors.iter().map(|x| x*x).sum::<f64>() - self.row_squares) * share;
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

    pub(super) fn apply(
        &self,
        f: &mut Fair,
        parameter_parts: [f64; 4],
    ) -> Result<()> {
        let parameter: f64 = parameter_parts.iter().sum();
        let n = self.effective_windows();
        let impact = f.impact_se_ticks.powi(2);
        let covariance = self.covariance;
        f.risk = PriceRisk {
            estimator_sigma_ticks: [0.; 5],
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
        let parts = [a, b, c, d, impact.sqrt()];
        if parts.iter().any(|x| !x.is_finite()) {
            return Err("invalid estimator dispersion".into());
        }
        let upper = parts.iter().sum::<f64>();
        let largest = parts.iter().copied().fold(0., f64::max);
        f.risk.estimator_sigma_ticks = parts;
        // Sharp PSD bounds with fixed marginal variances and unknown correlations.
        f.risk.variance_bounds = [(2. * largest - upper).max(0.).powi(2), upper.powi(2)];
        f.uncertainty_ticks = upper;
        f.risk.dependence_upper = (upper.powi(2) - parameter - impact).max(0.);
        f.error_rate = self.fair_loss * 1e9 / f.horizon_ns as f64;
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

impl Calibration {
    pub(crate) fn reset_basis(&mut self) {
        *self = Self {research: self.research.take(), ..Default::default()};
    }

    // Frozen jump contributions are indexed by market row. A new aligned
    // quantity class within the same basis cannot change an open label.
    pub(crate) fn trade(&mut self, side: i8, row: Option<usize>, now: u64) -> Result<()> {
        for o in self.pending.values_mut().filter(|o| now <= o.end) {
            // EventKind::impact_index uses Ask then Bid at every level.
            if now <= o.start_ns { continue; }
            o.before_consumption[usize::from(side > 0)].get_or_insert(o.last);
            let Some(row) = row else { continue };
            let jump = o.jumps.get(row).ok_or("missing frozen trade impact")?;
            *o.errors
                .get_mut(row)
                .ok_or("missing frozen count exposure")? += jump;
        }
        Ok(())
    }

    // Only an actual paired return on the release clock identifies its
    // whole-book contribution. No neighboring horizon is substituted.
    pub(super) fn inventory_mid_qv(&self, ns: u64) -> Option<f64> {
        let score = self.scores.get(&ns)?;
        score.objective(ns)?;
        Some(score.mid_loss)
    }

    pub(super) fn select(
        &self,
        model: &Model,
        upper: u64,
        operations: Option<[bool; 2]>,
    ) -> Result<(u64, &Scores)> {
        if self.basis != model.market_basis_sha256()? {
            return Err("Fair Value basis warming".into());
        }
        // last_failure describes an earlier observation, not this cut.
        // Projection already verified the current features, model and support.
        // Public ranking has no private dependencies. An execution request
        // intersects the ranked horizons with the available entry clocks.
        let execution = if let Some(ops) = operations {
            let clocks = model
                .execution
                .confirmation_latency
                .as_ref()
                .ok_or("no execution timing observations")?;
            if !ops.contains(&true) && clocks.clock(0).is_empty() {
                return Err("no placement timing observations".into());
            }
            if clocks.clock(1).is_empty() {
                return Err("no cancellation timing observations".into());
            }
            Some((clocks, ops))
        } else {
            None
        };
        // objective() already requires a matured, finite paired return.
        // A measured zero mid move is evidence too.
        let mut price_available = false;
        self.scores
            .iter()
            .filter(|(h, _)| **h > 0 && **h <= upper && self.public_ns.binary_search(h).is_ok())
            .filter_map(|(&h, s)| {
                let score = s.objective(h)?;
                price_available = true;
                // A missing side requires a feasible Post clock.
                // A shorter horizon may still support retention.
                if let Some((clocks, ops)) = execution {
                    let fits = |op| clocks.clock(op).first()
                        .is_some_and(|&(t,_)| ((t*1e9).ceil() as u64)<h);
                    if !ops.contains(&true) && !fits(0) { return None; }
                }
                Some((h, s, score))
            })
            .max_by(|a,b| a.2.total_cmp(&b.2)
                .then_with(|| a.1.tie_break(a.0, b.1, b.0)))
            .map(|(h,s,_)| (h,s))
            .ok_or_else(|| {
                if price_available {
                    "entry latency exceeds every validated pricing horizon".into()
                } else {
                    let mut reasons = BTreeMap::new();
                    for (&h, s) in &self.scores {
                        let reason = if h > upper || self.public_ns.binary_search(&h).is_err() {
                            "outside_current_support"
                        } else if s.objective(h).is_none() {
                            "missing_realized_loss"
                        } else {
                            continue;
                        };
                        *reasons.entry(reason).or_insert(0usize) += 1;
                    }
                    format!(
                        "no identified forward Fair Value horizon: {reasons:?}, last observation: {:?}",
                        self.last_failure
                    )
                }
            })
    }

    pub(crate) fn observe<'a>(
        &mut self,
        model: &Model,
        now: u64,
        mid: f64,
        until: u64,
        micro: Option<f64>,
        features: &[f64],
        memory: impl FnOnce() -> Result<&'a [Vec<f64>]>,
    ) -> Result<Option<crate::control::evaluation::LiveForecast>> {
        let basis = model.market_basis_sha256()?;
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        if self.basis != basis {
            self.reset_basis();
            self.basis = basis;
        }
        self.opened = None;
        self.last_failure = None;
        let imbalance = *features.get(1).ok_or("missing measured imbalance")?;
        let mut due = Vec::new();
        let p = &model.market.parameters;
        // Keep a prospective refresh candidate alive through complete
        // windows even when the fitted refresh rate changes every publication.
        let support = support_ns(response.maximum_seconds)?;
        let scale = |rate: f64| -> Result<u64> {
            if !rate.is_finite() || rate <= 0. {
                return Err("invalid fitted time scale".into());
            }
            Ok(((1e9 / rate).ceil() as u64).min(support))
        };
        let refresh = scale(p.book_refresh_hz)?;
        let current = self.refresh_ns.get_or_insert(refresh);
        if *current > support {
            *current = refresh;
        }
        if let Some(next) = self.next_refresh_ns {
            if next > support {
                self.next_refresh_ns = None;
            } else {
                let rank = |h| self.scores.get(&h).and_then(|s| s.objective(h));
                if rank(next) > rank(*current) {
                    *current = next;
                    self.next_refresh_ns = None;
                } else if next != refresh && self.scores.get(&next).is_some_and(|s|
                    s.validation_square > 0. && s.validation_mass.powi(2) > s.validation_square)
                {
                    self.next_refresh_ns = None;
                }
            }
        }
        if *current != refresh && self.next_refresh_ns.is_none() {
            self.next_refresh_ns = Some(refresh);
        }
        let mut scales = p
            .beta
            .iter()
            .copied()
            .map(scale)
            .collect::<Result<Vec<_>>>()?;
        scales.push(*current);
        scales.extend(self.next_refresh_ns);
        scales.push(support);
        scales.sort_unstable();
        scales.dedup();
        self.support_ns = support;
        self.public_ns = scales;
        let horizons = &self.public_ns;
        self.scores.retain(|h, score| horizons.binary_search(h).is_ok() || score.last_end == now);
        for &h in horizons {
            if self.pending.contains_key(&h) { continue; }
            if h as f64 * 1e-9 <= response.maximum_seconds {
                due.push(h);
            }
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
        let jumps: Vec<_> = marks.iter().map(|c| c.jump_ticks).collect();

        // Selection reads matured scores only. Pass the counts of the
        // selected origin directly to evaluation, never across cuts.
        let selected = self.select(model, support, None).ok().map(|(h, _)| h);
        let identified = marks.iter().any(|c| c.distinct_time_mass > 0.);
        let mut live = None;
        for h in due {
            let counts = match op.conditional_marks(memory, &base, h) {
                Ok(counts) => counts,
                Err(error) => { self.window_failure = Some((h, error)); continue; }
            };
            let mut errors = vec![0.; jumps.len()];
            let mut mix_sensitivity = 0.;
            let mut contribution = [0.; 2];
            for (i, (channel, n)) in law.parameters.channels.iter().zip(counts.iter().copied()).enumerate() {
                if let Some(j) = channel.kind.impact_index() {
                    errors[j] = -n * jumps[j];
                    // Count innovations above still use gross exposure.
                    let directional = excess(n, stationary[i], h);
                    contribution[j % 2] += directional * jumps[j];
                    mix_sensitivity += directional * cut.imbalance_slopes[j];
                }
            }
            // Score the displacement representable by the published price.
            let x = projected_price(mid, contribution) - mid;
            let sensitivity = match op.imbalance_sensitivity(&law.parameters, features, h, &jumps) {
                Ok(slope) => Some(mix_sensitivity + slope),
                Err(error) => { self.window_failure = Some((h, error)); None }
            };
            // An empty projection measures mid risk but has no mark law
            // to freeze as the live/reference comparison.
            if selected == Some(h) && response.impacts.iter().any(Option::is_some) {
                live = Some(crate::control::evaluation::LiveForecast {
                    horizon: h, change: x, moments: op.moments_from_counts(&counts, marks)?,
                });
            }
            self.pending.insert(
                h,
                Origin {
                    end: now.checked_add(h).ok_or("forecast clock overflow")?,
                    valid_until: until,
                    start: mid,
                    start_ns: now,
                    micro_change: micro.filter(|p| p.is_finite()).map(|p| p-mid),
                    identified,
                    selected_at_origin: live.as_ref().is_some_and(|v| v.horizon == h),
                    before_consumption: [None;2],
                    last: mid,
                    x,
                    discount: response.forgetting_per_second,
                    jumps: jumps.clone(),
                    errors,
                    imbalance,
                    last_imbalance: Some(imbalance),
                    sensitivity,
                },
            );
        }
        self.opened = live.as_ref().map(|f| (now, f.horizon, mid, f.change));
        Ok(live)
    }

    pub(crate) fn refuse(&mut self, reason: String) {
        self.opened = None;
        self.last_failure = Some(reason);
    }
    // Carry only unreported measurements across a discontinuity. No scores,
    // model memory or pending origins may cross it.
    pub(crate) fn carry_measurements(&mut self, previous: &Self) {
        self.research.clone_from(&previous.research);
    }
    /// The first read enables collection. Subsequent reads consume deltas
    /// including horizons and bases retired between successive reports.
    pub(crate) fn drain_research(&mut self) -> serde_json::Value {
        let mut rows = Vec::new();
        for (basis, panels) in self.research.replace(BTreeMap::new()).unwrap_or_default() {
            for ((horizon_ns, selected), (matured, panel)) in panels {
                rows.push(serde_json::json!({
                    "basis": basis, "horizon_ns": horizon_ns, "selected_at_origin": selected,
                    "comparison": panel.report(matured)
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
                "prediction_energy_ticks2":s.prediction_energy,"paired_gain":s.gain_mean,"paired":s.validated,"gain_ticks2_per_second":s.objective(ns),
                "comparison":s.comparison.report(s.validated)
            }))
            .collect();
        serde_json::json!({"public_ns":self.public_ns,"support_ns":self.support_ns,"refresh_ns":self.refresh_ns,"next_refresh_ns":self.next_refresh_ns,
        "basis":self.basis, "basis_all_horizons":self.basis_panel.report(self.basis_matured),
        "interrupted_windows":self.interrupted,"expired_windows":self.expired,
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
        self.pending.retain(|&h, o| {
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
                let score = self.scores.entry(h).or_default();
                match score.record(o) {
                    Ok(()) => {
                        self.basis_matured += 1;
                        let y = o.last - o.start;
                        self.basis_panel.record(o, y);
                        if let Some(rows) = &mut self.research {
                            let panels = match rows.get_mut(&self.basis) {
                                Some(panels) => panels,
                                None => rows.entry(self.basis.clone()).or_default(),
                            };
                            let (n, panel) = panels.entry((h, o.selected_at_origin)).or_default();
                            *n += 1;
                            panel.record(o, y);
                        }
                    }
                    Err(error) => self.window_failure = Some((h, error)),
                }
                return false;
            }
            true
        });
    }
    pub(crate) fn interrupt(&mut self) {
        self.interrupted += self.pending.len() as u64;
        self.pending.clear();
        self.opened = None;
    }
}

#[test]
fn negative_skill_still_ranks_an_observed_horizon() {
    let s = Scores { validation_mass: 1., gain_mean: -0.25, ..Scores::default() };
    assert!(s.objective(10).is_some_and(|score| score < 0.));
    assert!(Scores::default().objective(10).is_none());
}

#[test]
fn tied_forecasts_prefer_effective_evidence_then_shorter_clock() {
    let few = Scores { validation_mass: 1., validation_square: 1., ..Scores::default() };
    let many = Scores { validation_mass: 3., validation_square: 3., ..Scores::default() };
    assert_eq!(few.objective(10), many.objective(20));
    assert!(many.tie_break(20, &few, 10).is_gt());
    assert!(many.tie_break(10, &few, 20).is_gt());
    assert!(many.tie_break(10, &many, 20).is_gt());
}

#[test]
fn zero_displacement_beats_harmful_displacement() {
    let mut scores = Scores::default();
    let mut origin = Origin {
        end: 10, valid_until: 11, start: 100., last: 101., x: 0., discount: 0.,
        micro_change: None, start_ns: 0, identified:true, selected_at_origin: true, before_consumption: [None;2],
        jumps: vec![], errors: vec![], imbalance: 0., last_imbalance: None, sensitivity: None,
    };
    scores.record(&origin).unwrap();
    assert_eq!(scores.mid_loss, 1.);
    assert_eq!(scores.fair_loss, 1.);
    assert_eq!(scores.objective(10), Some(0.));
    let mut tested = Scores::default();
    origin.last = origin.start;
    origin.x = 0.01;
    tested.record(&origin).unwrap();
    assert!(tested.objective(10) < scores.objective(10));
    origin.end += 10;
    origin.x = 0.;
    tested.record(&origin).unwrap();
    assert!(tested.prediction_energy > 0.);
}

#[test]
fn common_origins_do_not_impute_missing_prices_or_double_count_consumption() {
    let mut c = Calibration::default();
    c.pending.insert(10, Origin {
        end: 10, valid_until: 20, start: 100., last: 100., x: 0.5, discount: 0.,
        micro_change: Some(0.25), start_ns: 1, identified: true, selected_at_origin: true, before_consumption: [None;2],
        jumps: vec![0., 0.], errors: vec![0., 0.], imbalance: 0., last_imbalance: None, sensitivity: None,
    });
    c.trade(1,Some(0),1).unwrap();
    c.trade(-1,None,2).unwrap();
    assert_eq!(c.pending[&10].before_consumption,[Some(100.),None]);
    c.pending.get_mut(&10).unwrap().last = 99.5;
    c.trade(-1,Some(1),3).unwrap();
    assert_eq!(c.pending[&10].before_consumption[0], Some(100.));
    c.trade(1,Some(0),11).unwrap();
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
    c.scores.clear();
    c.interrupt();
    assert_eq!(c.basis_matured, 2);
    assert_eq!(c.basis_panel.common.n, 1);
    let rows = c.drain_research();
    assert_eq!(rows[0]["horizon_ns"], 10);
    assert_eq!(rows[0]["selected_at_origin"], true);
    assert_eq!(rows[0]["comparison"], c.basis_panel.report(2));
    assert_eq!(c.drain_research(), serde_json::json!([]));
}

#[test]
fn horizon_energy_tracks_published_displacement_after_forgetting() {
    let mid = 6003.5;
    let mut o = Origin {
        end: 1_000_000_000, valid_until: u64::MAX, start: mid, last: mid, x: 1., discount: 0.,
        micro_change: None, start_ns: 0, identified:true, selected_at_origin: true, before_consumption: [None;2],
        jumps: vec![], errors: vec![], imbalance: 0., last_imbalance: None, sensitivity: None,
    };
    let mut s = Scores::default();
    s.record(&o).unwrap();
    o.end += 1_000_000_000;
    o.discount = 1000.;
    o.x = projected_price(mid, [-1e-11, 0.]) - mid;
    s.record(&o).unwrap();
    assert!(o.x < 0.);
    assert_eq!(s.prediction_energy, o.x * o.x);
    assert_eq!(s.gain_mean, -s.prediction_energy);
    o.end += 1_000_000_000;
    o.x = projected_price(mid, [-1e-14, 0.]) - mid;
    s.record(&o).unwrap();
    assert_eq!(s.objective(1_000_000_000), Some(0.));
}

#[test]
fn consumption_uses_frozen_direction_even_when_realized_sign_reverses() {
    let mut s = Scores::default();
    let mut o = Origin {
        end: 10, valid_until: 11, start: 100., last: 102., x: 0.5, discount: 0.,
        micro_change: Some(-0.25), start_ns: 0, identified: true, selected_at_origin: true, before_consumption: [None,Some(100.)],
        jumps: vec![], errors: vec![], imbalance: 0., last_imbalance: None, sensitivity: None,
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
