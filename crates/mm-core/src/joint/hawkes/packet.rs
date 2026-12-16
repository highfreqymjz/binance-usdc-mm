//! Exchangeable directions, preserving every one-label marginal.
//! With probability rho all labels draw the same channel, otherwise
//! each draws independently. Conditional quantities remain individual.
use super::Parameters;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

impl Parameters {
    /// One unit of evidence per multi-label packet. Compare the observed
    /// fraction of discordant pairs with the independent-label value.
    /// Jeffreys half-counts keep mixed packets in support.
    pub fn fit_shared_direction(
        packets: impl IntoIterator<Item = Vec<usize>>,
        rates: &[f64],
    ) -> Result<f64> {
        let total: f64 = rates.iter().sum();
        if !total.is_finite() || total <= 0. {
            return Err("missing direction reference".into());
        }
        let independent: f64 = rates.iter().map(|r| (r / total) * (1. - r / total)).sum();
        let mut count = 0;
        let mut mixed = 0.;
        let mut bins = vec![0usize; rates.len()];
        for packet in packets {
            let k = packet.len();
            if k < 2 {
                continue;
            }
            bins.fill(0);
            for i in packet {
                *bins.get_mut(i).ok_or("invalid packet label")? += 1;
            }
            count += 1u64;
            mixed += bins.iter().map(|&n| n as f64 * (k - n) as f64).sum::<f64>()
                / (k as f64 * (k - 1) as f64);
        }
        if count == 0 || independent <= 0. {
            return Ok(0.);
        }
        Ok((1. - ((mixed + 0.5) / (count as f64 + 1.)) / independent).max(0.))
    }
}

/// log L_mixture/L_iid and posterior weight of the shared channel.
/// Computing in log space also handles a rare label repeated many times.
pub fn adjustment(rho: f64, k: u64, same: Option<f64>, total: f64) -> (f64, f64) {
    let (log, shared, _) = mixture(rho, k, same, total);
    (log, shared)
}

/// Return both posterior weights directly. In a nearly certain shared packet
/// the independent weight still contributes to the other channels' scores.
pub(in crate::joint) fn mixture(
    rho: f64, k: u64, same: Option<f64>, total: f64,
) -> (f64, f64, f64) {
    if k < 2 || rho == 0. {
        return (0., 0., 1.);
    }
    let independent = (-rho).ln_1p();
    let Some(rate) = same else {
        return (independent, 0., 1.);
    };
    log_pair(rho.ln() - log_repeat(k, rate, total), independent)
}

// Log probability of k-1 more independent labels matching the first.
// Nearby rates can have identical rounded logarithms.
fn log_repeat(k: u64, rate: f64, total: f64) -> f64 {
    let log_p = if rate >= total * 0.5 {
        ((rate - total) / total).ln_1p()
    } else {
        rate.ln() - total.ln()
    };
    (k - 1) as f64 * log_p
}

/// One arrival with k identical directions. Factor out the first rate
/// before mixing, avoiding cancellation of terms proportional to k.
pub(in crate::joint) fn mono_likelihood(rho: f64, k: u64, rate: f64, total: f64) -> (f64, f64) {
    let repeat = log_repeat(k, rate, total);
    if rho == 0. { return (rate.ln() + repeat, 1.); }
    let (log, _, independent) = log_pair(rho.ln(), (-rho).ln_1p() + repeat);
    (rate.ln() + log, independent)
}

fn log_pair(shared: f64, independent: f64) -> (f64, f64, f64) {
    let tail = (-(shared - independent).abs()).exp();
    let log = shared.max(independent) + tail.ln_1p();
    let large = 1. / (1. + tail);
    let small = tail / (1. + tail);
    if shared >= independent { (log, large, small) } else { (log, small, large) }
}

/// Sufficient statistics for rescoring the constant-rate reference.
/// The open packet replaces its prior prefix, including across records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionScore {
    pub rho: f64,
    pub log: f64,
    same: Vec<BTreeMap<u64, u64>>,
    mixed: u64,
}

impl DirectionScore {
    pub(crate) fn new(law: &Parameters) -> Self {
        Self {
            rho: law.shared_direction,
            log: 0.,
            same: vec![BTreeMap::new(); law.channels.len()],
            mixed: 0,
        }
    }
    pub fn reference(&self, rates: &[f64]) -> Result<f64> {
        if self.same.len() != rates.len() {
            return Err("packet reference dimension".into());
        }
        let total = rates.iter().sum();
        let mut value = self.mixed as f64 * (-self.rho).ln_1p();
        for (counts, &rate) in self.same.iter().zip(rates) {
            for (&k, &n) in counts {
                value += n as f64 * adjustment(self.rho, k, Some(rate), total).0;
            }
        }
        if value.is_finite() {
            Ok(value)
        } else {
            Err("invalid packet reference".into())
        }
    }
    pub(crate) fn extend(
        &mut self,
        k: u64,
        side: usize,
        prev: &[Vec<(i64, u64)>],
        rates: &[f64],
        total: f64,
    ) -> Result<()> {
        if k < 2 || self.rho == 0. {
            return Ok(());
        }
        let mut used = prev
            .iter()
            .enumerate()
            .filter(|(_, v)| !v.is_empty())
            .map(|(i, _)| i);
        let first = used.next().ok_or("missing previous packet labels")?;
        let mono = used.next().is_none().then_some(first);
        let next = mono.filter(|&i| i == side);
        let weight = |n, i: Option<usize>| adjustment(self.rho, n, i.map(|i| rates[i]), total).0;
        self.log += weight(k, next) - weight(k - 1, mono);
        if k > 2 {
            if let Some(i) = mono {
                let entry = self.same[i]
                    .get_mut(&(k - 1))
                    .ok_or("missing packet prefix")?;
                *entry = entry.checked_sub(1).ok_or("packet prefix underflow")?;
                if *entry == 0 {
                    self.same[i].remove(&(k - 1));
                }
            } else {
                return Ok(());
            } // still one mixed packet
        }
        let n = match next {
            Some(i) => self.same[i].entry(k).or_default(),
            None => &mut self.mixed,
        };
        *n = n.checked_add(1).ok_or("direction count overflow")?;
        Ok(())
    }
}

#[test]
fn near_certain_shared_packet_preserves_independent_score() {
    // With equal prior weights and P(label)=1/2, posterior odds are 2^(K-1).
    let (_, shared, independent) = mixture(0.5, 61, Some(1.), 2.);
    assert_eq!(shared, 1.);
    assert!((independent * 2_f64.powi(60) - 1.).abs() < 64. * f64::EPSILON);
    assert_eq!(mixture(0.5, 2, None, 2.), (0.5_f64.ln(), 0., 1.));
}

#[test]
fn mono_likelihood_preserves_large_packet_and_near_unit_probabilities() {
    // At p=1/2 the independent term is below the smallest f64 here.
    let k = 1_000_000_u64;
    let (log, weight) = mono_likelihood(0.3, k, 3., 6.);
    let expected = 0.9_f64.ln();
    let old = k as f64 * 3_f64.ln() + (0.3_f64.ln()
        + (k - 1) as f64 * (6_f64.ln() - 3_f64.ln())) - (k - 1) as f64 * 6_f64.ln();
    eprintln!("mono errors old={:e} new={:e}", (old-expected).abs(), (log-expected).abs());
    assert!((log - expected).abs() < 4. * f64::EPSILON);
    assert_eq!(weight, 0.);

    let rate = 1024_f64;
    let total = rate.next_up();
    let exact = rate.ln() - (k - 1) as f64 * f64::EPSILON.ln_1p();
    assert!((mono_likelihood(0., k, rate, total).0 - exact).abs() < 1e-14);

    for k in [2, 3, 10, 61] {
        for rho in [0., 0.2, 0.99] {
            let (log, weight) = mono_likelihood(rho, k, 2., 5.);
            let iid = (1. - rho) * 0.4_f64.powi(k as i32 - 1);
            assert!((log.exp() - 2. * (rho + iid)).abs() < 1e-14);
            assert!((weight / (iid / (rho + iid)) - 1.).abs() < 3e-14);
        }
    }
}
