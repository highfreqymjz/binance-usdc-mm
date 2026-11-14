//! Adverse selection of passive fills (audit C3): the conditional
//! distribution of the mid-price move after a resting order is filled.
//!
//! A [`Sample`] is one (hypothetical or real) passive fill with its cell
//! (side, price relative to the touch, touch spread, top-of-book imbalance,
//! size of the trade that filled it, external reference deviation, hidden
//! state) and, for every declared horizon, two signed displacements in basis
//! points, positive when the price moved in the order's favour (up after a
//! buy):
//!
//! - `from_placement`: mid at fill + h against the mid when the order was
//!   admitted. The admission gate sees exactly that mid, and the per-fill
//!   edge before fees is then the half spread it computes plus this
//!   displacement (`edge = (mid(t+h) - p) * side = (mid0 - p) * side +
//!   (mid(t+h) - mid0) * side`): nothing is counted twice.
//! - `from_fill`: mid at fill + h against the mid at the fill. The model
//!   books the fill against its own mark at the fill, so this is the reset
//!   displacement of the mark after an own fill.
//!
//! [`table`] groups samples into cells and gives, per cell and horizon,
//! the mean, a time-block (cluster) standard error, a mean shrunk toward a
//! declared conservative prior (non-positive: unknown is never favourable),
//! and the lower bound `shrunk - z * se`. A cell with fewer than
//! `minimum_blocks` time blocks has no lower bound and is therefore unusable
//! (the gate refuses it). Samples within one block (default 300 s) are
//! treated as one cluster, since markouts of orders placed seconds apart
//! overlap. Held-out calibration splits the samples by time: cells are
//! fitted on the earlier part and the later part reports how many of its
//! fills fall inside the fitted per-fill predictive interval, and how many
//! held-out cell means lie at or above the fitted lower bound.
//!
//! Hidden-state conditioning needs a filtered posterior per fill; public
//! data has none, so `hidden` is `None` (one displacement for every hidden
//! state) unless the samples carry it. Samples from a public replay are
//! hypothetical orders under an assumed queue model, without our own
//! queue position or market impact: they are not production evidence and
//! say nothing about the toxicity of our own fills (audit D2).
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Millibasis points per basis point (fee rates use the same unit).
pub const MILLIBP_PER_BP: f64 = 1_000.0;

/// Cell of one fill. Gate cells leave `volume_bin`, `reference_bin` and
/// `hidden` at `None`: the admission gate cannot know the size of the trade
/// that will fill the order, and pools over them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellKey {
    /// 1: our bid was filled (we bought); -1: our ask.
    pub side: i8,
    /// Our price against our own side's touch at admission, in ticks,
    /// positive inside the spread (1 improve, 0 join, -1 one tick behind).
    pub level_ticks: i64,
    /// Touch spread at admission in ticks, capped at `Bins::spread_cap`.
    pub spread_ticks: i64,
    pub imbalance_bin: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_bin: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_bin: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<usize>,
    /// Time since the touch mid last changed, at admission, binned by
    /// `Bins::since_change_ms` (`None` without edges). Observable before
    /// quoting, but not a kernel gate dimension: the gate pools it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_change_bin: Option<usize>,
    /// A local pre-quote condition of the instrument itself (own-side
    /// touch quantity change, recent taker flow; the estimate's plan
    /// names which), binned by `Bins::signal_edges`. Offline research
    /// resolution: the gate pools it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_bin: Option<usize>,
}
impl CellKey {
    /// The admission gate's cell: unknowable dimensions pooled, and the
    /// dimensions the kernel's gate table does not carry.
    pub fn gate(&self) -> Self {
        Self {
            volume_bin: None,
            reference_bin: None,
            hidden: None,
            since_change_bin: None,
            signal_bin: None,
            ..self.clone()
        }
    }
    /// The scenario cell: every dimension observable before the quote is
    /// posted (side, level, spread, imbalance, time since the last mid
    /// change), the size of the filling trade and the hidden state pooled.
    /// An offline research resolution, not a kernel gate.
    pub fn scenario(&self) -> Self {
        Self {
            volume_bin: None,
            hidden: None,
            ..self.clone()
        }
    }
}

/// Binning shared by the estimator and the admission gate, so both put a
/// quote in the same cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bins {
    /// Edges of the touch imbalance `(bid - ask) / (bid + ask)` in permille,
    /// increasing, inside (-1000, 1000): bin = number of edges at or below.
    pub imbalance_permille: Vec<i64>,
    /// Spreads of this many ticks or more share one cell.
    pub spread_cap: i64,
    /// Edges of the filling trade size in lots, increasing, positive.
    pub volume_lots: Vec<f64>,
    /// Edges of the reference deviation in bp, increasing (no reference
    /// source: `reference_bin` stays `None`).
    #[serde(default)]
    pub reference_bp: Vec<f64>,
    /// Edges of the time since the last mid change in ms, increasing,
    /// positive (none: `since_change_bin` stays `None`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub since_change_ms: Vec<u64>,
    /// Edges of the local signal, increasing (none: `signal_bin` stays
    /// `None`). A NaN signal (its own condition, e.g. the touch price
    /// moved) takes the bin after the last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signal_edges: Vec<f64>,
}
impl Bins {
    pub fn validate(&self) -> Result<()> {
        let increasing = |v: &[i64]| v.windows(2).all(|w| w[0] < w[1]);
        let increasing_f =
            |v: &[f64]| v.iter().all(|x| x.is_finite()) && v.windows(2).all(|w| w[0] < w[1]);
        if !increasing(&self.imbalance_permille)
            || self
                .imbalance_permille
                .iter()
                .any(|e| !(-999..=999).contains(e))
            || self.spread_cap < 1
            || !increasing_f(&self.volume_lots)
            || self.volume_lots.iter().any(|v| *v <= 0.0)
            || !increasing_f(&self.reference_bp)
            || !self.since_change_ms.windows(2).all(|w| w[0] < w[1])
            || self.since_change_ms.first() == Some(&0)
            || !increasing_f(&self.signal_edges)
        {
            return Err("invalid adverse selection bins".into());
        }
        Ok(())
    }
    /// Exact for integer quantities (the kernel's lots); `None` without
    /// quantity on either side.
    pub fn imbalance_bin(&self, bid_quantity: f64, ask_quantity: f64) -> Option<usize> {
        let total = bid_quantity + ask_quantity;
        if total.is_nan() || total <= 0.0 || bid_quantity < 0.0 || ask_quantity < 0.0 {
            return None;
        }
        let scaled = 1_000.0 * (bid_quantity - ask_quantity);
        Some(
            self.imbalance_permille
                .iter()
                .filter(|e| scaled >= **e as f64 * total)
                .count(),
        )
    }
    pub fn spread_bin(&self, spread_ticks: i64) -> i64 {
        spread_ticks.min(self.spread_cap)
    }
    pub fn volume_bin(&self, lots: f64) -> usize {
        self.volume_lots.iter().filter(|e| lots >= **e).count()
    }
    pub fn reference_bin(&self, deviation_bp: Option<f64>) -> Option<usize> {
        deviation_bp.map(|d| self.reference_bp.iter().filter(|e| d >= **e).count())
    }
    /// `None` without edges or without a known signal.
    pub fn signal_bin(&self, signal: Option<f64>) -> Option<usize> {
        if self.signal_edges.is_empty() {
            return None;
        }
        signal.map(|v| {
            if v.is_nan() {
                self.signal_edges.len() + 1
            } else {
                self.signal_edges.iter().filter(|e| v >= **e).count()
            }
        })
    }
    /// `None` without edges or without a known last change.
    pub fn since_change_bin(&self, since_ms: Option<u64>) -> Option<usize> {
        if self.since_change_ms.is_empty() {
            return None;
        }
        since_ms.map(|d| self.since_change_ms.iter().filter(|e| d >= **e).count())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub key: CellKey,
    /// Admission time (ns, any monotonic clock); orders blocks in time.
    pub time_ns: u64,
    /// One value per horizon, bp, positive in the order's favour.
    pub from_placement_bp: Vec<f64>,
    pub from_fill_bp: Vec<f64>,
    /// Mid at fill + h against the order's own price: the per-fill edge
    /// before fees (half spread captured plus displacement). Empty when
    /// the source did not record it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from_price_bp: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    FromPlacement,
    FromFill,
    /// Per-fill edge before fees, against the order's price.
    FromPrice,
}
fn value(s: &Sample, measure: Measure, h: usize) -> f64 {
    match measure {
        Measure::FromPlacement => s.from_placement_bp[h],
        Measure::FromFill => s.from_fill_bp[h],
        Measure::FromPrice => s.from_price_bp[h],
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// Horizons after the fill, seconds (the audit asks for at least 1, 5
    /// and 60).
    pub horizons_s: Vec<f64>,
    pub block_ns: u64,
    /// One-sided normal quantile of the lower bound (1.645: 95 %).
    pub z: f64,
    /// Conservative prior mean, bp, at most 0.
    pub prior_mean_bp: f64,
    /// Weight of the prior in samples.
    pub prior_samples: f64,
    pub minimum_blocks: usize,
    /// Per-fill predictive interval quantiles (e.g. 0.1 and 0.9).
    pub interval: (f64, f64),
    /// Later fraction of the samples (by time) held out for calibration.
    pub holdout_fraction: f64,
}
impl Options {
    pub fn validate(&self) -> Result<()> {
        if self.horizons_s.is_empty()
            || self.horizons_s.iter().any(|h| !h.is_finite() || *h <= 0.0)
            || self.block_ns == 0
            || !self.z.is_finite()
            || self.z <= 0.0
            || !self.prior_mean_bp.is_finite()
            || self.prior_mean_bp > 0.0
            || !self.prior_samples.is_finite()
            || self.prior_samples < 0.0
            || self.minimum_blocks < 2
            || !(0.0 < self.interval.0
                && self.interval.0 < self.interval.1
                && self.interval.1 < 1.0)
            || !(0.0..1.0).contains(&self.holdout_fraction)
        {
            return Err(
                "invalid adverse selection options (the prior mean may not be favourable)".into(),
            );
        }
        Ok(())
    }
}

/// One cell at one horizon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonEstimate {
    pub horizon_s: f64,
    pub mean_bp: f64,
    /// Time-block (cluster-robust) standard error of the mean.
    pub block_se_bp: Option<f64>,
    pub shrunk_bp: f64,
    /// `shrunk - z * se * n / (n + prior)`; `None` with too few blocks.
    pub lower_bp: Option<f64>,
    /// Empirical per-fill quantiles at `Options::interval`.
    pub interval_bp: (f64, f64),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellEstimate {
    pub key: CellKey,
    pub samples: usize,
    pub blocks: usize,
    pub horizons: Vec<HorizonEstimate>,
}
impl CellEstimate {
    /// The most adverse lower bound over the horizons; `None` when any
    /// horizon has none.
    pub fn worst_lower_bp(&self) -> Option<f64> {
        self.horizons
            .iter()
            .map(|h| h.lower_bp)
            .try_fold(f64::INFINITY, |a, l| l.map(|l| a.min(l)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonCalibration {
    pub horizon_s: f64,
    /// Held-out fills whose train cell (gate resolution) exists.
    pub fills: usize,
    /// Of those, inside the train cell's predictive interval.
    pub inside_interval: usize,
    pub nominal_interval: f64,
    /// Held-out cells (gate resolution) with enough blocks on both sides.
    pub cells: usize,
    /// Of those, whose held-out mean is at or above the train lower bound.
    pub mean_at_or_above_lower: usize,
    /// Held-out log score of a normal predictive per fill (train cell mean
    /// and per-fill standard deviation): summed nats.
    pub log_score: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Calibration {
    pub train_samples: usize,
    pub holdout_samples: usize,
    pub split_time_ns: Option<u64>,
    pub measure: Measure,
    pub horizons: Vec<HorizonCalibration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Table {
    pub measure: Measure,
    /// Full-resolution cells.
    pub cells: Vec<CellEstimate>,
    /// Gate-resolution cells (pooled over volume, reference, hidden and
    /// the time since the last mid change).
    pub gate_cells: Vec<CellEstimate>,
    /// Scenario cells ([`CellKey::scenario`]): every pre-quote dimension.
    #[serde(default)]
    pub scenario_cells: Vec<CellEstimate>,
}
impl Table {
    pub fn gate_cell(&self, key: &CellKey) -> Option<&CellEstimate> {
        self.gate_cells.iter().find(|c| &c.key == key)
    }
    pub fn cell(&self, key: &CellKey) -> Option<&CellEstimate> {
        self.cells.iter().find(|c| &c.key == key)
    }
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}
fn quantile(sorted: &[f64], q: f64) -> f64 {
    // Linear interpolation between order statistics.
    let x = q * (sorted.len() - 1) as f64;
    let i = x.floor() as usize;
    let j = (i + 1).min(sorted.len() - 1);
    sorted[i] + (sorted[j] - sorted[i]) * (x - i as f64)
}

/// Cluster-robust standard error of the mean of `values`, clustered by
/// `blocks` (block ids parallel to values). `None` below two blocks.
pub fn block_standard_error(values: &[f64], blocks: &[u64]) -> Option<f64> {
    let n = values.len();
    if n == 0 {
        return None;
    }
    let m = mean(values);
    let mut sums: BTreeMap<u64, f64> = BTreeMap::new();
    for (v, b) in values.iter().zip(blocks) {
        *sums.entry(*b).or_default() += v - m;
    }
    let g = sums.len();
    if g < 2 {
        return None;
    }
    let s: f64 = sums.values().map(|x| x * x).sum();
    Some((s * g as f64 / (g as f64 - 1.0)).sqrt() / n as f64)
}

fn cell_estimate(
    key: CellKey,
    samples: &[&Sample],
    measure: Measure,
    options: &Options,
) -> CellEstimate {
    let blocks: Vec<u64> = samples
        .iter()
        .map(|s| s.time_ns / options.block_ns)
        .collect();
    let distinct = blocks
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let n = samples.len() as f64;
    let horizons = options
        .horizons_s
        .iter()
        .enumerate()
        .map(|(h, horizon_s)| {
            let values: Vec<f64> = samples.iter().map(|s| value(s, measure, h)).collect();
            let m = mean(&values);
            let se = block_standard_error(&values, &blocks);
            let weight = n / (n + options.prior_samples);
            let shrunk = weight * m + (1.0 - weight) * options.prior_mean_bp;
            let lower = se
                .filter(|_| distinct >= options.minimum_blocks)
                .map(|se| shrunk - options.z * se * weight);
            let mut sorted = values.clone();
            sorted.sort_by(f64::total_cmp);
            HorizonEstimate {
                horizon_s: *horizon_s,
                mean_bp: m,
                block_se_bp: se,
                shrunk_bp: shrunk,
                lower_bp: lower,
                interval_bp: (
                    quantile(&sorted, options.interval.0),
                    quantile(&sorted, options.interval.1),
                ),
            }
        })
        .collect();
    CellEstimate {
        key,
        samples: samples.len(),
        blocks: distinct,
        horizons,
    }
}

fn group<'a>(
    samples: impl Iterator<Item = &'a Sample>,
    key: impl Fn(&CellKey) -> CellKey,
) -> BTreeMap<CellKey, Vec<&'a Sample>> {
    let mut cells: BTreeMap<CellKey, Vec<&Sample>> = BTreeMap::new();
    for s in samples {
        cells.entry(key(&s.key)).or_default().push(s);
    }
    cells
}

fn check(samples: &[Sample], measure: Measure, options: &Options) -> Result<()> {
    options.validate()?;
    let h = options.horizons_s.len();
    if samples.iter().any(|s| {
        s.from_placement_bp.len() != h
            || s.from_fill_bp.len() != h
            || (measure == Measure::FromPrice && s.from_price_bp.len() != h)
            || (!s.from_price_bp.is_empty() && s.from_price_bp.len() != h)
            || s.from_placement_bp
                .iter()
                .chain(&s.from_fill_bp)
                .chain(&s.from_price_bp)
                .any(|v| !v.is_finite())
            || !matches!(s.key.side, 1 | -1)
    }) {
        return Err("adverse selection sample does not match the horizons or is invalid".into());
    }
    Ok(())
}

/// Cells of `samples` at both resolutions for one measure.
pub fn table(samples: &[Sample], measure: Measure, options: &Options) -> Result<Table> {
    check(samples, measure, options)?;
    let build = |cells: BTreeMap<CellKey, Vec<&Sample>>| {
        cells
            .into_iter()
            .map(|(k, v)| cell_estimate(k, &v, measure, options))
            .collect::<Vec<_>>()
    };
    Ok(Table {
        measure,
        cells: build(group(samples.iter(), |k| k.clone())),
        gate_cells: build(group(samples.iter(), CellKey::gate)),
        scenario_cells: build(group(samples.iter(), CellKey::scenario)),
    })
}

/// Fit gate-resolution cells on the earlier samples and score the later
/// ones (see the module documentation).
pub fn calibrate(samples: &[Sample], measure: Measure, options: &Options) -> Result<Calibration> {
    check(samples, measure, options)?;
    let mut ordered: Vec<&Sample> = samples.iter().collect();
    ordered.sort_by_key(|s| s.time_ns);
    let split = ((ordered.len() as f64) * (1.0 - options.holdout_fraction)).floor() as usize;
    let split_time_ns = ordered.get(split).map(|s| s.time_ns);
    // Never let one block straddle the split.
    let (train, holdout): (Vec<&Sample>, Vec<&Sample>) = match split_time_ns {
        Some(t) => {
            let boundary = t / options.block_ns;
            ordered
                .into_iter()
                .partition(|s| s.time_ns / options.block_ns < boundary)
        }
        None => (ordered, vec![]),
    };
    let fitted: BTreeMap<CellKey, CellEstimate> = group(train.iter().copied(), CellKey::gate)
        .into_iter()
        .map(|(k, v)| (k.clone(), cell_estimate(k, &v, measure, options)))
        .collect();
    let held: BTreeMap<CellKey, CellEstimate> = group(holdout.iter().copied(), CellKey::gate)
        .into_iter()
        .map(|(k, v)| (k.clone(), cell_estimate(k, &v, measure, options)))
        .collect();
    // Per-fill standard deviation of each train cell (for the log score).
    let train_cells = group(train.iter().copied(), CellKey::gate);
    let horizons = options
        .horizons_s
        .iter()
        .enumerate()
        .map(|(h, horizon_s)| {
            let value = |s: &Sample| value(s, measure, h);
            let mut fills = 0;
            let mut inside = 0;
            let mut log_score = 0.0;
            for s in &holdout {
                let key = s.key.gate();
                let Some(cell) = fitted.get(&key) else {
                    continue;
                };
                fills += 1;
                let (lo, hi) = cell.horizons[h].interval_bp;
                let v = value(s);
                if lo <= v && v <= hi {
                    inside += 1;
                }
                let train_values: Vec<f64> = train_cells[&key].iter().map(|s| value(s)).collect();
                let m = mean(&train_values);
                let var = train_values.iter().map(|x| (x - m).powi(2)).sum::<f64>()
                    / (train_values.len().max(2) - 1) as f64;
                let var = var.max(1e-6);
                log_score +=
                    -0.5 * ((2.0 * std::f64::consts::PI * var).ln() + (v - m).powi(2) / var);
            }
            let mut cells = 0;
            let mut above = 0;
            for (key, h_cell) in &held {
                let Some(t_cell) = fitted.get(key) else {
                    continue;
                };
                let Some(lower) = t_cell.horizons[h].lower_bp else {
                    continue;
                };
                if h_cell.blocks < options.minimum_blocks {
                    continue;
                }
                cells += 1;
                if h_cell.horizons[h].mean_bp >= lower {
                    above += 1;
                }
            }
            HorizonCalibration {
                horizon_s: *horizon_s,
                fills,
                inside_interval: inside,
                nominal_interval: options.interval.1 - options.interval.0,
                cells,
                mean_at_or_above_lower: above,
                log_score,
            }
        })
        .collect();
    Ok(Calibration {
        train_samples: train.len(),
        holdout_samples: holdout.len(),
        split_time_ns,
        measure,
        horizons,
    })
}

/// Admission gate cell: the most adverse lower bound over the horizons,
/// in millibasis points, rounded down (toward the adverse side).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateCell {
    pub side: i8,
    pub level_ticks: i64,
    pub spread_ticks: i64,
    pub imbalance_bin: usize,
    /// Signed, positive in the order's favour (displacement from the mid
    /// at admission).
    pub lower_millibp: i64,
}
/// What the kernel's fee gate subtracts besides the maker fee: the
/// conservative post-fill displacement of the quote's cell. A quote whose
/// cell is absent is withheld.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateTable {
    /// sha256 of the estimate file the cells come from (it names the data).
    pub estimate_sha256: String,
    pub bins: GateBins,
    pub cells: Vec<GateCell>,
}
/// The integer part of [`Bins`] the kernel needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateBins {
    pub imbalance_permille: Vec<i64>,
    pub spread_cap: i64,
}
impl GateTable {
    pub fn validate(&self) -> Result<()> {
        let bins = Bins {
            imbalance_permille: self.bins.imbalance_permille.clone(),
            spread_cap: self.bins.spread_cap,
            volume_lots: vec![],
            reference_bp: vec![],
            since_change_ms: vec![],
            signal_edges: vec![],
        };
        bins.validate()?;
        let hex = self.estimate_sha256.len() == 64
            && self
                .estimate_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let mut keys = std::collections::BTreeSet::new();
        if !hex
            || self.cells.iter().any(|c| {
                !matches!(c.side, 1 | -1)
                    || c.spread_ticks < 1
                    || c.spread_ticks > self.bins.spread_cap
                    || c.imbalance_bin > self.bins.imbalance_permille.len()
                    || c.lower_millibp.abs() > 10_000_000
                    || !keys.insert((c.side, c.level_ticks, c.spread_ticks, c.imbalance_bin))
            })
        {
            return Err("invalid adverse selection gate table".into());
        }
        Ok(())
    }
    /// The cell of a quote of `side` at `price` (any integer price unit)
    /// on a touch `bid`/`ask` with quantities `bid_quantity`/`ask_quantity`.
    pub fn lookup(
        &self,
        side: i64,
        price: i128,
        tick: i128,
        bid: (i128, i128),
        ask: (i128, i128),
    ) -> Option<&GateCell> {
        if tick <= 0 {
            return None;
        }
        let touch = if side > 0 { bid.0 } else { ask.0 };
        let level = side as i128 * (price - touch);
        if level % tick != 0 || (ask.0 - bid.0) % tick != 0 {
            return None;
        }
        let level = i64::try_from(level / tick).ok()?;
        let spread = i64::try_from((ask.0 - bid.0) / tick).ok()?;
        let bins = Bins {
            imbalance_permille: self.bins.imbalance_permille.clone(),
            spread_cap: self.bins.spread_cap,
            volume_lots: vec![],
            reference_bp: vec![],
            since_change_ms: vec![],
            signal_edges: vec![],
        };
        let imbalance = bins.imbalance_bin(bid.1 as f64, ask.1 as f64)?;
        let spread = bins.spread_bin(spread);
        self.cells.iter().find(|c| {
            i64::from(c.side) == side
                && c.level_ticks == level
                && c.spread_ticks == spread
                && c.imbalance_bin == imbalance
        })
    }
}
/// Gate cells of a from-placement table: every gate cell with a lower
/// bound at every horizon. Cells without one are left out (withheld).
pub fn gate_table(table: &Table, bins: &Bins, estimate_sha256: &str) -> Result<GateTable> {
    if table.measure != Measure::FromPlacement {
        return Err("the admission gate needs displacements from the admission mid".into());
    }
    let cells = table
        .gate_cells
        .iter()
        .filter_map(|c| {
            let lower = c.worst_lower_bp()?;
            Some(GateCell {
                side: c.key.side,
                level_ticks: c.key.level_ticks,
                spread_ticks: c.key.spread_ticks,
                imbalance_bin: c.key.imbalance_bin,
                lower_millibp: (lower * MILLIBP_PER_BP).floor() as i64,
            })
        })
        .collect();
    let gate = GateTable {
        estimate_sha256: estimate_sha256.into(),
        bins: GateBins {
            imbalance_permille: bins.imbalance_permille.clone(),
            spread_cap: bins.spread_cap,
        },
        cells,
    };
    gate.validate()?;
    Ok(gate)
}

/// The kernel's quote admission arithmetic (`engine::State::fee_gate`), as
/// one function so that offline replays apply exactly the same gate: the
/// quote's cell must exist in `table`, and half the round-trip spread it
/// quotes around the touch mid must strictly exceed, on both legs, the
/// maker fee plus `margin` minus the cell's conservative displacement.
/// Prices, `tick` and the touch are in one integer price unit; quantities
/// in one integer (or consistent) unit.
#[allow(clippy::too_many_arguments)]
pub fn admit_passive_quote(
    maker_fee_millibp: i64,
    margin_millibp: i64,
    table: Option<&GateTable>,
    side: i64,
    price: i128,
    tick: i128,
    bid: (i128, i128),
    ask: (i128, i128),
) -> Result<()> {
    let cell = table
        .ok_or("no adverse selection estimate: new quotes withheld")?
        .lookup(side, price, tick, bid, ask)
        .ok_or("no adverse selection estimate for this quote's cell: new quotes withheld")?;
    let side = i128::from(side);
    // Twice the distance from the mid, in whole ticks (rounded down).
    let twice_edge = side * (bid.0 + ask.0 - 2 * price);
    let spread_ticks = twice_edge / tick;
    if spread_ticks <= 0 {
        return Err("quote at or through the mid earns no spread".into());
    }
    // The fee is charged on the lower leg of the implied round trip.
    let lower = if side > 0 {
        price
    } else {
        price - spread_ticks * tick
    };
    // The displacement is charged on both legs like the fee: the leg edge
    // is half spread + displacement - fee, so the fee rate is raised by it.
    let fee = maker_fee_millibp
        .checked_add(margin_millibp)
        .and_then(|f| f.checked_sub(cell.lower_millibp))
        .ok_or("fee gate margin overflow")?;
    if !crate::contracts::half_spread_covers_maker_fee(
        fee,
        i64::try_from(tick).map_err(|_| "fee gate tick overflow")?,
        i64::try_from(lower).map_err(|_| "fee gate price overflow")?,
        i64::try_from(spread_ticks).map_err(|_| "fee gate spread overflow")?,
    )? {
        return Err("expected spread capture below maker fee, margin and adverse selection".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            horizons_s: vec![1.0, 5.0],
            block_ns: 100,
            z: 1.645,
            prior_mean_bp: -5.0,
            prior_samples: 10.0,
            minimum_blocks: 3,
            interval: (0.1, 0.9),
            holdout_fraction: 0.5,
        }
    }
    fn key(side: i8, volume: usize) -> CellKey {
        CellKey {
            side,
            level_ticks: 0,
            spread_ticks: 1,
            imbalance_bin: 1,
            volume_bin: Some(volume),
            reference_bin: None,
            hidden: None,
            since_change_bin: None,
            signal_bin: None,
        }
    }
    fn sample(side: i8, volume: usize, t: u64, v: f64) -> Sample {
        Sample {
            key: key(side, volume),
            time_ns: t,
            from_placement_bp: vec![v, v],
            from_fill_bp: vec![v + 1.0, v + 1.0],
            from_price_bp: vec![],
        }
    }

    #[test]
    fn block_standard_error_clusters_correlated_samples() {
        // Two blocks, each a constant: the naive se would be small, the
        // cluster se is the spread of the block means.
        let values = [1.0, 1.0, 1.0, 3.0, 3.0, 3.0];
        let blocks = [0, 0, 0, 1, 1, 1];
        let se = block_standard_error(&values, &blocks).unwrap();
        // sums of deviations: -3, +3; s = 18; g/(g-1) = 2; sqrt(36)/6 = 1.
        assert!((se - 1.0).abs() < 1e-12);
        assert!(block_standard_error(&values, &[0; 6]).is_none());
    }

    #[test]
    fn small_cells_are_shrunk_toward_the_conservative_prior_and_have_no_bound_below_the_block_minimum()
     {
        let o = options();
        // 2 blocks only: no lower bound (the gate withholds the cell).
        let few: Vec<Sample> = (0..4).map(|i| sample(1, 0, i * 40, 2.0)).collect();
        let t = table(&few, Measure::FromPlacement, &o).unwrap();
        assert_eq!(t.cells[0].blocks, 2);
        assert!(t.cells[0].horizons[0].lower_bp.is_none());
        assert!(t.cells[0].worst_lower_bp().is_none());
        // Shrinkage: 4 samples of +2 with prior -5 weight 10 -> (8 - 50)/14.
        assert!((t.cells[0].horizons[0].shrunk_bp - (-42.0 / 14.0)).abs() < 1e-12);
        // Many blocks of a favourable cell: the bound approaches the mean.
        let many: Vec<Sample> = (0..400)
            .map(|i| sample(1, 0, i * 100, 2.0 + if i % 2 == 0 { 0.5 } else { -0.5 }))
            .collect();
        let t = table(&many, Measure::FromPlacement, &o).unwrap();
        let lower = t.cells[0].worst_lower_bp().unwrap();
        assert!(lower > 1.7 && lower < 2.0, "{lower}");
        // A favourable prior is refused.
        let mut bad = o.clone();
        bad.prior_mean_bp = 0.5;
        assert!(table(&many, Measure::FromPlacement, &bad).is_err());
    }

    #[test]
    fn gate_cells_pool_the_dimensions_the_gate_cannot_see() {
        let o = options();
        let mut s: Vec<Sample> = (0..300).map(|i| sample(1, 0, i * 100, 1.0)).collect();
        s.extend((0..300).map(|i| sample(1, 2, i * 100, -3.0)));
        let t = table(&s, Measure::FromPlacement, &o).unwrap();
        assert_eq!(t.cells.len(), 2);
        assert_eq!(t.gate_cells.len(), 1);
        let pooled = &t.gate_cells[0];
        assert_eq!(pooled.samples, 600);
        assert!((pooled.horizons[0].mean_bp + 1.0).abs() < 1e-12);
        let bins = Bins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 3,
            volume_lots: vec![1.0, 10.0],
            reference_bp: vec![],
            since_change_ms: vec![],
            signal_edges: vec![],
        };
        let sha = "ab".repeat(32);
        let gate = gate_table(&t, &bins, &sha).unwrap();
        assert_eq!(gate.cells.len(), 1);
        assert!(gate.cells[0].lower_millibp < -1_000);
        // From-fill tables are not admission tables.
        let f = table(&s, Measure::FromFill, &o).unwrap();
        assert!(gate_table(&f, &bins, &sha).is_err());
        // Lookup: a join bid on a 1-tick touch, bid-heavy book.
        let found = gate
            .lookup(1, 1000, 10, (1000, 5), (1010, 5))
            .expect("cell");
        assert_eq!(found, &gate.cells[0]);
        // Behind the touch, or the other side: no cell, withheld.
        assert!(gate.lookup(1, 990, 10, (1000, 5), (1010, 5)).is_none());
        assert!(gate.lookup(-1, 1010, 10, (1000, 5), (1010, 5)).is_none());
    }

    #[test]
    fn imbalance_bins_are_exact_on_integer_quantities() {
        let bins = Bins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 3,
            volume_lots: vec![1.0],
            reference_bp: vec![],
            since_change_ms: vec![],
            signal_edges: vec![],
        };
        // (6 - 4) / 10 = 200 permille: at the edge counts as above it.
        assert_eq!(bins.imbalance_bin(6.0, 4.0), Some(2));
        assert_eq!(bins.imbalance_bin(5.0, 5.0), Some(1));
        assert_eq!(bins.imbalance_bin(4.0, 6.0), Some(1));
        assert_eq!(bins.imbalance_bin(3.0, 7.0), Some(0));
        assert_eq!(bins.imbalance_bin(0.0, 0.0), None);
        assert_eq!(bins.spread_bin(7), 3);
        assert_eq!(bins.volume_bin(0.5), 0);
        assert_eq!(bins.volume_bin(1.0), 1);
    }

    #[test]
    fn calibration_reports_held_out_interval_coverage_and_bound_validity() {
        let o = options();
        // Stationary cell: alternating values, so the interval of the first
        // half covers 80 % of the second.
        let s: Vec<Sample> = (0..1000)
            .map(|i| sample(1, 0, i * 10, ((i * 7919) % 10) as f64 - 4.5))
            .collect();
        let c = calibrate(&s, Measure::FromPlacement, &o).unwrap();
        assert_eq!(c.train_samples + c.holdout_samples, 1000);
        let h = &c.horizons[0];
        assert_eq!(h.fills, c.holdout_samples);
        let coverage = h.inside_interval as f64 / h.fills as f64;
        assert!((0.7..=0.95).contains(&coverage), "{coverage}");
        assert_eq!(h.cells, 1);
        assert_eq!(h.mean_at_or_above_lower, 1);
        // A regime change: held-out displacements much worse than trained.
        let mut s2: Vec<Sample> = (0..500)
            .map(|i| sample(1, 0, i * 10, 3.0 + (i % 3) as f64))
            .collect();
        s2.extend((500..1000).map(|i| sample(1, 0, i * 10, -10.0 + (i % 3) as f64)));
        let c = calibrate(&s2, Measure::FromPlacement, &o).unwrap();
        assert_eq!(c.horizons[0].inside_interval, 0);
        assert_eq!(c.horizons[0].mean_at_or_above_lower, 0);
    }
}
