//! Offline SOLUSDC aggTrades diagnostic. No credentials, exchange or orders.
//! The tape has no quote IDs. Score the arrival process, never infer a fill.
use mm_core::joint::{
    hawkes::{Channel, EventKind, MarkLaw, Parameters},
    online::OnlineFilter,
};
use std::io::{self, BufRead};

// Independent two-channel, one-exponential oracle for this tape. It
// receives the pre-event law but never reads the filter's memory or score.
#[derive(Default, Clone)]
struct Reference {
    t: f64,
    h: [f64; 2],
    log: f64,
    marks: f64,
}

impl Reference {
    fn advance(&mut self, law: &Parameters, t: f64, events: &[(usize, i64)]) {
        let dt = t - self.t;
        let beta = law.beta[0];
        let decay = (-beta * dt).exp();
        let mut rates = [0.; 2];
        for (i, rate) in rates.iter_mut().enumerate() {
            let c = &law.channels[i];
            let base = c.cap / (1. + (-c.weights[0]).exp());
            let x = law.excitation[i][0][0]*self.h[0] + law.excitation[i][1][0]*self.h[1];
            *rate = base + x*decay;
            self.log -= base*dt + x*(1.-decay)/beta;
        }
        self.h.iter_mut().for_each(|x| *x *= decay);
        let mut multiplicity = std::collections::BTreeMap::new();
        for (index, &(i, q)) in events.iter().enumerate() {
            let channel = &law.channels[i];
            if t > 0. {
                let count = multiplicity.entry((i, q)).or_insert(0usize);
                *count += 1;
                self.log += rates[i].ln() + ((index+1) as f64 / *count as f64).ln();
                if index > 0 { self.log -= (rates[0] + rates[1]).ln(); }
                let p = channel.marks.tail_success;
                self.marks += p.ln() + (q-1) as f64 * (-p).ln_1p();
            }
            self.h[i] += beta * q as f64 / (q as f64 + channel.mark_scale);
        }
        if t>0. && events.len()>1 {
            let p = rates[events[0].0] / (rates[0]+rates[1]);
            let all_same = events.iter().all(|e| e.0==events[0].0);
            let k = events.len() as i32;
            let likelihood = (1. - law.shared_direction) * p.powi(k)
                + if all_same { law.shared_direction*p } else { 0. };
            self.log += likelihood.ln() - k as f64 * p.ln();
        }
        self.t = t;
    }

    fn check(&self, filter: &OnlineFilter) {
        let expected = self.log + self.marks;
        assert!((expected-filter.stats.log_likelihood()).abs() < 1e-6,
            "independent marked likelihood differs at {}", self.t);
    }
}

// Compare clocks on the real held-out gaps under the same frozen
// parameters. Each threshold is the training packet rate of that side.
// This is a diagnostic partition, never a strategy input.
#[derive(Default)]
struct Diagnostics {
    pairs: usize,
    mixed: usize,
    expected_mixed: f64,
    missing_k: usize,
    possible: usize,
    crossed: usize,
    exponential: f64,
    clock_disagreement: f64,
}

impl Diagnostics {
    fn observe(&mut self, law: &Parameters, before: &Reference, t: f64,
               events: &[(usize, i64)], threshold: [f64; 2]) {
        let dt = t - before.t;
        let beta = law.beta[0];
        let mut left = [0.; 2];
        for i in 0..2 {
            let channel = &law.channels[i];
            let base = channel.cap / (1. + (-channel.weights[0]).exp());
            let x = law.excitation[i][0][0]*before.h[0] + law.excitation[i][1][0]*before.h[1];
            left[i] = base + x*(-beta*dt).exp();
            let gap = threshold[i] - base;
            if gap > 0. && x > gap {
                let tau = (x/gap).ln()/beta;
                let p = -(-dt/tau).exp_m1();
                let crossed = dt > tau;
                self.possible += 1;
                self.crossed += usize::from(crossed);
                self.exponential += p;
                self.clock_disagreement += if crossed { 1. - p } else { p };
            }
        }
        self.missing_k += usize::from(!law.packet_sizes.iter().any(|x| x.0 == events.len() as u64));
        if events.len() == 2 {
            self.pairs += 1;
            self.mixed += usize::from(events[0].0 != events[1].0);
            self.expected_mixed += 2. * left[0] * left[1] / (left[0] + left[1]).powi(2);
        }
    }
}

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
            shared_direction: Parameters::fit_shared_direction(training.chunk_by(|a,b| a.0==b.0)
                .filter(|p|p.len()>1).map(|p|p.iter().map(|e|e.1).collect()), &rate)?,
            packet_sizes: Parameters::packet_histogram(training.chunk_by(|a, b| a.0 == b.0).map(|p| p.len()))?,
            beta: vec![beta],
            channels: channels.clone(),
            excitation: vec![vec![vec![0.1], vec![0.05]], vec![vec![0.05], vec![0.1]]],
        };
        eprintln!("training packets={} marks={} mean_K={} integrated={:?}", packets, training.len(), law.packet_mean()?, law.integrated()?);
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
                .sum::<f64>() + filter.stats.directions.log - filter.stats.packet_log_normalizer
                + filter.stats.packet_log_factorial - filter.stats.unordered_batch_log_factorial
        };
        let mut diagnostic = Diagnostics::default();
        let mut i = 0;
        let mut before = 0.;
        let mut training_factorial = 0.;
        let mut training_direction = 0.;
        let mut training_unordered = 0.;
        let mut poisson = 0.;
        let mut reference = Reference::default();
        let mut frozen_reference = Reference::default();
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
                reference.advance(&law, time, &events);
                filter.observe(&law, time, &events, Some(&[]), watermark)?;
                reference.check(&filter);
                if let Some((fixed, params)) = frozen.as_mut() {
                    diagnostic.observe(params, &frozen_reference, time, &events, rate);
                    frozen_reference.advance(params, time, &events);
                    fixed.observe(params, time, &events, Some(&[]), watermark)?;
                    frozen_reference.check(fixed);
                }
            }
            filter.collect_learning_events(&mut law, end as f64, &[])?;
            watermark += 1;
            filter.observe(&law, end as f64, &[], Some(&[]), watermark)?;
            reference.advance(&law, end as f64, &[]);
            reference.check(&filter);
            if end == 43200 {
                let age = -f64::EPSILON.ln() / beta;
                let bound = law.history_error(split as u64, age)?;
                let actual = reference.h.iter().sum::<f64>() * (-beta * age).exp();
                assert!(actual <= bound.memory_l1);
                println!("beta={beta} omitted_prefix={split} age={age} residual_h={actual:e} upper={bound:?}");
                frozen_reference = reference.clone();
                before = score(&filter);
                training_factorial = filter.stats.packet_log_factorial;
                training_direction = filter.stats.directions.reference(&rate)?;
                training_unordered = filter.stats.unordered_batch_log_factorial;
                frozen = Some((filter.clone(), law.clone()));
            } else {
                println!("rho={} mixed_prediction={}", law.shared_direction, (1.-law.shared_direction)*diagnostic.expected_mixed);
                println!("beta={beta} K2={} mixed={} expected_mixed={} unseen_K={} clocks={} crossings={} exponential={} expected_disagreements={}",
                    diagnostic.pairs, diagnostic.mixed, diagnostic.expected_mixed, diagnostic.missing_k,
                    diagnostic.possible, diagnostic.crossed, diagnostic.exponential, diagnostic.clock_disagreement);
                let (fixed, params) = frozen.as_mut().ok_or("missing training cut")?;
                fixed.observe(params, end as f64, &[], Some(&[]), watermark)?;
                frozen_reference.advance(params, end as f64, &[]);
                frozen_reference.check(fixed);
                println!("beta={beta} marked_delta={} independent_arrival_delta={}",
                    filter.stats.log_likelihood() - fixed.stats.log_likelihood(),
                    reference.log - frozen_reference.log);
                if fixed.stats.unsupported_events != 0 || fixed.stats.reordered != 0 {
                    return Err("unscored frozen observations".into());
                }
                println!(
                    "beta={beta} frozen={} adaptive_minus_frozen={}",
                    score(fixed) - before,
                    score(&filter) - score(fixed)
                );
                let test_packets = tape[split..].chunk_by(|a, b| a.0 == b.0).count();
                poisson += fixed.stats.directions.reference(&rate)? - training_direction;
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
