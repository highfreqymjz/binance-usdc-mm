//! Compare held-out squared errors of conditional lot means on nested partitions.
use super::*;
use crate::model_lifecycle::resource_pressure::{check_solver_memory, release_solver_scratch};
use mm_core::control::inventory::tree_bytes;
use mm_core::control::model::ScoreGain;

#[derive(Clone, Copy, Default)]
struct Score {
    weight: f64,
    mean: f64,
    scatter: f64,
}

impl Score {
    fn join(self, other: Self) -> Self {
        if self.weight == 0. {
            return other;
        }
        if other.weight == 0. {
            return self;
        }
        let weight = self.weight + other.weight;
        let fraction = other.weight / weight;
        let delta = other.mean - self.mean;
        Self {
            weight,
            mean: self.mean + fraction * delta,
            scatter: self.scatter + other.scatter + self.weight * fraction * delta * delta,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Group {
    start: i64,
    train: u64,
    excess: u128,
    // Held-out incumbent score, quantity and covariance.
    reference: Score,
    quantity: Score,
    covariance: f64,
}

impl Group {
    fn observe(&mut self, lots: i64, reference_score: f64, weight: f64) {
        if weight == 0. {
            return;
        }
        let q = lots as f64;
        self.covariance += self.reference.weight
            * (weight / (self.reference.weight + weight))
            * (q - self.quantity.mean)
            * (reference_score - self.reference.mean);
        self.reference = self.reference.join(Score {
            weight,
            mean: reference_score,
            scatter: 0.,
        });
        self.quantity = self.quantity.join(Score {
            weight,
            mean: q,
            scatter: 0.,
        });
    }

    fn absorb(&mut self, right: Self) {
        let shift = right.start - self.start;
        self.train += right.train;
        self.excess += right.excess + shift as u128 * u128::from(right.train);

        let weight = self.reference.weight + right.reference.weight;
        if weight > 0. {
            self.covariance += right.covariance
                + self.reference.weight
                    * (right.reference.weight / weight)
                    * (right.quantity.mean - self.quantity.mean)
                    * (right.reference.mean - self.reference.mean);
        }
        self.reference = self.reference.join(right.reference);
        self.quantity = self.quantity.join(right.quantity);
    }

    fn score(&self) -> Score {
        if self.reference.weight == 0. {
            return Score::default();
        }
        let center = self.start as f64 + self.excess as f64 / self.train as f64;
        // The group score is the
        // improvement over the incumbent in squared lot error.
        let intercept = -center * center;
        let slope = 2. * center;
        Score {
            weight: self.reference.weight,
            mean: intercept + slope * self.quantity.mean - self.reference.mean,
            scatter: (self.reference.scatter + slope * slope * self.quantity.scatter
                - 2. * slope * self.covariance)
                .max(0.),
        }
    }
}

fn replace(tree: &mut [Score], index: usize, value: Score) {
    let mut at = tree.len() / 2 + index;
    tree[at] = value;
    while at > 1 {
        at /= 2;
        tree[at] = tree[2 * at].join(tree[2 * at + 1]);
    }
}

type Trade = (u64, usize, i64);

fn compare(
    trades: &[Trade],
    through: u64,
    now: u64,
    rate: f64,
    next: &mut MarkBins,
    cancelled: &impl Fn() -> bool,
) -> Result<usize> {
    let earlier = fitting::mark_hierarchy(
        trades.iter().filter(|t| t.0 <= through).map(|t| t.2),
        1,
        cancelled,
    )?;
    let n = earlier.finest.len();
    let incumbent = next.edges.len().min(n);
    let reference_edges = earlier.edges(incumbent)?;
    let mut scores = vec![Score::default(); n + 1];
    let mut squared_weight = 0.;
    let mut samples = 0u64;
    for side in 0..2 {
        let mut training = Vec::with_capacity(trades.len());
        training.extend(
            trades
                .iter()
                .filter(|t| t.0 <= through && t.1 == side)
                .map(|t| t.2),
        );
        if training.is_empty() {
            continue;
        }
        let supported = fitting::supported_edges(&training, &earlier.finest)?;
        let ref_edges = fitting::supported_edges(&training, &reference_edges)?;
        let mut means = vec![(0., 0.); ref_edges.len() + 1];
        for &q in &training {
            let (sum, n) = &mut means[ref_edges.partition_point(|e| *e <= q)];
            *sum += q as f64;
            *n += 1.;
        }
        let mut groups: Vec<_> = (0..=n)
            .map(|i| Group {
                start: if i == 0 { 1 } else { earlier.finest[i - 1] },
                ..Group::default()
            })
            .collect();
        for &(at, channel, lots) in trades {
            if cancelled() {
                return Err("mark comparison superseded".into());
            }
            if channel != side {
                continue;
            }
            let index = earlier.finest.partition_point(|&edge| edge <= lots);
            let group = &mut groups[index];
            if at <= through {
                group.train += 1;
                group.excess += (lots - group.start) as u128;
            } else {
                let weight = (-rate * ((now - at) as f64 / 1e9)).exp();
                let (sum, n) = means[ref_edges.partition_point(|e| *e <= lots)];
                let c = sum / n;
                group.observe(lots, c * (2. * lots as f64 - c), weight);
                squared_weight += weight * weight;
                samples += 1;
            }
        }
        // Same channel-local coarsening as mark_law at every nested cut.
        let mut parent: Vec<_> = (0..groups.len()).collect();
        let mut root = 0;
        for j in 1..groups.len() {
            if supported.binary_search(&groups[j].start).is_ok() {
                root = j;
                continue;
            }
            let right = std::mem::take(&mut groups[j]);
            groups[root].absorb(right);
            parent[j] = root;
        }
        fn find(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        let leaves = groups.len();
        let mut tree = vec![Score::default(); 2 * leaves];
        for (leaf, group) in tree[leaves..].iter_mut().zip(&groups) {
            *leaf = group.score();
        }
        for i in (1..leaves).rev() {
            tree[i] = tree[2 * i].join(tree[2 * i + 1]);
        }
        for count in (1..=n).rev() {
            if cancelled() {
                return Err("mark comparison superseded".into());
            }
            let score = tree[1];
            scores[count] = scores[count].join(score);
            if count == 1 {
                break;
            }
            let (left, right) = earlier.merges[n - count];
            let left = find(&mut parent, left);
            let right = find(&mut parent, right);
            if left == right {
                continue;
            }
            parent[right] = left;
            let removed = groups[right];
            groups[left].absorb(removed);
            replace(&mut tree, right, Score::default());
            replace(&mut tree, left, groups[left].score());
        }
    }
    if samples == 0 {
        return Ok(incumbent);
    }
    if incumbent != next.edges.len() {
        next.gains.clear();
    }
    next.gains
        .retain(|&count, _| count <= n && count != incumbent);
    for (count, score) in scores.into_iter().enumerate().skip(1) {
        if count == incumbent {
            continue;
        }
        let sum = score.weight * score.mean;
        let squares = score.scatter + score.mean * sum;
        if !sum.is_finite() || !squares.is_finite() {
            return Err("nonfinite mark score".into());
        }
        next.gains.entry(count).or_default().merge_at(
            ScoreGain {
                samples,
                weight: score.weight,
                weight_squared: squared_weight,
                sum,
                squares,
                at_ns: now,
            },
            rate,
        );
    }
    let leading = next
        .gains
        .iter()
        .filter(|(_, gain)| gain.established())
        .max_by(|a, b| a.1.sum.total_cmp(&b.1.sum))
        .map(|(&count, _)| count);
    if leading.is_some() {
        next.gains.clear();
    }
    Ok(leading.unwrap_or(incumbent))
}

impl MarkBins {
    pub(super) fn select(
        &self,
        runs: &Runs,
        per_second: Option<f64>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self> {
        if per_second.is_some_and(|rate| !rate.is_finite() || rate < 0.) {
            return Err("invalid mark partition discount".into());
        }
        let records = runs
            .iter()
            .flat_map(|run| run.events.iter())
            .filter_map(|event| {
                event
                    .trade
                    .map(|trade| (event.receive_ns, usize::from(trade.side < 0), trade.lots))
            })
            .filter(|(_, _, lots)| *lots >= 1);
        let n = records.clone().count();
        if n == 0 {
            return Err("no mark quantity".into());
        }
        check_solver_memory(n.saturating_mul(size_of::<Trade>() + size_of::<i64>()))?;
        let mut trades = Vec::with_capacity(n);
        trades.extend(records);
        let mut quantities: Vec<i64> = trades.iter().map(|t| t.2).collect();
        quantities.sort_unstable();
        quantities.dedup();
        let d = quantities.len().max(2);
        drop(quantities);
        release_solver_scratch((n * size_of::<i64>()) as u64);
        // Only one hierarchy and one channel's comparison workspace
        // are live at once. Include the old gains copied into the fit.
        let retained = tree_bytes::<usize, ScoreGain>(d.max(self.gains.len())).saturating_add(
            (d.max(self.edges.len()) as u64).saturating_mul(size_of::<i64>() as u64),
        );
        let hierarchy = d.saturating_mul(size_of::<i64>() + size_of::<(usize, usize)>());
        let comparison = d
            .saturating_mul(
                size_of::<Group>()
                    + size_of::<usize>()
                    + size_of::<i64>()
                    + size_of::<bool>()
                    + 3 * size_of::<Score>()
                    + size_of::<mm_core::joint::hawkes::MarkBin>()
                    + size_of::<i64>()
                    + size_of::<f64>(),
            )
            .saturating_add(n.saturating_mul(size_of::<i64>()));
        let scratch = hierarchy.saturating_add(
            comparison.max(usize::try_from(fitting::mark_frontier_bytes(d)).unwrap_or(usize::MAX)),
        );
        check_solver_memory(
            scratch.saturating_add(usize::try_from(retained).unwrap_or(usize::MAX)),
        )?;
        let now = trades.iter().map(|t| t.0).max().ok_or("no mark quantity")?;
        let mut next = self.clone();
        let count = if let Some(through) = self.scored_through_ns
            && !self.edges.is_empty()
            && through < now
            && trades.iter().any(|t| t.0 <= through)
        {
            let rate = per_second.ok_or("missing learned mark partition discount")?;
            compare(&trades, through, now, rate, &mut next, &cancelled)?
        } else if self.edges.is_empty() {
            usize::MAX
        } else {
            self.edges.len()
        };
        let current = fitting::mark_hierarchy(trades.iter().map(|t| t.2), count, cancelled)?;
        if count > current.finest.len() {
            next.gains.clear();
        }
        next.edges = current.edges(count.min(current.finest.len()))?;
        next.scored_through_ns = Some(now.max(self.scored_through_ns.unwrap_or(0)));
        drop(current);
        drop(trades);
        release_solver_scratch(scratch.saturating_add(n * size_of::<Trade>()) as u64);
        Ok(next)
    }
}
