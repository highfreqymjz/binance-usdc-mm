//! Non-overlapping prospective windows by horizon and excitation regime.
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
    scores: [BTreeMap<u64, Scores>; 2],
    pending: BTreeMap<u64, Origin>,
    opened: Option<(u64, u64, f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Origin {
    regime: usize,
    end: u64,
    valid_until: u64,
    start: f64,
    last: f64,
    x: f64,
    discount: f64,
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
}

fn regime(base: &[f64], rates: &[f64]) -> usize {
    // Endogenous intensity exceeds exogenous intensity.
    usize::from(rates.iter().sum::<f64>() > 2. * base.iter().sum::<f64>())
}

impl Scores {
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
        if ![gain, y*y, e*e].iter().all(|v| v.is_finite()) {
            return Err("invalid realized price loss".into());
        }
        self.last_end = o.end;
        self.validated = self.validated.saturating_add(1);
        self.validation_mass = self.validation_mass * decay + 1.;
        self.validation_square = self.validation_square * decay * decay + 1.;
        for (mean, value) in [
            (&mut self.gain_mean, gain),
            (&mut self.mid_loss, y*y),
            (&mut self.fair_loss, e*e),
            (&mut self.fair_bias, e),
        ] {
            *mean += (value - *mean) / self.validation_mass;
        }
        for (s, sign) in [-1., 1.].into_iter().enumerate() {
            let loss = (sign * e).max(0.);
            self.downside[s] += (loss * loss - self.downside[s]) / self.validation_mass;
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
        let n = self.validation_mass.powi(2) / self.validation_square;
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
    // Frozen jump contributions are indexed by market row. A new aligned
    // quantity class within the same basis cannot change an open label.
    pub(crate) fn trade(&mut self, row: usize, now: u64) -> Result<()> {
        for o in self.pending.values_mut().filter(|o| now <= o.end) {
            let jump = o.jumps.get(row).ok_or("missing frozen trade impact")?;
            *o.errors
                .get_mut(row)
                .ok_or("missing frozen count exposure")? += jump;
        }
        Ok(())
    }

    pub(super) fn select(
        &self,
        model: &Model,
        base: &[f64],
        rates: &[f64],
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
        let regime = regime(base, rates);
        // objective() already requires a matured, finite paired return.
        // A measured zero mid move is evidence too.
        let mut price_available = false;
        self.scores[regime]
            .iter()
            .filter(|(h, _)| **h > 0 && **h <= upper && self.public_ns.binary_search(h).is_ok())
            .filter_map(|(&h, s)| {
                let score = s.objective(h)?;
                price_available = true;
                // Prefer covering a missing side, then feasible amendments.
                // A shorter horizon may still support retention.
                let mut coverage = (false, 0usize);
                if let Some((clocks, ops)) = execution {
                    let fits = |op| clocks.clock(op).first()
                        .is_some_and(|&(t,_)| ((t*1e9).ceil() as u64)<h);
                    coverage.0 = ops.contains(&false) && fits(0);
                    if !coverage.0 && !ops.contains(&true) { return None; }
                    if fits(2) { coverage.1 = ops.iter().filter(|&&a| a).count(); }
                }
                Some((h, s, coverage, score))
            })
            .max_by(|a,b| a.2.cmp(&b.2).then_with(|| a.3.total_cmp(&b.3)))
            .map(|(h,s,_,_)| (h,s))
            .ok_or_else(|| {
                if price_available {
                    "entry latency exceeds every validated pricing horizon".into()
                } else {
                    let mut reasons = BTreeMap::new();
                    for (&h, s) in &self.scores[regime] {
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
                        "no identified forward Fair Value horizon in regime {regime}: {reasons:?}, last observation: {:?}",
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
        features: &[f64],
        memory: impl FnOnce() -> Result<&'a [Vec<f64>]>,
    ) -> Result<Option<crate::control::evaluation::LiveForecast>> {
        let basis = model.market_basis_sha256()?;
        let response = model.public_response.as_deref().map_err(Clone::clone)?;
        if self.basis != basis {
            *self = Self {
                basis,
                ..Default::default()
            };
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
                // Never evict an identified horizon in either regime for
                // a challenger that only improves the other regime.
                let mut improves = false;
                let mut loses = false;
                for m in &self.scores {
                    let rank = |h: u64| {
                        m.get(&h)
                            .and_then(|s| s.objective(h))
                    };
                    let incumbent = rank(*current);
                    let candidate = rank(next);
                    improves |= candidate > incumbent;
                    loses |= candidate < incumbent;
                }
                if improves && !loses {
                    *current = next;
                    self.next_refresh_ns = None;
                } else if !improves
                    && next != refresh
                    && self.scores.iter().any(|m| {
                        m.get(&next).is_some_and(|s| {
                            s.validation_square > 0.
                                && s.validation_mass.powi(2) > s.validation_square
                        })
                    })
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
        for scores in &mut self.scores {
            scores.retain(|h, score| horizons.binary_search(h).is_ok() || score.last_end == now);
        }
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
        let (base, rates) = super::super::condition::intensities(law, memory, features)?;
        let regime = regime(&base, &rates);
        let op = response.operator(&law.parameters)?;
        let cut = response.impact_cut(features)?;
        let marks = &cut.moments;
        op.numerical_check(memory, &base, marks)?;
        let jumps: Vec<_> = marks.iter().map(|c| c.jump_ticks).collect();

        // Selection reads matured scores only. Pass the counts of the
        // selected origin directly to evaluation, never across cuts.
        let selected = self.select(model, &base, &rates, support, None).ok().map(|(h, _)| h);
        let mut live = None;
        for h in due {
            let counts = match op.conditional_marks(memory, &base, h) {
                Ok(counts) => counts,
                Err(error) => { self.window_failure = Some((h, error)); continue; }
            };
            let mut errors = vec![0.; jumps.len()];
            let mut mix_sensitivity = 0.;
            let mut contribution = [0.; 2];
            for (channel, n) in law.parameters.channels.iter().zip(counts.iter().copied()) {
                if let Some(j) = channel.kind.impact_index() {
                    errors[j] = -n * jumps[j];
                    contribution[j % 2] -= errors[j];
                    mix_sensitivity += n * cut.imbalance_slopes[j];
                }
            }
            let x = contribution.iter().sum::<f64>();
            let sensitivity = match op.imbalance_sensitivity(&law.parameters, features, h, &jumps) {
                Ok(slope) => Some(mix_sensitivity + slope),
                Err(error) => { self.window_failure = Some((h, error)); None }
            };
            if selected == Some(h) {
                live = Some(crate::control::evaluation::LiveForecast {
                    horizon: h, change: x, moments: op.moments_from_counts(&counts, marks)?,
                });
            }
            self.pending.insert(
                h,
                Origin {
                    regime,
                    end: now.checked_add(h).ok_or("forecast clock overflow")?,
                    valid_until: until,
                    start: mid,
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
    pub(crate) fn diagnostics(&self) -> serde_json::Value {
        let rows: Vec<_> = self
            .scores
            .iter()
            .enumerate()
            .flat_map(|(regime, map)| {
                map.iter().map(move |(&ns, s)| {
                    serde_json::json!({"excitation_dominant":regime==1,"horizon_ns":ns,
                "effective_windows":s.validation_mass.powi(2)/s.validation_square,
                "paired_gain":s.gain_mean,"paired":s.validated,"gain_ticks2_per_second":s.objective(ns)})
                })
            })
            .collect();
        serde_json::json!({"public_ns":self.public_ns,"support_ns":self.support_ns,"refresh_ns":self.refresh_ns,"next_refresh_ns":self.next_refresh_ns,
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
            .iter()
            .flat_map(|s| s.values())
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
                if o.valid_until < now { return false; }
                o.last = mid;
                o.last_imbalance = imbalance;
                o.valid_until = until;
            }
            if now >= o.end {
                if o.valid_until <= o.end { return false; }
                let score = self.scores[o.regime].entry(h).or_default();
                if let Err(error) = score.record(o) { self.window_failure = Some((h, error)); }
                return false;
            }
            true
        });
    }
    pub(crate) fn interrupt(&mut self) {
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
