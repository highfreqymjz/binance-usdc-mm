//! Observed process: millisecond side occupancy in the official USD-M aggTrade
//! archive. History jumps at the bucket end; all probabilities are conditioned
//! on the history before the bucket. Both sides may arrive in the same bucket.
use crate::Result;
use mm_core::{
    decimal::scaled,
    joint::hawkes::{Channel, EventKind, Mark, MarkLaw, Memory, Parameters},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

const VERSION: &str = "um-aggtrade-side-ms-hawkes-v1";
const DAY: u64 = 86_400_000;
const MARK_SCALE: f64 = 1_000_000.; // 0.01 BTC when quantities have eight decimal places
const HEADER: &str =
    "agg_trade_id,price,quantity,first_trade_id,last_trade_id,transact_time,is_buyer_maker";
#[derive(Clone)]
struct Batch {
    ms: u64,
    qty: [i64; 2],
    rows: usize,
}
#[derive(Serialize)]
struct Source {
    csv_sha256: String,
    archive_url: String,
    first_ms: u64,
    last_ms: u64,
    first_agg_id: u64,
    last_agg_id: u64,
}
fn read(csv: &[u8], path: &Path, symbol: &str, hash: &str) -> Result<(Source, Vec<Batch>)> {
    crate::validate_symbol(symbol)?;
    if format!("{:x}", Sha256::digest(csv)) != hash {
        return Err("aggTrade CSV digest mismatch".into());
    }
    let mut lines = std::str::from_utf8(csv).map_err(|e| e.to_string())?.lines();
    if lines.next() != Some(HEADER) {
        return Err("invalid USD-M aggTrade header".into());
    }
    let mut batches: Vec<Batch> = Vec::new();
    let mut previous: Option<(u64, u64)> = None;
    let mut first_agg_id = 0;
    for (i, line) in lines.enumerate() {
        let mut fields = line.split(',');
        let mut field = || {
            fields
                .next()
                .ok_or_else(|| format!("short aggTrade row {}", i + 2))
        };
        let integer = |s: &str| {
            s.parse::<u64>()
                .map_err(|_| format!("invalid integer on row {}", i + 2))
        };
        let id = integer(field()?)?;
        let price = scaled(field()?, 8)?;
        let qty = scaled(field()?, 8)?;
        let first = integer(field()?)?;
        let last = integer(field()?)?;
        let ms = integer(field()?)?;
        let side = match field()? {
            "true" => 0,
            "false" => 1,
            _ => return Err("invalid buyer-maker flag".into()),
        };
        if fields.next().is_some()
            || price <= 0
            || qty <= 0
            || last < first
            || previous.is_some_and(|(p, t)| {
                p.checked_add(1) != Some(id) || t.checked_add(1) != Some(first)
            })
            || batches
                .last()
                .is_some_and(|b| b.ms > ms || b.ms / DAY != ms / DAY)
        {
            return Err(format!(
                "aggTrade sequence gap, invalid row or clock at row {}",
                i + 2
            ));
        }
        if previous.is_none() {
            first_agg_id = id;
        }
        if batches.last().is_none_or(|b| b.ms != ms) {
            batches.push(Batch {
                ms,
                qty: [0; 2],
                rows: 0,
            });
        }
        let b = batches.last_mut().unwrap();
        b.qty[side] = b.qty[side].checked_add(qty).ok_or("quantity overflow")?;
        b.rows += 1;
        previous = Some((id, last));
    }
    let first_ms = batches.first().ok_or("empty aggTrade archive")?.ms;
    let date = time::OffsetDateTime::from_unix_timestamp((first_ms / 1000) as i64)
        .map_err(|e| e.to_string())?
        .date();
    let stem = format!("{symbol}-aggTrades-{date}");
    if path.file_name().and_then(|p| p.to_str()) != Some(&format!("{stem}.csv")) {
        return Err("aggTrade filename disagrees with symbol or UTC day".into());
    }
    Ok((
        Source {
            csv_sha256: hash.to_owned(),
            archive_url: format!(
                "https://data.binance.vision/data/futures/um/daily/aggTrades/{symbol}/{stem}.zip"
            ),
            first_ms,
            last_ms: batches.last().unwrap().ms,
            first_agg_id,
            last_agg_id: previous.unwrap().0,
        },
        batches,
    ))
}
#[derive(Serialize)]
struct Coverage {
    ms: u64,
    archive_rows: usize,
    occupied_ms: usize,
    side_arrivals: [usize; 2],
}
fn coverage(b: &[Batch], ms: u64) -> Coverage {
    Coverage {
        ms,
        archive_rows: b.iter().map(|b| b.rows).sum(),
        occupied_ms: b.len(),
        side_arrivals: std::array::from_fn(|s| b.iter().filter(|b| b.qty[s] > 0).count()),
    }
}
fn params(base: [f64; 2], beta: f64, a: f64) -> Parameters {
    let channels = [EventKind::ConsumeBid, EventKind::ConsumeAsk]
        .into_iter()
        .enumerate()
        .map(|(s, kind)| Channel {
            kind,
            cap: 2. * base[s],
            weights: vec![0.],
            mark_scale: MARK_SCALE,
            // Arrival law is conditional on past observed size. Future sizes are not scored.
            marks: MarkLaw {
                bins: vec![],
                tail_start: 1,
                tail_probability: 1.,
                tail_success: 0.5,
                tail_offset: 0,
            },
        })
        .collect();
    Parameters {
        channels,
        beta: vec![beta],
        excitation: vec![vec![vec![a], vec![0.]], vec![vec![0.], vec![a]]],
    }
}
#[derive(Default, Serialize)]
struct Score {
    occupied_bin_nll: f64,
    empty_bin_nll: f64,
    total_nll: f64,
    mean_nll_per_ms: f64,
}
// Empty bins telescope under the no-arrival path. For an occupied ms, each
// side contributes log(1-exp(-I)) if present and -I if absent. No ordering
// or continuous-time trade density is assigned to tied timestamps.
fn score(
    p: &Parameters,
    memory: &mut Memory,
    batches: &[Batch],
    day: u64,
    start: u64,
    end: u64,
) -> Result<Score> {
    let seconds = |ms: u64| (ms - day) as f64 / 1000.;
    let mut out = Score::default();
    if memory.time != seconds(start) {
        return Err("Hawkes window starts at wrong memory watermark".into());
    }
    for b in batches {
        let t = seconds(b.ms);
        let next = seconds(b.ms + 1);
        out.empty_bin_nll += memory.integrated_rate(p, &[1.], t)?;
        memory.advance(p, t)?;
        for (side, hazard) in memory.channel_compensators(p, &[1.], next)?.into_iter().enumerate() {
            out.occupied_bin_nll += if b.qty[side] > 0 {
                -(-(-hazard).exp_m1()).ln()
            } else {
                hazard
            };
        }
        memory.advance(p, next)?;
        for (side, &qty) in b.qty.iter().enumerate() {
            if qty > 0 {
                memory.excite(
                    p,
                    side,
                    &Mark {
                        quantity: qty,
                        offset: 0,
                    },
                )?;
            }
        }
    }
    out.empty_bin_nll += memory.integrated_rate(p, &[1.], seconds(end))?;
    memory.advance(p, seconds(end))?;
    out.total_nll = out.empty_bin_nll + out.occupied_bin_nll;
    out.mean_nll_per_ms = out.total_nll / (end - start) as f64;
    if !out.total_nll.is_finite() {
        return Err("nonfinite Hawkes occupancy NLL".into());
    }
    Ok(out)
}
/// Exercise the installed filter's serialization on recorded exchange time.
/// Quantities are observed per side and millisecond. This diagnostic scores
/// the frozen public component only, separately from bucket occupancy NLL.
#[derive(Serialize)]
struct PublicFilterRecovery {
    checkpoint_ms: u64,
    final_state_sha256: String,
    stats: mm_core::joint::online::OnlineStats,
}
fn public_filter_recovery(p: &Parameters, batches: &[Batch], day: u64, split: u64) -> Result<PublicFilterRecovery> {
    use mm_core::joint::online::OnlineFilter;
    let mut filter = OnlineFilter::new(p, "aggtrade-bucket-end")?;
    filter.observe(p, 0., &[], Some(&[]), 0)?;
    let mut restored: Option<OnlineFilter> = None;
    let mut sequence = 0;
    for batch in batches {
        if restored.is_none() && batch.ms >= split {
            let bytes = serde_json::to_vec(&filter).map_err(|e| e.to_string())?;
            let checkpoint: OnlineFilter = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            checkpoint.validate_checkpoint(p, "aggtrade-bucket-end", sequence)?;
            restored = Some(checkpoint);
        }
        let events: Vec<_> = batch.qty.iter().copied().enumerate().filter(|(_, qty)| *qty > 0).collect();
        let time = (batch.ms + 1 - day) as f64 / 1000.;
        sequence += batch.rows as u64;
        filter.observe(p, time, &events, None, sequence)?;
        if let Some(current) = restored.as_mut() {
            // Deliver each side of the same exchange millisecond separately.
            for event in &events {
                current.observe(p, time, std::slice::from_ref(event), None, sequence)?;
            }
        }
    }
    let mut restored = restored.ok_or("no holdout checkpoint")?;
    for current in [&mut filter, &mut restored] {
        current.observe(p, DAY as f64 / 1000., &[], None, sequence + 1)?;
    }
    let hash = mm_core::joint::controller::fingerprint(&filter)?;
    if mm_core::joint::controller::fingerprint(&restored)? != hash {
        return Err("restored public filter differs from uninterrupted memory or statistics".into());
    }
    Ok(PublicFilterRecovery { checkpoint_ms: split, final_state_sha256: hash, stats: filter.stats })
}
#[derive(Serialize)]
pub struct Report {
    schema: &'static str,
    scope: &'static str,
    source: Source,
    split_ms: u64,
    side_order: [&'static str; 2],
    train: Coverage,
    holdout: Coverage,
    frozen: Parameters,
    frozen_sha256: String,
    poisson_parameters: Parameters,
    train_nll: f64,
    public_filter_recovery: PublicFilterRecovery,
    poisson: Score,
    hawkes: Score,
}
pub fn evaluate(csv: &[u8], path: &Path, symbol: &str, sha: &str, split: u64) -> Result<Report> {
    let (source, batches) = read(csv, path, symbol, sha)?;
    let day = source.first_ms - source.first_ms % DAY;
    if split <= day || split >= day + DAY {
        return Err("split outside archive day".into());
    }
    let (train, test) = batches.split_at(batches.partition_point(|b| b.ms < split));
    let train_cov = coverage(train, split - day);
    let holdout = coverage(test, day + DAY - split);
    if train_cov.side_arrivals.contains(&0) || test.is_empty() {
        return Err("insufficient training sides or empty holdout".into());
    }
    let train_seconds = (split - day) as f64 / 1000.;
    let avg_jump: [f64; 2] = std::array::from_fn(|s| {
        train
            .iter()
            .map(|b| {
                let q = b.qty[s] as f64;
                q / (q + MARK_SCALE)
            })
            .sum::<f64>()
            / train_seconds
    });
    // Invert millisecond occupancy under a constant hazard, then moment-match
    // the baseline after subtracting the mean excitation per second.
    let rate = train_cov
        .side_arrivals
        .map(|n| -1000. * (-(n as f64 / train_cov.ms as f64)).ln_1p());
    let poisson_parameters = params(rate, 1., 0.);
    let mut best = None;
    for a in [0., 0.25, 0.5, 0.85] {
        for beta in [1., 10., 100.] {
            if a == 0. && beta != 1. {
                continue;
            }
            let base = std::array::from_fn(|s| rate[s] - a * avg_jump[s]);
            let model = params(base, beta, a);
            model.validate(0.001, 256)?;
            let mut memory = Memory::empty(&model, 0.)?;
            let nll = score(&model, &mut memory, train, day, day, split)?.total_nll;
            if best.as_ref().is_none_or(|(old, _, _)| nll < *old) {
                best = Some((nll, model, memory));
            }
        }
    }
    let (train_nll, frozen, mut memory) = best.ok_or("no training fit")?;
    let frozen_sha256 = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(VERSION, symbol, split, &frozen)).map_err(|e| e.to_string())?
        )
    );
    let hawkes = score(&frozen, &mut memory, test, day, split, day + DAY)?;
    let mut baseline = Memory::empty(&poisson_parameters, train_seconds)?; // zero excitation, history irrelevant
    let poisson = score(
        &poisson_parameters,
        &mut baseline,
        test,
        day,
        split,
        day + DAY,
    )?;
    Ok(Report {
        schema: VERSION,
        scope: "public aggregate arrival fit, independent of installed ModelRelease",
        source,
        split_ms: split,
        side_order: ["aggressive_sell", "aggressive_buy"],
        train: train_cov,
        holdout,
        public_filter_recovery: public_filter_recovery(&frozen, &batches, day, split)?,
        frozen,
        frozen_sha256,
        poisson_parameters,
        train_nll,
        poisson,
        hawkes,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tied_sides_score_before_excitation_and_include_silence() {
        let p = params([1., 2.], 1., 0.);
        let b = Batch {
            ms: 2,
            qty: [1, 2],
            rows: 3,
        };
        let mut m = Memory::empty(&p, 0.).unwrap();
        let s = score(&p, &mut m, &[b], 0, 0, 10).unwrap();
        let exact = 0.009 * 3. - (-(-0.001_f64).exp_m1()).ln() - (-(-0.002_f64).exp_m1()).ln();
        assert!((s.total_nll - exact).abs() < 1e-12);
        assert_eq!(m.time, 0.01);
    }
    #[test]
    fn heldout_marks_do_not_change_fit_and_id_gaps_fail() {
        let run = |s: &str| {
            evaluate(
                s.as_bytes(),
                Path::new("BTCUSDC-aggTrades-1970-01-01.csv"),
                "BTCUSDC",
                &format!("{:x}", Sha256::digest(s.as_bytes())),
                1000,
            )
        };
        let csv = format!(
            "{HEADER}\n1,1,1,2,2,200,true\n2,1,2,3,3,200,false\n3,1,1,4,4,1000,false\n4,1,1,5,5,1400,true\n"
        );
        let a = run(&csv).unwrap();
        let b = run(&csv.replace("1,1,4,4,1000,false", "1,90,4,4,1000,true")).unwrap();
        assert_eq!(a.frozen_sha256, b.frozen_sha256);
        assert_eq!(a.train.occupied_ms, 1);
        assert_eq!(a.train.side_arrivals, [1, 1]);
        assert!(run(&csv.replace("3,1,1,4,4", "7,1,1,4,4")).is_err());
    }
}
