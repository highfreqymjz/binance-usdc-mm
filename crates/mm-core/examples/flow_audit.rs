//! Offline SOLUSDC aggTrades diagnostic. No credentials, exchange or orders.
//! The tape has no quote IDs. Score the arrival process, never infer a fill.
use mm_core::joint::{
    hawkes::{Channel, EventKind, MarkLaw, Parameters},
    online::OnlineFilter,
};
use std::io::{self, BufRead};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut tape = Vec::new();
    let mut last = None;
    for line in io::stdin().lock().lines().skip(1) {
        let line = line?;
        let fields: Vec<_> = line.split(',').collect();
        if fields.len() != 7 {
            return Err("expected Binance aggTrades CSV".into());
        }
        let id: u64 = fields[0].parse()?;
        let ms: u64 = fields[5].parse()?;
        let side = match fields[6] {
            "true" => 0,
            "false" => 1,
            _ => return Err("unknown aggressor".into()),
        };
        let qty = fields[2].parse::<f64>()? * 100.;
        let price = fields[1].parse::<f64>()?;
        if !(qty >= 1. && price > 0. && price.is_finite() && (qty - qty.round()).abs() < 1e-6)
            || last.is_some_and(|(prev, t)| id != prev + 1 || ms < t)
        {
            return Err("invalid or discontinuous tape".into());
        }
        last = Some((id, ms));
        tape.push((ms, side, qty.round() as i64, price));
    }
    let day = tape.first().ok_or("empty tape")?.0 / 86400000 * 86400000;
    if tape.last().unwrap().0 >= day + 86400000 {
        return Err("one UTC day required".into());
    }
    let split = tape.partition_point(|e| e.0 < day + 43200000);
    let training = &tape[tape.partition_point(|e| e.0 == day)..split];
    let packets = training.chunk_by(|a, b| a.0 == b.0).count();
    let mut channels = Vec::new();
    let mut rate = [0.; 2];
    for side in 0..2 {
        let mut quantities: Vec<_> = training
            .iter()
            .filter(|e| e.1 == side)
            .map(|e| e.2)
            .collect();
        quantities.sort_unstable();
        let n = quantities.len() as f64;
        if n == 0. {
            return Err("missing training side".into());
        }
        rate[side] = (packets as f64 / 43200.) * (n / training.len() as f64);
        let mean = quantities.iter().map(|&x| x as f64).sum::<f64>() / n;
        channels.push(Channel {
            kind: if side == 0 {
                EventKind::ConsumeBid
            } else {
                EventKind::ConsumeAsk
            },
            cap: 2. * rate[side],
            weights: vec![0.],
            mark_scale: quantities[quantities.len() / 2] as f64,
            marks: MarkLaw {
                bins: vec![],
                tail_start: 1,
                tail_probability: 1.,
                tail_success: 1. / mean,
                tail_offset: 0,
                fit_events: n,
                fit_tail_events: n,
            },
        });
    }
    // Sensitivity grid fixed before scoring. No parameter selection on test.
    for beta in [0.5, 2., 10.] {
        let mut law = Parameters {
            beta: vec![beta],
            channels: channels.clone(),
            excitation: vec![vec![vec![0.1], vec![0.05]], vec![vec![0.05], vec![0.1]]],
        };
        let mut filter = OnlineFilter::new(&law, "aggTrade UTC")?;
        filter.enable_learning(&law);
        let mut watermark = 1;
        filter.observe(&law, 0., &[], Some(&[]), watermark)?;
        let score = |filter: &OnlineFilter| {
            filter
                .stats
                .channels
                .iter()
                .map(|c| c.log_intensity - c.compensator)
                .sum::<f64>() - filter.stats.packet_log_normalizer
                + filter.stats.packet_log_factorial - filter.stats.unordered_batch_log_factorial
        };
        let mut i = 0;
        let mut before = 0.;
        let mut training_factorial = 0.;
        let mut training_unordered = 0.;
        let mut poisson = 0.;
        let mut frozen: Option<(OnlineFilter, Parameters)> = None;
        for end in [43200_u64, 86400] {
            let mut counts = [0usize; 2];
            while i < tape.len() && tape[i].0 < day + 1000 * end {
                let start = i;
                let time = (tape[i].0 - day) as f64 / 1000.;
                while i < tape.len() && tape[i].0 == tape[start].0 {
                    counts[tape[i].1] += 1;
                    i += 1;
                }
                let events: Vec<_> = tape[start..i].iter().map(|e| (e.1, e.2)).collect();
                filter.collect_learning_events(&mut law, time, &events)?;
                watermark += 1;
                filter.observe(&law, time, &events, Some(&[]), watermark)?;
                if let Some((fixed, params)) = frozen.as_mut() {
                    fixed.observe(params, time, &events, Some(&[]), watermark)?;
                }
            }
            filter.collect_learning_events(&mut law, end as f64, &[])?;
            watermark += 1;
            filter.observe(&law, end as f64, &[], Some(&[]), watermark)?;
            if end == 43200 {
                before = score(&filter);
                training_factorial = filter.stats.packet_log_factorial;
                training_unordered = filter.stats.unordered_batch_log_factorial;
                frozen = Some((filter.clone(), law.clone()));
            } else {
                let (fixed, params) = frozen.as_mut().ok_or("missing training cut")?;
                fixed.observe(params, end as f64, &[], Some(&[]), watermark)?;
                if fixed.stats.unsupported_events != 0 || fixed.stats.reordered != 0 {
                    return Err("unscored frozen observations".into());
                }
                println!(
                    "beta={beta} frozen={} adaptive_minus_frozen={}",
                    score(fixed) - before,
                    score(&filter) - score(fixed)
                );
                let test_packets = tape[split..].chunk_by(|a, b| a.0 == b.0).count();
                poisson += fixed.stats.packet_log_factorial - training_factorial
                    - (fixed.stats.unordered_batch_log_factorial - training_unordered)
                    - (tape.len() - split - test_packets) as f64 * rate.iter().sum::<f64>().ln();
                for s in 0..2 {
                    poisson += counts[s] as f64 * rate[s].ln() - 43200. * rate[s];
                }
            }
        }
        if filter.stats.unsupported_events != 0 || filter.stats.reordered != 0 {
            return Err("unscored observations".into());
        }
        println!(
            "train={split} test={} beta={beta} adaptive={} poisson={poisson} delta={} excitation={:?}",
            tape.len() - split,
            score(&filter) - before,
            score(&filter) - before - poisson,
            law.excitation
        );
    }
    for delay in [50, 200, 1000] {
        let mut n = 0;
        let mut sum = 0.;
        let mut positive = 0;
        for &(t, s, _, price) in &tape[split..] {
            let j = tape.partition_point(|e| e.0 <= t + delay);
            if tape[j - 1].0 <= t || t + delay >= day + 86400000 {
                continue;
            }
            let bps = (tape[j - 1].3 / price - 1.) * if s == 0 { 10000. } else { -10000. };
            n += 1;
            sum += bps;
            positive += usize::from(bps > 0.);
        }
        println!(
            "ms={delay} subsequent_print={n} maker_signed_bps={} positive={positive}",
            sum / n as f64
        );
    }
    Ok(())
}
