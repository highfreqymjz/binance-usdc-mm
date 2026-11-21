//! One exchange-event-time day, one-second UTC buckets, no forward fill.
//! Fit labels must mature strictly inside the training partition. The only
//! predictor inputs are the origin bucket's closing quote and accumulated OFI.
use crate::Result;
use mm_core::decimal::scaled;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, path::Path};

const DAY: usize = 86_400;
const VERSION: &str = "um-bookticker-mid-direction-1s-v1";
const HEADER: &str =
    "update_id,best_bid_price,best_bid_qty,best_ask_price,best_ask_qty,transaction_time,event_time";
const MODELS: [&str; 3] = ["unconditional", "microprice_minus_mid_sign", "l1_ofi_sign"];

#[derive(Clone, Copy)]
struct Quote {
    bid: i64,
    ask: i64,
    bid_qty: i64,
    ask_qty: i64,
}
impl Quote {
    fn twice_mid(self) -> i128 {
        i128::from(self.bid) + i128::from(self.ask)
    }
    fn ofi(self, prev: Self) -> i128 {
        let bid = match self.bid.cmp(&prev.bid) {
            Ordering::Greater => i128::from(self.bid_qty),
            Ordering::Less => -i128::from(prev.bid_qty),
            Ordering::Equal => i128::from(self.bid_qty - prev.bid_qty),
        };
        let ask = match self.ask.cmp(&prev.ask) {
            Ordering::Less => i128::from(self.ask_qty),
            Ordering::Greater => -i128::from(prev.ask_qty),
            Ordering::Equal => i128::from(self.ask_qty - prev.ask_qty),
        };
        bid - ask
    }
}
#[derive(Clone, Copy)]
struct Bucket {
    quote: Quote,
    ofi: i128,
}
fn sign_bin(x: i128) -> usize {
    (1 + x.signum()) as usize
}
impl Bucket {
    fn states(self) -> [usize; 3] {
        [
            0,
            sign_bin(i128::from(self.quote.bid_qty - self.quote.ask_qty)),
            sign_bin(self.ofi),
        ]
    }
}
#[derive(Serialize)]
struct Source {
    archive_url: String,
    csv_sha256: String,
    csv_bytes: usize,
    first_event_ms: u64,
    last_event_ms: u64,
    first_update_id: u64,
    last_update_id: u64,
    quote_rows: u64,
    train_quote_rows: u64,
    event_minus_transaction_ms_max: u64,
    event_minus_transaction_ms_mean: f64,
}
struct Day {
    start: u64,
    buckets: Vec<Option<Bucket>>,
    source: Source,
}
fn read_day(csv: &[u8], path: &Path, symbol: &str, sha: &str, split: u64) -> Result<Day> {
    crate::validate_symbol(symbol)?;
    let digest = format!("{:x}", Sha256::digest(csv));
    if digest != sha {
        return Err("CSV digest mismatch".into());
    }
    let mut lines = std::str::from_utf8(csv).map_err(|e| e.to_string())?.lines();
    if lines.next() != Some(HEADER) {
        return Err("expected official UM daily bookTicker header".into());
    }
    let mut buckets: Vec<Option<Bucket>> = vec![None; DAY];
    let mut previous: Option<(u64, u64, Quote)> = None;
    let mut first = 0;
    let mut first_id = 0;
    let mut rows = 0u64;
    let mut train_rows = 0u64;
    let (mut lag_sum, mut lag_max) = (0u128, 0);
    for (i, line) in lines.enumerate() {
        let mut fields = line.split(',');
        let mut field = || {
            fields
                .next()
                .ok_or_else(|| format!("short CSV row {}", i + 2))
        };
        let number = |s: &str| {
            s.parse::<u64>()
                .map_err(|_| format!("invalid integer on CSV row {}", i + 2))
        };
        let id = number(field()?)?;
        let q = Quote {
            bid: scaled(field()?, 8)?,
            bid_qty: scaled(field()?, 8)?,
            ask: scaled(field()?, 8)?,
            ask_qty: scaled(field()?, 8)?,
        };
        let txn = number(field()?)?;
        let event = number(field()?)?;
        if fields.next().is_some()
            || q.bid <= 0
            || q.ask <= q.bid
            || q.bid_qty <= 0
            || q.ask_qty <= 0
            || txn > event
        {
            return Err(format!("invalid quote or clock on CSV row {}", i + 2));
        }
        if previous.is_none() {
            first = event;
            first_id = id;
        }
        let day_ms = DAY as u64 * 1000;
        if event / day_ms != first / day_ms
            || previous.is_some_and(|(t, seq, _)| event < t || seq >= id)
        {
            return Err(format!(
                "day, event time or update id out of order on CSV row {}",
                i + 2
            ));
        }
        let sec = event / 1000;
        let bucket = buckets[sec as usize % DAY].get_or_insert(Bucket { quote: q, ofi: 0 });
        // Never infer an OFI transition across a missing second.
        if let Some((_, _, prev)) = previous.filter(|(t, _, _)| sec - t / 1000 <= 1) {
            bucket.ofi += q.ofi(prev);
        }
        bucket.quote = q;
        previous = Some((event, id, q));
        rows += 1;
        train_rows += u64::from(event < split);
        lag_sum += u128::from(event - txn);
        lag_max = lag_max.max(event - txn);
    }
    let (last, id, _) = previous.ok_or("empty public archive")?;
    let date = time::OffsetDateTime::from_unix_timestamp((first / 1000) as i64)
        .map_err(|e| e.to_string())?
        .date();
    let stem = format!("{symbol}-bookTicker-{date}");
    if path.file_stem().and_then(|s| s.to_str()) != Some(stem.as_str())
        || path.extension().and_then(|s| s.to_str()) != Some("csv")
    {
        return Err("CSV filename must match symbol, product and observed UTC day".into());
    }
    Ok(Day {
        start: first - first % (DAY as u64 * 1000),
        buckets,
        source: Source {
            archive_url: format!(
                "https://data.binance.vision/data/futures/um/daily/bookTicker/{symbol}/{stem}.zip"
            ),
            csv_sha256: digest,
            csv_bytes: csv.len(),
            first_event_ms: first,
            last_event_ms: last,
            first_update_id: first_id,
            last_update_id: id,
            quote_rows: rows,
            train_quote_rows: train_rows,
            event_minus_transaction_ms_max: lag_max,
            event_minus_transaction_ms_mean: lag_sum as f64 / rows as f64,
        },
    })
}

#[derive(Serialize, Default, Debug, PartialEq)]
struct Frozen {
    // Model, origin state, outcome (down, flat, up). Conditional states are negative, zero, positive.
    counts: [Vec<[u64; 3]>; 3],
    absolute_twice_mid_move_q95_atoms: i128,
}
impl Frozen {
    fn fit(buckets: &[Option<Bucket>]) -> Result<Self> {
        let mut counts = [vec![[0; 3]; 1], vec![[0; 3]; 3], vec![[0; 3]; 3]];
        let mut moves = Vec::new();
        for pair in buckets.windows(2) {
            if let [Some(origin), Some(next)] = pair {
                let delta = next.quote.twice_mid() - origin.quote.twice_mid();
                moves.push(delta.abs());
                for (m, state) in origin.states().into_iter().enumerate() {
                    counts[m][state][sign_bin(delta)] += 1;
                }
            }
        }
        if moves.is_empty() {
            return Err("empty mature training denominator".into());
        }
        let rank = (95 * moves.len()).div_ceil(100) - 1;
        let (_, q95, _) = moves.select_nth_unstable(rank);
        Ok(Self {
            counts,
            absolute_twice_mid_move_q95_atoms: *q95,
        })
    }
    fn predict(&self, origin: Bucket) -> [[f64; 3]; 3] {
        std::array::from_fn(|m| {
            let counts = self.counts[m][origin.states()[m]];
            counts.map(|n| (n + 1) as f64 / (counts.iter().sum::<u64>() + 3) as f64)
        })
    }
}
#[derive(Serialize)]
pub struct PublicRow<'a> {
    symbol: &'a str,
    frozen_sha256: &'a str,
    csv_sha256: &'a str,
    decision_ms: u64, // exclusive upper bound of the origin bucket
    maturity_ms: u64,
    origin_twice_mid_atoms: i128,
    states: [usize; 3],
    probabilities_down_flat_up: [[f64; 3]; 3],
    realized_twice_mid_change_atoms: Option<i128>,
}
#[derive(Default, Serialize)]
struct Score {
    mean_nll: f64,
    mean_brier: f64,
    /// Reliability diagram, one bin per distinct model state (constant prediction).
    observed_by_state: Vec<[u64; 3]>,
}
// A quote archive identifies endpoint labels only. A release observation-law
// score needs a bound release and a compatible received-packet history.
#[derive(Serialize)]
struct ReleaseCoverage {
    status: &'static str,
    compatible_intervals_scored: usize,
    mean_nll: Option<f64>,
}
#[derive(Serialize)]
pub struct Report {
    schema: &'static str,
    scope: &'static str,
    current_release_qr_hawkes: ReleaseCoverage,
    symbol: String,
    source: Source,
    split_ms: u64,
    horizon_ms: u64,
    model_order: [&'static str; 3],
    frozen: Frozen,
    frozen_sha256: String,
    train_mature_pairs: u64,
    holdout_seconds: usize,
    holdout_missing_origins: usize,
    holdout_origins_without_maturity: usize,
    holdout_mature_pairs: usize,
    scores: [Score; 3],
    within_training_q95: usize,
    mid_mae: f64,
    microprice_mae: f64,
}
/// `csv` is the bounded, uncompressed archive member. Its supplied digest and
/// filename are checked here. Verification against the official ZIP checksum
/// happens at acquisition. `emit` receives immutable forecasts and optional
/// labels for downstream paired evaluation, including censored origins.
pub fn evaluate(
    csv: &[u8],
    path: &Path,
    symbol: &str,
    sha: &str,
    split: u64,
    mut emit: impl FnMut(&PublicRow<'_>) -> Result<()>,
) -> Result<Report> {
    let day = read_day(csv, path, symbol, sha, split)?;
    let offset = split
        .checked_sub(day.start)
        .ok_or("split before archive day")?;
    if !offset.is_multiple_of(1000) || !(2000..=(DAY as u64 - 2) * 1000).contains(&offset) {
        return Err("split must leave two seconds in each partition".into());
    }
    let (train, holdout) = day.buckets.split_at((offset / 1000) as usize);
    let frozen = Frozen::fit(train)?;
    if !holdout.windows(2).any(|w| w[0].is_some() && w[1].is_some()) {
        return Err("empty mature holdout denominator".into());
    }
    let frozen_sha256 = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(VERSION, symbol, split, &frozen)).map_err(|e| e.to_string())?
        )
    );
    let mut scores = std::array::from_fn(|m| Score {
        observed_by_state: vec![[0; 3]; frozen.counts[m].len()],
        ..Score::default()
    });
    let (mut missing, mut censored, mut n, mut covered) = (0, 0, 0, 0);
    let (mut mid_error, mut micro_error) = (0., 0.);
    for (i, origin) in holdout.iter().enumerate() {
        let Some(origin) = *origin else {
            missing += 1;
            continue;
        };
        let probabilities = frozen.predict(origin);
        let delta = holdout
            .get(i + 1)
            .copied()
            .flatten()
            .map(|b| b.quote.twice_mid() - origin.quote.twice_mid());
        let decision_ms = split + (i as u64 + 1) * 1000;
        emit(&PublicRow {
            symbol,
            csv_sha256: sha,
            frozen_sha256: &frozen_sha256,
            decision_ms,
            maturity_ms: decision_ms + 1000,
            origin_twice_mid_atoms: origin.quote.twice_mid(),
            states: origin.states(),
            probabilities_down_flat_up: probabilities,
            realized_twice_mid_change_atoms: delta,
        })?;
        let Some(delta) = delta else {
            censored += 1;
            continue;
        };
        let y = sign_bin(delta);
        for (m, p) in probabilities.into_iter().enumerate() {
            scores[m].mean_nll -= p[y].ln();
            scores[m].mean_brier += p
                .iter()
                .enumerate()
                .map(|(k, p)| (p - f64::from(k == y)).powi(2))
                .sum::<f64>();
            scores[m].observed_by_state[origin.states()[m]][y] += 1;
        }
        n += 1;
        covered += usize::from(delta.abs() <= frozen.absolute_twice_mid_move_q95_atoms);
        let q = origin.quote;
        let micro_offset = (q.ask - q.bid) as f64 * (q.bid_qty - q.ask_qty) as f64
            / (q.bid_qty as f64 + q.ask_qty as f64);
        mid_error += delta.abs() as f64 / 2e8;
        micro_error += (delta as f64 - micro_offset).abs() / 2e8;
    }
    for score in &mut scores {
        score.mean_nll /= n as f64;
        score.mean_brier /= n as f64;
    }
    Ok(Report {
        schema: VERSION,
        scope: "historical exchange-event-time public quote baselines",
        current_release_qr_hawkes: ReleaseCoverage {
            status: "NotVerified: bookTicker CSV has no release binding or marginal receipt law",
            compatible_intervals_scored: 0,
            mean_nll: None,
        },
        symbol: symbol.into(),
        source: day.source,
        split_ms: split,
        horizon_ms: 1000,
        model_order: MODELS,
        train_mature_pairs: frozen.counts[0][0].iter().sum(),
        frozen,
        frozen_sha256,
        holdout_seconds: holdout.len(),
        holdout_missing_origins: missing,
        holdout_origins_without_maturity: censored,
        holdout_mature_pairs: n,
        scores,
        within_training_q95: covered,
        mid_mae: mid_error / n as f64,
        microprice_mae: micro_error / n as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const PATH: &str = "BTCUSDC-bookTicker-1970-01-01.csv";
    // Two training seconds, then three observed origins and a hole at second 4.
    fn fixture(last_ask: u32) -> String {
        format!(
            "{HEADER}\n1,1,2,2,1,5,7\n2,2,1,3,1,1000,1000\n3,1,2,2,1,2000,2000\n4,1,2,{last_ask},1,3000,3000\n5,2,1,3,1,5000,5000\n"
        )
    }
    fn digest(s: &str) -> String {
        format!("{:x}", Sha256::digest(s.as_bytes()))
    }
    fn run(s: &str, emit: impl FnMut(&PublicRow<'_>) -> Result<()>) -> Result<Report> {
        evaluate(
            s.as_bytes(),
            Path::new(PATH),
            "BTCUSDC",
            &digest(s),
            2000,
            emit,
        )
    }
    #[test]
    fn future_mutation_only_changes_mature_label() {
        let first = |s: &str| {
            let mut rows = Vec::new();
            let report = run(s, |r| {
                rows.push((
                    r.decision_ms,
                    r.maturity_ms,
                    r.probabilities_down_flat_up,
                    r.realized_twice_mid_change_atoms,
                ));
                Ok(())
            })
            .unwrap();
            (report, rows)
        };
        let (a, rows) = first(&fixture(2));
        let (b, modified) = first(&fixture(4));
        assert_eq!(a.train_mature_pairs, 1); // split-crossing decrease is purged
        assert_eq!(a.frozen_sha256, b.frozen_sha256);
        assert_eq!(rows[0].0, 3000);
        assert_eq!(rows[0].1, 4000);
        assert_eq!(rows[0].2, modified[0].2);
        assert_eq!(rows[0].2[0], [0.25, 0.25, 0.5]);
        assert_eq!(rows[0].3, Some(0));
        assert_eq!(modified[0].3, Some(200_000_000));
        assert_eq!(rows[1].3, None);
        assert_eq!(rows[2].3, None);
        assert_eq!(a.holdout_mature_pairs, 1);
        assert_eq!(a.holdout_origins_without_maturity, 2);
        assert_eq!(a.holdout_missing_origins, a.holdout_seconds - 3);
        assert_eq!(a.scores[0].mean_nll, -(0.25f64).ln());
        assert_eq!(a.scores[0].mean_brier, 0.875);
    }
    #[test]
    fn reject_invalid_source_or_denominator() {
        let s = fixture(2);
        for bad in [
            s.replace("4,1,2,2,1,3000,3000", "3,1,2,2,1,3000,3000"),
            s.replace("1000,1000", "1,1"),
            s.replace("1,1,2,2,1,5,7", "1,2,1,2,1,5,7"),
            s.replace("1000,1000", "300,300"),
            s.replace("3000,3000", "5000,5000"),
        ] {
            assert!(run(&bad, |_| panic!("invalid input emitted a score")).is_err());
        }
        assert!(
            evaluate(
                s.as_bytes(),
                Path::new(PATH),
                "BTCUSDC",
                "bad",
                2000,
                |_| Ok(())
            )
            .is_err()
        );
        assert!(
            evaluate(
                s.as_bytes(),
                Path::new(PATH),
                "ETHUSDC",
                &digest(&s),
                2000,
                |_| Ok(())
            )
            .is_err()
        );
    }
    #[test]
    fn l1_ofi_transitions_and_gap_reset() {
        let q = Quote {
            bid: 10,
            ask: 12,
            bid_qty: 3,
            ask_qty: 4,
        };
        assert_eq!(
            Quote {
                bid_qty: 5,
                ask_qty: 3,
                ..q
            }
            .ofi(q),
            3
        );
        assert_eq!(
            Quote {
                bid: 11,
                ask: 13,
                ..q
            }
            .ofi(q),
            7
        );
        assert_eq!(
            Quote {
                bid: 9,
                ask: 11,
                ..q
            }
            .ofi(q),
            -7
        );
        let s = fixture(2);
        let d = read_day(s.as_bytes(), Path::new(PATH), "BTCUSDC", &digest(&s), 2000).unwrap();
        assert_eq!(d.buckets[5].unwrap().ofi, 0);
    }
}
