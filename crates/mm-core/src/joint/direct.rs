//! Regularized GAM/GLM event-boundary baseline. Waiting times use piecewise
//! hazards; each mark class is an entire joint outcome, never independent fill,
//! price and fee predictions. The empirical finite joint support is explicit.
use super::{
    Budget,
    latency::{Censor, Hazard, Sample},
    numeric::{FitOptions, Random, minimize, normalize_log},
    outcome::{Action, Boundary, Episode, Key, Mark, Predictor, State, Step},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub hazard_knots: Vec<f64>,
    /// Additive hinges in the original feature units, chosen on validation data.
    pub feature_knots: Vec<Vec<f64>>,
    pub ridge: f64,
    pub pseudocount: f64,
    pub options: FitOptions,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Basis {
    pub lower: Vec<f64>,
    pub upper: Vec<f64>,
    pub center: Vec<f64>,
    pub scale: Vec<f64>,
    pub knots: Vec<Vec<f64>>,
}
impl Basis {
    fn train(rows: &[&Step], knots: &[Vec<f64>]) -> Result<Self> {
        let n = rows[0].state.features.len();
        if knots.len() != n
            || knots
                .iter()
                .any(|v| v.iter().any(|x| !x.is_finite()) || v.windows(2).any(|w| w[0] >= w[1]))
        {
            return Err("invalid additive feature basis".into());
        }
        let mut lower = vec![f64::INFINITY; n];
        let mut upper = vec![f64::NEG_INFINITY; n];
        for r in rows {
            if r.state.features.len() != n {
                return Err("feature schema mismatch".into());
            }
            for (i, x) in r.state.features.iter().enumerate() {
                lower[i] = lower[i].min(*x);
                upper[i] = upper[i].max(*x);
            }
        }
        let center = lower
            .iter()
            .zip(&upper)
            .map(|(a, b)| 0.5 * a + 0.5 * b)
            .collect();
        let scale = lower
            .iter()
            .zip(&upper)
            .map(|(a, b)| (b - a).max(1.0))
            .collect();
        Ok(Self {
            lower,
            upper,
            center,
            scale,
            knots: knots.to_vec(),
        })
    }
    pub fn validate(&self) -> Result<()> {
        let n = self.lower.len();
        if [
            self.upper.len(),
            self.center.len(),
            self.scale.len(),
            self.knots.len(),
        ]
        .iter()
        .any(|x| *x != n)
            || (0..n).any(|i| {
                !self.lower[i].is_finite()
                    || !self.upper[i].is_finite()
                    || self.lower[i] > self.upper[i]
                    || !self.center[i].is_finite()
                    || !self.scale[i].is_finite()
                    || self.scale[i] <= 0.0
                    || self.knots[i].iter().any(|x| !x.is_finite())
                    || self.knots[i].windows(2).any(|w| w[0] >= w[1])
            })
        {
            return Err("invalid direct basis dimensions/support".into());
        }
        Ok(())
    }
    pub fn transform(&self, x: &[f64], check: bool) -> Result<Vec<f64>> {
        self.validate()?;
        if x.len() != self.lower.len()
            || x.iter().any(|v| !v.is_finite())
            || (check
                && x.iter()
                    .enumerate()
                    .any(|(i, v)| *v < self.lower[i] || *v > self.upper[i]))
        {
            return Err("decision_unidentified: features outside observed direct support".into());
        }
        let mut out = Vec::new();
        for (i, v) in x.iter().enumerate() {
            out.push((v - self.center[i]) / self.scale[i]);
            for k in &self.knots[i] {
                out.push((v - k).max(0.0) / self.scale[i]);
            }
        }
        Ok(out)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cell {
    pub key: Key,
    pub basis: Basis,
    pub waiting: Hazard,
    pub marks: Vec<Mark>,
    /// Softmax includes an intercept and log(1+elapsed) to retain mark/wait dependence.
    pub coefficients: Vec<Vec<f64>>,
    pub exposure_seconds: f64,
    pub events: usize,
    pub censored: usize,
}
impl Cell {
    fn mark_features(&self, state: &State, elapsed: f64) -> Result<Vec<f64>> {
        let mut x = vec![1.0];
        x.extend(self.basis.transform(&state.features, true)?);
        x.push(elapsed.ln_1p());
        Ok(x)
    }
    fn probabilities(&self, state: &State, elapsed: f64) -> Result<Vec<f64>> {
        let x = self.mark_features(state, elapsed)?;
        if self.marks.is_empty()
            || self.marks.len() != self.coefficients.len()
            || self
                .coefficients
                .iter()
                .any(|r| r.len() != x.len() || r.iter().any(|v| !v.is_finite()))
        {
            return Err("decision_unidentified: missing or invalid joint mark support".into());
        }
        let logs: Vec<_> = self
            .coefficients
            .iter()
            .map(|b| b.iter().zip(&x).map(|(a, x)| a * x).sum())
            .collect();
        Ok(normalize_log(&logs)?.0)
    }
    fn log_score(&self, row: &Step) -> Result<f64> {
        let x = self.basis.transform(&row.state.features, true)?;
        let ll = self.waiting.log_likelihood(&Sample {
            features: x,
            censor: row.waiting.clone(),
            entry: 0.0,
            weight: 1.0,
        })?;
        if let Some(mark) = &row.outcome {
            let Censor::Exact(dt) = row.waiting else {
                return Err("joint mark requires exact observable event time".into());
            };
            let k = self
                .marks
                .iter()
                .position(|m| m == mark)
                .ok_or("observed joint outcome outside finite mark support")?;
            Ok(ll + self.probabilities(&row.state, dt)?[k].ln())
        } else {
            Ok(ll)
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataKind {
    Synthetic,
    OwnExecution,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub symbol: String,
    pub schema: u32,
    pub version: String,
    pub policy_version: String,
    pub rules_version: u64,
    pub fee_version: String,
    pub tick_lot_value: f64,
    pub feature_names: Vec<String>,
    pub cells: Vec<Cell>,
    pub training_end: f64,
    pub selection_end: f64,
    pub data_kind: DataKind,
    pub dataset_sha256: String,
    pub content_sha256: String,
    /// Finite joint support is a statistical approximation, not a tail certificate.
    pub semantics: String,
}
impl Model {
    fn digest(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.content_sha256.clear();
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&copy).map_err(|e| e.to_string())?)
        ))
    }
    pub fn seal(mut self) -> Result<Self> {
        self.content_sha256 = self.digest()?;
        self.verify()?;
        Ok(self)
    }
    pub fn verify(&self) -> Result<()> {
        if self.symbol.is_empty()
            || self.schema != 1
            || self.version.is_empty()
            || self.policy_version.is_empty()
            || self.rules_version == 0
            || self.fee_version.is_empty()
            || !self.tick_lot_value.is_finite()
            || self.tick_lot_value <= 0.0
            || !self.training_end.is_finite()
            || !self.selection_end.is_finite()
            || self.selection_end <= self.training_end
            || self.cells.is_empty()
            || self.semantics.is_empty()
            || self.dataset_sha256.len() != 64
            || !self.dataset_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || self.feature_names.iter().any(String::is_empty)
            || self.feature_names.iter().collect::<BTreeSet<_>>().len() != self.feature_names.len()
            || self.content_sha256 != self.digest()?
        {
            return Err("invalid direct model artifact/hash".into());
        }
        let mut keys = BTreeSet::new();
        for c in &self.cells {
            c.basis.validate()?;
            c.waiting.validate()?;
            let dim = c.basis.transform(&c.basis.center, false)?.len();
            let state = State {
                symbol: self.symbol.clone(),
                time: 0.0,
                status: c.key.status,
                side: c.key.side,
                order_price: c.key.order_price,
                order_lots: c.key.order_lots,
                remaining: c.key.remaining,
                cumulative: c.key.cumulative,
                inventory: c.key.inventory,
                cash: 0.0,
                mark_price: 1.0,
                close_value: 0.0,
                order_age: 0.0,
                pending_commands: c.key.pending_commands,
                unresolved_cash: c.key.unresolved_cash,
                features: c.basis.center.clone(),
            };
            state.check_action(&c.key.action)?;
            c.waiting
                .cumulative(1.0, &c.basis.transform(&state.features, false)?)?;
            for mark in &c.marks {
                mark.apply(&state, &c.key.action, 1.0, self.tick_lot_value)?;
            }

            if !keys.insert(&c.key)
                || c.basis.lower.len() != self.feature_names.len()
                || c.waiting.coefficients.len() != dim
                || c.coefficients.len() != c.marks.len()
                || c.coefficients
                    .iter()
                    .any(|r| r.len() != dim + 2 || r.iter().any(|v| !v.is_finite()))
                || !c.exposure_seconds.is_finite()
                || c.exposure_seconds <= 0.0
            {
                return Err("invalid direct cell contract".into());
            }
        }
        Ok(())
    }
    pub fn cell(&self, state: &State, action: &Action) -> Result<&Cell> {
        state.check_action(action)?;
        if state.symbol != self.symbol {
            return Err("direct model symbol mismatch".into());
        }
        let key = Key::new(state, action);
        self.cells
            .iter()
            .find(|c| c.key == key)
            .ok_or_else(|| "decision_unidentified: no observed action/size/state support".into())
    }
    pub fn score(&self, episodes: &[Episode]) -> Result<Score> {
        self.verify()?;
        let mut result = Score::default();
        for e in episodes {
            e.validate(self.tick_lot_value)?;
            if e.policy_version != self.policy_version
                || e.rules_version != self.rules_version
                || e.fee_version != self.fee_version
            {
                return Err("policy/rules/fee version mismatch in direct labels".into());
            }
            if e.gap {
                result.gap_episodes += 1;
                continue;
            }
            for row in &e.steps {
                result.rows += 1;
                match self
                    .cell(&row.state, &row.action)
                    .and_then(|c| c.log_score(row))
                {
                    Ok(ll) => result.negative_log_likelihood -= ll,
                    Err(_) => result.unsupported_rows += 1,
                }
            }
        }
        if result.unsupported_rows > 0 || result.rows == 0 || result.gap_episodes > 0 {
            result.complete_log_score = None;
        } else {
            result.complete_log_score = Some(result.negative_log_likelihood);
        }
        Ok(result)
    }
}
impl Predictor for Model {
    fn fingerprint(&self) -> String {
        self.content_sha256.clone()
    }
    fn rules_version(&self) -> Option<u64> {
        Some(self.rules_version)
    }
    fn available_after(&self) -> f64 {
        self.selection_end
    }
    fn validate(&self) -> Result<()> {
        self.verify()
    }
    fn version(&self) -> &str {
        &self.version
    }
    fn policy_version(&self) -> &str {
        &self.policy_version
    }
    fn unit(&self) -> f64 {
        self.tick_lot_value
    }
    fn sample(&self, s: &State, a: &Action, age: f64, rng: &mut Random) -> Result<Boundary> {
        if s.time <= self.selection_end {
            return Err("model was not available at decision time".into());
        }
        let c = self.cell(s, a)?;
        let x = c.basis.transform(&s.features, true)?;
        let elapsed = c.waiting.sample(age, &x, rng)?;
        let probabilities = c.probabilities(s, elapsed)?;
        let mark = c.marks[rng.categorical(&probabilities)?].clone();
        // Invalid paths fail; they are never clipped, dropped or renormalized.
        mark.apply(s, a, elapsed, self.tick_lot_value)?;
        Ok(Boundary { elapsed, mark })
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Score {
    pub rows: usize,
    pub unsupported_rows: usize,
    pub gap_episodes: usize,
    pub negative_log_likelihood: f64,
    pub complete_log_score: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FitRequest {
    pub symbol: String,
    pub version: String,
    pub policy_version: String,
    pub rules_version: u64,
    pub fee_version: String,
    pub tick_lot_value: f64,
    pub feature_names: Vec<String>,
    pub episodes: Vec<Episode>,
    pub data_kind: DataKind,
    pub training_cutoff: f64,
    pub purge_seconds: f64,
    pub validation_end: f64,
    pub candidates: Vec<Config>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateScore {
    pub candidate: usize,
    pub training: Score,
    pub validation: Score,
    pub intercept_validation: Score,
    pub converged: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fitted {
    pub model: Model,
    pub selection: Vec<CandidateScore>,
    pub purged_episodes: usize,
    pub gap_episodes: usize,
    pub validation_is_selection_data: bool,
}
fn fit_cells(rows: &[&Step], config: &Config, budget: &Budget) -> Result<(Vec<Cell>, bool)> {
    if config.ridge < 0.0
        || !config.ridge.is_finite()
        || !config.pseudocount.is_finite()
        || config.pseudocount <= 0.0
    {
        return Err("invalid regularization/prior".into());
    }
    let mut groups: BTreeMap<Key, Vec<&Step>> = BTreeMap::new();
    for row in rows {
        groups
            .entry(Key::new(&row.state, &row.action))
            .or_default()
            .push(row);
    }
    if groups.len() > budget.states {
        return Err("direct cell capacity exhausted".into());
    }
    let mut cells = Vec::new();
    let mut converged = true;
    for (key, rows) in groups {
        if config.options.iterations > budget.iterations {
            return Err("direct fitting iterations exceed budget".into());
        }
        let basis = Basis::train(&rows, &config.feature_knots)?;
        let mut samples = Vec::new();
        let mut marks = Vec::<Mark>::new();
        let mut targets = Vec::new();
        let mut exposure = 0.0;
        for r in &rows {
            let dt = match r.waiting {
                Censor::Exact(t) | Censor::Right(t) => t,
                _ => return Err("observable episode waiting contract".into()),
            };
            exposure += dt;
            samples.push(Sample {
                features: basis.transform(&r.state.features, false)?,
                censor: r.waiting.clone(),
                entry: 0.0,
                weight: 1.0,
            });
            if let Some(mark) = &r.outcome {
                let k = if let Some(i) = marks.iter().position(|m| m == mark) {
                    i
                } else {
                    marks.push(mark.clone());
                    marks.len() - 1
                };
                targets.push((r.state.clone(), dt, k));
            }
        }
        if marks.len() > budget.states || rows.len() > budget.events {
            return Err("direct mark/training capacity exhausted".into());
        }
        let initial = Hazard {
            knots: config.hazard_knots.clone(),
            log_rates: vec![
                ((targets.len() as f64 + config.pseudocount)
                    / (exposure + config.pseudocount))
                    .ln();
                config.hazard_knots.len()
            ],
            coefficients: vec![0.0; samples[0].features.len()],
        };
        let (waiting, fit) = initial.fit(&samples, config.ridge, &config.options)?;
        converged &= fit.converged;
        let mut cell = Cell {
            key,
            basis,
            waiting,
            coefficients: vec![],
            marks,
            exposure_seconds: exposure,
            events: targets.len(),
            censored: rows.len() - targets.len(),
        };
        let dim = samples[0].features.len() + 2;
        let n = cell.marks.len();
        if n > 0 {
            let counts: Vec<_> = (0..n)
                .map(|i| {
                    targets.iter().filter(|(_, _, k)| *k == i).count() as f64 + config.pseudocount
                })
                .collect();
            let mut start = vec![0.0; n * dim];
            for i in 0..n {
                start[i * dim] = counts[i].ln();
            }
            let design = targets
                .iter()
                .map(|(s, t, k)| Ok((cell.mark_features(s, *t)?, *k)))
                .collect::<Result<Vec<_>>>()?;
            let fit = minimize(&start, &config.options, |v| {
                let mut loss = 0.0;
                for (x, k) in &design {
                    let logits: Vec<_> = v
                        .chunks_exact(dim)
                        .map(|b| b.iter().zip(x).map(|(b, x)| b * x).sum())
                        .collect();
                    loss -= normalize_log(&logits)?.0[*k].ln();
                }
                // Dirichlet smoothing on intercepts retains every observed tail atom.
                let intercepts: Vec<_> = v.chunks_exact(dim).map(|b| b[0]).collect();
                loss -= config.pseudocount
                    * normalize_log(&intercepts)?
                        .0
                        .iter()
                        .map(|p| p.ln())
                        .sum::<f64>();
                loss += config.ridge
                    * v.iter()
                        .enumerate()
                        .filter(|(i, _)| i % dim != 0)
                        .map(|(_, v)| v * v)
                        .sum::<f64>();
                Ok(loss)
            })?;
            converged &= fit.converged;
            cell.coefficients = fit
                .parameters
                .chunks_exact(dim)
                .map(|r| r.to_vec())
                .collect();
        }
        cells.push(cell);
    }
    Ok((cells, converged))
}
pub fn fit(request: &FitRequest, budget: &Budget) -> Result<Fitted> {
    budget.validate()?;
    if !request.training_cutoff.is_finite()
        || !request.purge_seconds.is_finite()
        || request.purge_seconds < 0.0
        || !request.validation_end.is_finite()
        || request.validation_end <= request.training_cutoff + request.purge_seconds
        || request.episodes.is_empty()
        || request.episodes.len() > budget.events
        || request.candidates.is_empty()
        || request.candidates.len() > budget.states
    {
        return Err("invalid purged direct training contract".into());
    }
    let mut train = Vec::new();
    let mut valid = Vec::new();
    let mut purged = 0;
    let mut gaps = 0;
    let mut ids = BTreeSet::new();
    for e in &request.episodes {
        e.validate(request.tick_lot_value)?;
        if e.steps.iter().any(|s| s.state.symbol != request.symbol)
            || !ids.insert(&e.id)
            || e.policy_version != request.policy_version
            || e.rules_version != request.rules_version
            || e.fee_version != request.fee_version
        {
            return Err("duplicate episode or mixed policy/rules/fee labels".into());
        }
        if e.gap {
            gaps += 1;
            continue;
        }
        if e.final_state.time <= request.training_cutoff - request.purge_seconds {
            train.push(e.clone());
        } else if e.start() >= request.training_cutoff + request.purge_seconds
            && e.final_state.time <= request.validation_end
        {
            valid.push(e.clone());
        } else {
            purged += 1;
        }
    }
    if train.is_empty() || valid.is_empty() {
        return Err("insufficient purged time-separated episodes".into());
    }
    // Block IDs cannot cross the fit/selection boundary.
    let train_blocks: BTreeSet<_> = train.iter().map(|e| &e.time_block).collect();
    if valid.iter().any(|e| train_blocks.contains(&e.time_block)) {
        return Err("time block overlaps training and validation".into());
    }
    let rows: Vec<_> = train.iter().flat_map(|e| &e.steps).collect();
    if rows.len() > budget.events {
        return Err("training rows exceed resource budget".into());
    }
    let dataset_sha256 = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&train).map_err(|e| e.to_string())?)
    );
    let make = |cells| {
        Model{symbol:request.symbol.clone(),schema:1,version:request.version.clone(),policy_version:request.policy_version.clone(),rules_version:request.rules_version,
        fee_version:request.fee_version.clone(),tick_lot_value:request.tick_lot_value,feature_names:request.feature_names.clone(),cells,
        selection_end:request.validation_end,data_kind:request.data_kind,
        training_end:train.iter().map(|e|e.final_state.time).fold(f64::NEG_INFINITY,f64::max),dataset_sha256:dataset_sha256.clone(),content_sha256:String::new(),
        semantics:"finite joint empirical marks + regularized piecewise hazard/GAM; unsupported outcomes are unmodeled, not zero economic risk; selection data is not final holdout".into()}
    };
    let mut selection = Vec::new();
    let mut models = Vec::new();
    for (i, cfg) in request.candidates.iter().enumerate() {
        let (cells, converged) = fit_cells(&rows, cfg, budget)?;
        let model = make(cells).seal()?;
        let mut baseline = model.clone();
        for c in &mut baseline.cells {
            c.waiting.coefficients.fill(0.0);
            let rate =
                ((c.events as f64 + cfg.pseudocount) / (c.exposure_seconds + cfg.pseudocount)).ln();
            c.waiting.log_rates.fill(rate);
            let mut counts = vec![cfg.pseudocount; c.marks.len()];
            for r in rows
                .iter()
                .filter(|r| Key::new(&r.state, &r.action) == c.key)
            {
                if let Some(m) = &r.outcome
                    && let Some(k) = c.marks.iter().position(|x| x == m)
                {
                    counts[k] += 1.0;
                }
            }
            for (b, count) in c.coefficients.iter_mut().zip(counts) {
                b.fill(0.0);
                b[0] = count.ln();
            }
        }
        baseline = baseline.seal()?;
        selection.push(CandidateScore {
            candidate: i,
            training: model.score(&train)?,
            validation: model.score(&valid)?,
            intercept_validation: baseline.score(&valid)?,
            converged,
        });
        models.push(model);
    }
    selection.sort_by(|a, b| {
        a.validation
            .unsupported_rows
            .cmp(&b.validation.unsupported_rows)
            .then(
                a.validation
                    .negative_log_likelihood
                    .total_cmp(&b.validation.negative_log_likelihood),
            )
    });
    let best = selection[0].candidate;
    Ok(Fitted {
        model: models.swap_remove(best),
        selection,
        purged_episodes: purged,
        gap_episodes: gaps,
        validation_is_selection_data: true,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldoutReport {
    pub model_version: String,
    pub data_kind: DataKind,
    pub start: f64,
    pub end: f64,
    pub dataset_sha256: String,
    pub score: Score,
    pub independent_time_blocks: usize,
    pub complete_episodes: usize,
    pub unresolved_episodes: usize,
    pub block_log_scores: Vec<f64>,
    pub block_mean_score: Option<super::decision::Estimate>,
}
/// Final holdout cannot overlap fit OR structural/threshold selection data.
/// Synthetic evidence remains explicitly synthetic after export.
pub fn holdout(model: &Model, episodes: &[Episode], purge: f64) -> Result<HoldoutReport> {
    model.verify()?;
    if episodes.is_empty() || !purge.is_finite() || purge < 0.0 {
        return Err("invalid final holdout contract".into());
    }
    let mut ids = BTreeSet::new();
    let mut blocks: BTreeMap<String, Vec<Episode>> = BTreeMap::new();
    let mut complete = 0;
    let mut unresolved = 0;
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for e in episodes {
        e.validate(model.tick_lot_value)?;
        if e.start() <= model.selection_end + purge || !ids.insert(&e.id) {
            return Err("holdout overlaps fitting/selection or duplicates episodes".into());
        }
        start = start.min(e.start());
        end = end.max(e.final_state.time);
        if e.final_state.resolved() {
            complete += 1;
        } else {
            unresolved += 1;
        }
        blocks
            .entry(e.time_block.clone())
            .or_default()
            .push(e.clone());
    }
    let score = model.score(episodes)?;
    let mut block_log_scores = Vec::new();
    for rows in blocks.values() {
        let s = model.score(rows)?;
        if s.unsupported_rows == 0 && s.rows > 0 && s.gap_episodes == 0 {
            block_log_scores.push(s.negative_log_likelihood / s.rows as f64);
        }
    }
    let block_mean_score = if block_log_scores.len() >= 2 {
        Some(super::decision::estimate(&block_log_scores)?)
    } else {
        None
    };
    Ok(HoldoutReport {
        model_version: model.version.clone(),
        data_kind: model.data_kind,
        start,
        end,
        dataset_sha256: format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(episodes).map_err(|e| e.to_string())?)
        ),
        score,
        independent_time_blocks: blocks.len(),
        complete_episodes: complete,
        unresolved_episodes: unresolved,
        block_log_scores,
        block_mean_score,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionDomain {
    pub supported: Vec<Action>,
    pub legal_new_orders: u64,
    pub unsupported_new_orders: u64,
    pub search_gap_known: bool,
}
/// Every legal integer lot in the declared range is counted, including sizes
/// without evidence. No amount buckets or concavity assumptions hide missing
/// support; the direct baseline cannot price these missing counterfactuals.
pub fn actions(
    model: &Model,
    state: &State,
    rules: &trading_types::rules::LimitRules,
    side: i8,
    prices: (i64, i64),
    maximum_lots: i64,
    budget: &Budget,
) -> Result<ActionDomain> {
    model.verify()?;
    state.validate()?;
    rules.validate()?;
    budget.validate()?;
    if model.symbol != rules.symbol
        || state.symbol != model.symbol
        || model.rules_version != rules.version
        || ![-1, 1].contains(&side)
        || prices.0 <= 0
        || prices.1 < prices.0
        || maximum_lots <= 0
        || (prices.1 - prices.0) as u128 >= budget.states as u128
    {
        return Err("invalid supported action domain".into());
    }
    let mut supported = BTreeSet::new();
    let mut legal = 0_u64;
    let mut observed = 0_u64;
    for action in [Action::Wait, Action::Keep, Action::Cancel, Action::Exit] {
        if state.check_action(&action).is_ok()
            && (state.resolved() || model.cell(state, &action).is_ok())
        {
            supported.insert(action);
        }
    }
    if state.status == super::outcome::Status::Absent {
        for price in prices.0..=prices.1 {
            let atoms = price
                .checked_mul(rules.units.tick)
                .ok_or("price grid overflow")?;
            let Some((minimum, maximum)) = rules.quantity_domain(atoms, false)? else {
                continue;
            };
            let maximum = maximum.min(maximum_lots);
            if maximum < minimum {
                continue;
            }
            legal = legal
                .checked_add((maximum - minimum + 1) as u64)
                .ok_or("candidate domain cardinality overflow")?;
            for cell in &model.cells {
                if let Action::Post {
                    side: s,
                    price: p,
                    lots,
                } = &cell.key.action
                    && *s == side
                    && *p == price
                    && *lots >= minimum
                    && *lots <= maximum
                    && cell.key == Key::new(state, &cell.key.action)
                    && cell.basis.transform(&state.features, true).is_ok()
                    && !cell.marks.is_empty()
                    && supported.insert(cell.key.action.clone())
                {
                    observed += 1;
                }
            }
        }
    }
    Ok(ActionDomain {
        supported: supported.into_iter().collect(),
        legal_new_orders: legal,
        unsupported_new_orders: legal - observed,
        search_gap_known: observed == legal,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ensemble {
    pub models: Vec<Fitted>,
    pub seed: u64,
    pub block_count: usize,
    pub semantics: String,
}
/// Bootstrap whole training blocks, including all within-block dependence.
/// Selection/final-holdout data is never resampled into fitting. Unsupported
/// bootstrap outcomes stay visible in each fit's validation score.
pub fn ensemble(
    request: &FitRequest,
    replicates: usize,
    seed: u64,
    budget: &Budget,
) -> Result<Ensemble> {
    budget.validate()?;
    if replicates == 0 || replicates > budget.states {
        return Err("invalid direct ensemble budget".into());
    }
    // Validate the original split/provenance before manipulating episode IDs.
    fit(request, budget)?;
    let mut blocks: BTreeMap<String, Vec<Episode>> = BTreeMap::new();
    let mut rest = Vec::new();
    for e in &request.episodes {
        if !e.gap && e.final_state.time <= request.training_cutoff - request.purge_seconds {
            blocks
                .entry(e.time_block.clone())
                .or_default()
                .push(e.clone());
        } else {
            rest.push(e.clone());
        }
    }
    if blocks.len() < 2 {
        return Err(
            "at least two independent training blocks required for uncertainty ensemble".into(),
        );
    }
    let blocks: Vec<_> = blocks.into_values().collect();
    let mut rng = Random::new(seed);
    let mut models = Vec::new();
    for i in 0..replicates {
        let mut r = request.clone();
        r.version = format!("{}-block-{i}", r.version);
        r.episodes = rest.clone();
        for draw in 0..blocks.len() {
            let k = (rng.uniform() * blocks.len() as f64).floor() as usize;
            for e in &blocks[k] {
                let mut e = e.clone();
                e.id = format!("bootstrap-{i}-{draw}-{}", e.id);
                r.episodes.push(e);
            }
        }
        models.push(fit(&r, budget)?);
    }
    Ok(Ensemble{models,seed,block_count:blocks.len(),semantics:"working block-bootstrap parameter/model uncertainty; not an exact Bayesian posterior or a bound on omitted market mechanisms".into()})
}
